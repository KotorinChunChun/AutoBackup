//! egui による GUI（FR-01, FR-03, FR-05, FR-131）。
//!
//! バックアップ処理はワーカースレッドで動かし、ログ行をチャネル経由で受け取る。
//! UI スレッドをブロックしないため、長時間の圧縮中も操作を受け付ける。

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{channel, Receiver, Sender};
use std::sync::{Arc, Mutex};

use eframe::egui;
use egui_extras::{Column, TableBuilder};

use crate::backup::{RunOptions, RunSummary};
use crate::config::{Config, Mode, Target};
use crate::logging::{self, Logger};
use crate::paths;
use crate::runlog::{self, RunEntry};
use crate::schedtask;
use crate::sevenzip;
use crate::status::Status;
use crate::winfs;

pub fn run(
    base: PathBuf,
    config_path: PathBuf,
    endpoint: Option<crate::management::Endpoint>,
) -> Result<(), String> {
    let options = eframe::NativeOptions {
        viewport: egui::ViewportBuilder::default()
            .with_inner_size([1020.0, 740.0])
            .with_min_inner_size([760.0, 520.0])
            .with_title(format!("AutoBackup - ver {}", crate::VERSION)),
        ..Default::default()
    };
    eframe::run_native(
        "AutoBackup",
        options,
        Box::new(move |cc| {
            install_japanese_font(&cc.egui_ctx);
            let mut app = App::new(base, config_path);
            app.endpoint = endpoint;
            app.start_monitor(&cc.egui_ctx);
            Ok(Box::new(app))
        }),
    )
    .map_err(|e| e.to_string())
}

/// egui の既定フォントは CJK を含まないため、Windows 同梱の日本語フォントを読み込む。
fn install_japanese_font(ctx: &egui::Context) {
    const CANDIDATES: [&str; 6] = [
        r"C:\Windows\Fonts\meiryo.ttc",
        r"C:\Windows\Fonts\YuGothM.ttc",
        r"C:\Windows\Fonts\YuGothR.ttc",
        r"C:\Windows\Fonts\msgothic.ttc",
        r"C:\Windows\Fonts\BIZ-UDGothicR.ttc",
        r"C:\Windows\Fonts\msmincho.ttc",
    ];
    for path in CANDIDATES {
        let Ok(bytes) = std::fs::read(path) else {
            continue;
        };
        let mut fonts = egui::FontDefinitions::default();
        let mut data = egui::FontData::from_owned(bytes);
        data.index = 0; // .ttc（フォントコレクション）の先頭フェイスを使う
        fonts.font_data.insert("jp".to_owned(), data);
        fonts
            .families
            .entry(egui::FontFamily::Proportional)
            .or_default()
            .insert(0, "jp".to_owned());
        fonts
            .families
            .entry(egui::FontFamily::Monospace)
            .or_default()
            .push("jp".to_owned());
        ctx.set_fonts(fonts);
        return;
    }
}

enum Msg {
    Line(String),
    Done(Box<RunSummary>),
    Auxiliary(Result<String, String>),
}

enum MonitorMsg {
    Snapshot(Result<Vec<crate::monitor::LiveRun>, String>),
    Stopped(Result<(), String>),
}

#[derive(PartialEq, Clone, Copy)]
enum Tab {
    Status,
    Settings,
    Log,
    Recovery,
}

struct App {
    endpoint: Option<crate::management::Endpoint>,
    base: PathBuf,
    config_path: PathBuf,
    cfg: Config,
    exclude_buffers: Vec<String>,
    tab: Tab,

    status: Option<Status>,
    seven_info: String,
    seven_ok: bool,
    task_registered: bool,
    diagnostic_text: String,
    restore_source: String,
    restore_destination: String,
    restore_password_env: String,

    lines: Vec<String>,
    rx: Option<Receiver<Msg>>,
    cancel: Arc<AtomicBool>,
    running: bool,
    last_summary: Option<RunSummary>,
    backup_running: bool,
    progress: crate::monitor::Progress,
    own_identity: Option<crate::monitor::Identity>,
    monitored: Vec<crate::monitor::LiveRun>,
    monitor_rx: Option<Receiver<MonitorMsg>>,
    monitor_tx: Option<Sender<MonitorMsg>>,
    monitor_error: String,
    stop_pending: bool,

    // --- ログタブ ---
    runs: Vec<RunEntry>,
    selected_run: usize,
    /// ターゲット一覧での選択。選ぶとターゲット概要がそのターゲットに絞り込まれる。
    selected_target: Option<usize>,
    /// ログ詳細に表示する原文。読み込み済みのログのパスと内容を保持する。
    detail_of: Option<PathBuf>,
    detail_text: String,
    show_runs: bool,
    show_targets: bool,
    show_folders: bool,
    show_detail: bool,

    dry_run: bool,
    force: bool,
    notice: String,
    notice_error: bool,
}

impl App {
    fn start_monitor(&mut self, ctx: &egui::Context) {
        let (tx, rx) = channel();
        self.monitor_rx = Some(rx);
        self.monitor_tx = Some(tx.clone());
        let config = self.config_path.clone();
        let log_dir = self.cfg.log_dir_path(&self.base);
        let ctx = ctx.clone();
        std::thread::spawn(move || {
            let mut watcher = crate::monitor::Watcher::new(config, log_dir);
            loop {
                if tx.send(MonitorMsg::Snapshot(watcher.poll())).is_err() {
                    break;
                }
                ctx.request_repaint();
                std::thread::sleep(std::time::Duration::from_secs(2));
            }
        });
    }

    fn drain_monitor(&mut self) {
        let messages: Vec<_> = self
            .monitor_rx
            .as_ref()
            .map(|rx| rx.try_iter().collect())
            .unwrap_or_default();
        for message in messages {
            match message {
                MonitorMsg::Snapshot(Ok(runs)) => {
                    self.monitored = runs;
                    self.monitor_error.clear();
                }
                MonitorMsg::Snapshot(Err(e)) => {
                    self.monitor_error = e;
                }
                MonitorMsg::Stopped(result) => {
                    self.stop_pending = false;
                    match result {
                        Ok(()) => {
                            self.set_notice("バックアップと子プロセスの終了を確認しました。", false)
                        }
                        Err(e) => self.set_notice(e, true),
                    }
                    self.refresh_environment();
                    self.refresh_runs(true);
                }
            }
        }
    }

    fn force_stop(&mut self, identity: crate::monitor::Identity, ctx: egui::Context) {
        let Some(tx) = self.monitor_tx.clone() else {
            return;
        };
        self.stop_pending = true;
        self.set_notice(format!("PID {} を強制中断しています…", identity.pid), false);
        std::thread::spawn(move || {
            let _ = tx.send(MonitorMsg::Stopped(crate::monitor::force_stop(&identity)));
            ctx.request_repaint();
        });
    }

    fn live_panel(&mut self, ui: &mut egui::Ui) {
        ui.heading("現在の進捗");
        let mut stop = None;
        if self.backup_running {
            ui.group(|ui| {
                let elapsed = self.own_identity.as_ref().map(|i| i.elapsed()).unwrap_or(0);
                ui.label(format!("この画面のバックアップ / v{}", crate::VERSION));
                progress_view(ui, &self.progress, elapsed);
                ui.horizontal(|ui| {
                    if ui.button("中断").clicked() {
                        self.cancel.store(true, Ordering::Relaxed);
                    }
                    if ui
                        .add_enabled(!self.stop_pending, egui::Button::new("強制中断"))
                        .on_hover_text("バックアップと子の7zを終了します。この画面も閉じます。")
                        .clicked()
                    {
                        stop = self.own_identity.clone();
                    }
                });
            });
        }
        for run in self.monitored.clone() {
            ui.group(|ui| {
                ui.label(format!(
                    "PID {} / 経過 {}",
                    run.identity.pid,
                    fmt_duration(run.identity.elapsed() as f64)
                ));
                ui.label(&run.identity.executable);
                progress_view(ui, &run.progress, run.identity.elapsed());
                if ui
                    .add_enabled(
                        !self.stop_pending && self.monitor_error.is_empty(),
                        egui::Button::new("強制中断"),
                    )
                    .on_hover_text(
                        "このバックアップと子の7zを終了します。一時ファイルが残る場合があります。",
                    )
                    .clicked()
                {
                    stop = Some(run.identity.clone());
                }
                egui::CollapsingHeader::new(format!("実行ログ（PID {}）", run.identity.pid)).show(
                    ui,
                    |ui| {
                        if let Some(path) = &run.log {
                            ui.label(path.display().to_string());
                        }
                        egui::ScrollArea::vertical()
                            .id_salt(run.identity.pid)
                            .max_height(150.0)
                            .stick_to_bottom(true)
                            .show(ui, |ui| {
                                for line in &run.lines {
                                    log_line(ui, line);
                                }
                            });
                    },
                );
            });
        }
        if !self.monitor_error.is_empty() {
            ui.colored_label(egui::Color32::from_rgb(200, 60, 60), &self.monitor_error);
        } else if !self.backup_running && self.monitored.is_empty() {
            ui.label("実行中のバックアップはありません。");
        }
        if let Some(identity) = stop {
            self.force_stop(identity, ui.ctx().clone());
        }
        ui.add_space(8.0);
    }

    fn new(base: PathBuf, config_path: PathBuf) -> Self {
        let (cfg, notice, notice_error) = match Config::load(&config_path) {
            Ok(c) => (c, String::new(), false),
            Err(e) if config_path.exists() => (Config::template(), e, true),
            Err(_) => (
                Config::template(),
                format!(
                    "設定ファイルがありません。内容を設定して保存してください: {}",
                    config_path.display()
                ),
                false,
            ),
        };
        let mut app = Self {
            endpoint: None,
            exclude_buffers: Vec::new(),
            base,
            config_path,
            cfg,
            tab: Tab::Status,
            status: None,
            seven_info: String::new(),
            seven_ok: false,
            task_registered: false,
            diagnostic_text: String::new(),
            restore_source: String::new(),
            restore_destination: String::new(),
            restore_password_env: String::new(),
            lines: Vec::new(),
            rx: None,
            cancel: Arc::new(AtomicBool::new(false)),
            running: false,
            last_summary: None,
            backup_running: false,
            progress: Default::default(),
            own_identity: None,
            monitored: Vec::new(),
            monitor_rx: None,
            monitor_tx: None,
            monitor_error: String::new(),
            stop_pending: false,
            runs: Vec::new(),
            selected_run: 0,
            selected_target: None,
            detail_of: None,
            detail_text: String::new(),
            show_runs: true,
            show_targets: true,
            show_folders: true,
            show_detail: true,
            dry_run: false,
            force: false,
            notice,
            notice_error,
        };
        app.sync_exclude_buffers();
        app.refresh_environment();
        app.refresh_runs(true);
        app
    }

    /// ログディレクトリを読み直す。`select_newest` なら最新の実行を選択し直す。
    fn refresh_runs(&mut self, select_newest: bool) {
        let previous = self
            .runs
            .get(self.selected_run)
            .map(|r| r.file_name.clone());
        self.runs = runlog::list_runs(&self.cfg.log_dir_path(&self.base));

        self.selected_run = if select_newest {
            0
        } else {
            // 選択していたログを名前で辿り直す（一覧の並びが変わっても選択を維持する）
            previous
                .and_then(|name| self.runs.iter().position(|r| r.file_name == name))
                .unwrap_or(0)
        };
        self.selected_target = None;
        self.detail_of = None;
        self.detail_text.clear();
    }

    /// 選択中のログの原文を必要に応じて読み込む。
    fn ensure_detail_loaded(&mut self) {
        let Some(run) = self.runs.get(self.selected_run) else {
            self.detail_of = None;
            self.detail_text.clear();
            return;
        };
        if self.detail_of.as_deref() == Some(run.log_path.as_path()) {
            return;
        }
        self.detail_text = match std::fs::read_to_string(&run.log_path) {
            Ok(t) => t,
            Err(e) => format!("ログを読み込めません: {e}"),
        };
        self.detail_of = Some(run.log_path.clone());
    }

    fn refresh_environment(&mut self) {
        self.status = Status::load(&self.cfg.status_path(&self.base));
        match sevenzip::find(&self.cfg.seven_zip_path, &paths::exe_dir()) {
            Ok(p) => {
                self.seven_ok = true;
                self.seven_info = match sevenzip::version(&p) {
                    Some(v) => format!("{}  ({v})", p.display()),
                    None => p.display().to_string(),
                };
            }
            Err(nf) => {
                self.seven_ok = false;
                self.seven_info = nf.message();
            }
        }
        self.task_registered = schedtask::is_registered();
    }

    fn sync_exclude_buffers(&mut self) {
        self.exclude_buffers = self
            .cfg
            .targets
            .iter()
            .map(|t| t.exclude.join("\n"))
            .collect();
    }

    fn apply_exclude_buffers(&mut self) {
        for (t, buf) in self.cfg.targets.iter_mut().zip(self.exclude_buffers.iter()) {
            t.exclude = buf
                .lines()
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .collect();
        }
    }

    fn set_notice(&mut self, msg: impl Into<String>, is_error: bool) {
        self.notice = msg.into();
        self.notice_error = is_error;
    }

    fn save_config(&mut self) {
        self.apply_exclude_buffers();
        let errs = self.cfg.validate(&self.base);
        if !errs.is_empty() {
            self.set_notice(
                format!("設定に問題があります:\n・{}", errs.join("\n・")),
                true,
            );
            return;
        }
        match self.cfg.save(&self.config_path) {
            Ok(()) => {
                self.set_notice(
                    format!("保存しました: {}", self.config_path.display()),
                    false,
                );
                self.refresh_environment();
            }
            Err(e) => self.set_notice(e, true),
        }
    }

    fn start_run(&mut self, ctx: &egui::Context) {
        if self.running || self.monitored.iter().any(|r| !r.progress.finished) {
            return;
        }
        self.apply_exclude_buffers();

        let (tx, rx) = channel::<Msg>();
        self.rx = Some(rx);
        self.lines.clear();
        self.last_summary = None;
        self.running = true;
        self.backup_running = true;
        self.progress = Default::default();
        self.own_identity = crate::monitor::Identity::current().ok();
        self.cancel = Arc::new(AtomicBool::new(false));
        self.tab = Tab::Log;

        let cfg = self.cfg.clone();
        let base = self.base.clone();
        let cancel = self.cancel.clone();
        let opts = RunOptions {
            dry_run: self.dry_run,
            force: self.force,
            only_target: None,
        };
        let done_tx: Sender<Msg> = tx.clone();
        let ctx_for_sink = ctx.clone();
        let ctx_for_done = ctx.clone();
        let config_path = self.config_path.clone();

        std::thread::spawn(move || {
            let log_dir = cfg.log_dir_path(&base);
            let _ = std::fs::create_dir_all(&log_dir);
            let log_path = logging::new_run_log_path(&log_dir);
            let sender = Mutex::new(tx);
            let sink: logging::Sink = Box::new(move |line| {
                if let Ok(s) = sender.lock() {
                    let _ = s.send(Msg::Line(line));
                }
                ctx_for_sink.request_repaint();
            });
            let logger = Logger::new_at(&log_path, false, Some(sink));
            if !opts.dry_run {
                logging::rotate(&log_dir, cfg.log_retention_days, &logger);
            }

            let summary = match winfs::acquire_lock(&cfg.lock_path(&base)) {
                Ok(lock) => {
                    let s = crate::execute(
                        &cfg,
                        &base,
                        &opts,
                        &logger,
                        &cancel,
                        &log_path,
                        &config_path,
                    );
                    drop(lock);
                    s
                }
                Err(e) if winfs::is_locked_by_other(&e) => {
                    logger.error("別のインスタンスが実行中のため、開始できません。");
                    RunSummary {
                        fatal: true,
                        ..Default::default()
                    }
                }
                Err(e) => {
                    logger.error(format!("ロックを取得できません: {e}"));
                    RunSummary {
                        fatal: true,
                        ..Default::default()
                    }
                }
            };

            let _ = done_tx.send(Msg::Done(Box::new(summary)));
            ctx_for_done.request_repaint();
        });
    }

    fn drain(&mut self) {
        let Some(rx) = &self.rx else { return };
        let mut finished = false;
        loop {
            match rx.try_recv() {
                Ok(Msg::Line(l)) => {
                    self.progress.line(&l);
                    self.lines.push(l);
                    // 際限なく溜めない。ファイルには全量が残る。
                    if self.lines.len() > 5000 {
                        self.lines.drain(..1000);
                    }
                }
                Ok(Msg::Done(s)) => {
                    self.last_summary = Some(*s);
                    finished = true;
                }
                Ok(Msg::Auxiliary(result)) => {
                    match result {
                        Ok(text) => {
                            self.diagnostic_text = text;
                            self.notice = "処理が完了しました。".into();
                            self.notice_error = false;
                        }
                        Err(e) => {
                            self.notice = e;
                            self.notice_error = true;
                        }
                    }
                    finished = true;
                }
                Err(_) => break,
            }
        }
        if finished {
            self.running = false;
            self.backup_running = false;
            self.rx = None;
            self.refresh_environment();
            // 実行が終わった時点で記録が書き出されているので、一覧を作り直して
            // 今回の実行を選択状態にする。
            self.refresh_runs(true);
        }
    }
}

fn progress_view(ui: &mut egui::Ui, progress: &crate::monitor::Progress, elapsed: u64) {
    if progress.finished {
        ui.label("処理終了・結果画面待機");
    } else {
        ui.horizontal(|ui| {
            ui.spinner();
            ui.label(if progress.phase.is_empty() {
                "ログ待機"
            } else {
                &progress.phase
            });
        });
    }
    if !progress.target.is_empty() {
        ui.label(format!("{} / {}", progress.target, progress.unit));
    }
    ui.label(format!(
        "完了 {} / スキップ {} / 失敗 {} / 経過 {}",
        progress.completed,
        progress.skipped,
        progress.failed,
        fmt_duration(elapsed as f64)
    ));
    if progress.target_total > 0 {
        ui.add(
            egui::ProgressBar::new(
                (progress.target_done as f32 / progress.target_total as f32).clamp(0.0, 1.0),
            )
            .text(format!(
                "対象内 {}/{}",
                progress.target_done, progress.target_total
            )),
        );
    }
    if let Some(fraction) = progress.fraction {
        ui.add(egui::ProgressBar::new(fraction).show_percentage());
    }
    if !progress.detail.is_empty() {
        ui.label(&progress.detail);
    }
    if !progress.updated.is_empty() {
        ui.label(format!("ログ更新: {}", progress.updated));
    }
}

impl eframe::App for App {
    fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
        self.drain();
        self.drain_monitor();
        if let Some(ep) = &self.endpoint {
            ep.poll(ctx, self.running);
        }
        if self.running {
            ctx.request_repaint_after(std::time::Duration::from_millis(200));
        }

        egui::TopBottomPanel::top("tabs").show(ctx, |ui| {
            ui.add_space(4.0);
            ui.horizontal(|ui| {
                for (tab, label) in [
                    (Tab::Status, "状態"),
                    (Tab::Settings, "設定"),
                    (Tab::Log, "ログ"),
                    (Tab::Recovery, "復元・診断"),
                ] {
                    if ui.selectable_label(self.tab == tab, label).clicked() {
                        self.tab = tab;
                    }
                }
                ui.separator();
                if self.running {
                    ui.spinner();
                    ui.label("実行中…");
                    if ui.button("中断").clicked() {
                        self.cancel.store(true, Ordering::Relaxed);
                    }
                } else if !self.monitored.is_empty() {
                    ui.spinner();
                    if ui.button("進捗").clicked() {
                        self.tab = Tab::Status;
                    }
                } else if ui.button("今すぐ実行").clicked() {
                    self.start_run(ctx);
                }
            });
            ui.add_space(4.0);
        });

        egui::CentralPanel::default().show(ctx, |ui| {
            if !self.notice.is_empty() {
                let color = if self.notice_error {
                    egui::Color32::from_rgb(200, 60, 60)
                } else {
                    egui::Color32::from_rgb(60, 140, 80)
                };
                ui.horizontal(|ui| {
                    ui.label(egui::RichText::new(&self.notice).color(color));
                    if ui.small_button("×").clicked() {
                        self.notice.clear();
                    }
                });
                ui.separator();
            }

            match self.tab {
                Tab::Status => self.status_tab(ui),
                Tab::Settings => self.settings_tab(ui),
                Tab::Log => self.log_tab(ui),
                Tab::Recovery => self.recovery_tab(ui, ctx),
            }
        });
    }
}

impl App {
    fn start_auxiliary(&mut self, ctx: &egui::Context, restoring: bool) {
        if self.running {
            return;
        }
        let (tx, rx) = channel();
        self.rx = Some(rx);
        self.running = true;
        self.cancel = Arc::new(AtomicBool::new(false));
        let cancel = self.cancel.clone();
        let source = PathBuf::from(&self.restore_source);
        let destination = PathBuf::from(&self.restore_destination);
        let password_env = self.restore_password_env.clone();
        let cfg = self.cfg.clone();
        let base = self.base.clone();
        let ctx = ctx.clone();
        self.diagnostic_text.clear();
        std::thread::spawn(move || {
            let result = if restoring {
                (|| {
                    let _lock = winfs::acquire_lock(&cfg.lock_path(&base))
                        .map_err(|e| format!("他の処理が実行中か、ロックを取得できません: {e}"))?;
                    let password = if password_env.trim().is_empty() {
                        None
                    } else {
                        Some(std::env::var(password_env.trim()).map_err(|_| {
                            "指定したパスワード環境変数を読み取れません。".to_string()
                        })?)
                    };
                    let seven = sevenzip::find(&cfg.seven_zip_path, &base).ok();
                    crate::restore::restore(
                        &source,
                        &destination,
                        seven.as_deref(),
                        password.as_deref(),
                        &cancel,
                    )
                })()
            } else {
                schedtask::diagnostics()
            };
            let _ = tx.send(Msg::Auxiliary(result));
            ctx.request_repaint();
        });
    }

    fn recovery_tab(&mut self, ui: &mut egui::Ui, ctx: &egui::Context) {
        egui::ScrollArea::vertical().show(ui, |ui| {
            ui.heading("別フォルダへの復元");
            ui.label("現在のバックアップ、または履歴内の元の名前のフォルダ／7zを選びます（manifest.jsonは選びません）。復元先は空の別フォルダにしてください。");
            ui.add_enabled_ui(!self.running, |ui| {
                egui::Grid::new("restore_form").num_columns(2).show(ui, |ui| {
                    ui.label("復元元");
                    ui.horizontal(|ui| {
                        ui.add(egui::TextEdit::singleline(&mut self.restore_source).desired_width(420.0));
                        if ui.button("フォルダ…").clicked() {
                            if let Some(p) = rfd::FileDialog::new().pick_folder() { self.restore_source = p.display().to_string(); }
                        }
                        if ui.button("7z…").clicked() {
                            if let Some(p) = rfd::FileDialog::new().add_filter("7z", &["7z"]).pick_file() { self.restore_source = p.display().to_string(); }
                        }
                    }); ui.end_row();
                    ui.label("復元先");
                    ui.horizontal(|ui| {
                        ui.add(egui::TextEdit::singleline(&mut self.restore_destination).desired_width(420.0));
                        if ui.button("選択…").clicked() {
                            if let Some(p) = rfd::FileDialog::new().pick_folder() { self.restore_destination = p.display().to_string(); }
                        }
                    }); ui.end_row();
                    ui.label("パスワード環境変数名");
                    ui.text_edit_singleline(&mut self.restore_password_env); ui.end_row();
                });
                if ui.add_enabled(!self.restore_source.trim().is_empty() && !self.restore_destination.trim().is_empty(), egui::Button::new("別フォルダへ復元して検証")).clicked() {
                    self.start_auxiliary(ctx, true);
                }
            });
            ui.separator();
            ui.heading("タスクの診断");
            ui.label("登録された実際の設定を読み取り、起動先・実行時刻・最終結果を確認します。");
            if ui.add_enabled(!self.running, egui::Button::new("診断を取得")).clicked() { self.start_auxiliary(ctx, false); }
            if !self.diagnostic_text.is_empty() { ui.separator(); ui.label(&self.diagnostic_text); }
        });
    }

    fn status_tab(&mut self, ui: &mut egui::Ui) {
        egui::ScrollArea::vertical()
            .auto_shrink([false; 2])
            .show(ui, |ui| {
                self.live_panel(ui);
                egui::CollapsingHeader::new("ターゲット別の状態").default_open(true).show(ui, |ui| {
                    for target in &self.cfg.targets {
                        let identity = crate::status::target_identity(&target.source_dir, &target.destination_dir, target.mode.as_str());
                        let health = self.status.as_ref().and_then(|s| s.targets.get(&target.name.to_lowercase())).filter(|h| h.identity == identity);
                        ui.group(|ui| {
                            ui.label(format!("{}{}", target.name, if target.enabled { "" } else { "（無効）" }));
                            if let Some(h) = health {
                                ui.label(format!("{} / 連続失敗 {} 回", h.last_result, h.consecutive_failures));
                                ui.label(format!("最終確認: {} / 最終書込: {}", to_local(&h.last_verified_utc), to_local(&h.last_written_utc)));
                                let stale = chrono::DateTime::parse_from_rfc3339(&h.last_verified_utc).map(|t|
                                    (chrono::Utc::now() - t.with_timezone(&chrono::Utc)).num_days() >= self.cfg.stale_warning_days as i64).unwrap_or(true);
                                if target.enabled && stale { ui.colored_label(egui::Color32::from_rgb(200, 100, 30), "未確認、または確認から設定日数以上経過しています。"); }
                            } else { ui.label("この設定での確認記録がありません。"); }
                        });
                    }
                });
                ui.heading("前回の実行");
                ui.group(|ui| match &self.status {
                    None => {
                        ui.label("まだ実行記録がありません。");
                    }
                    Some(st) => {
                        ui.label(format!("実行日時: {}", to_local(&st.last_run_utc)));
                        ui.label(format!(
                            "結果: 対象 {} / スキップ {} / 成功 {} / 失敗 {}（所要 {} 秒、終了コード {}）",
                            st.total, st.skipped, st.succeeded, st.failed, st.duration_secs, st.exit_code
                        ));
                        match st.days_since_success() {
                            None => {
                                ui.colored_label(
                                    egui::Color32::from_rgb(200, 60, 60),
                                    "成功した記録がありません。",
                                );
                            }
                            Some(days) => {
                                let text =
                                    format!("最終成功: {}（{days} 日前）", to_local(&st.last_success_utc));
                                if days > self.cfg.stale_warning_days as i64 {
                                    ui.colored_label(
                                        egui::Color32::from_rgb(200, 60, 60),
                                        format!("{text} — {} 日以上成功していません。", self.cfg.stale_warning_days),
                                    );
                                } else {
                                    ui.label(text);
                                }
                            }
                        }
                        for f in &st.failures {
                            ui.colored_label(egui::Color32::from_rgb(200, 60, 60), format!("失敗: {f}"));
                        }
                    }
                });

                if let Some(s) = &self.last_summary {
                    ui.add_space(8.0);
                    ui.heading("今回の実行");
                    ui.group(|ui| {
                        ui.label(format!(
                            "対象 {} / スキップ {} / 成功 {} / 失敗 {}",
                            s.total, s.skipped, s.succeeded, s.failed
                        ));
                        if s.cancelled {
                            ui.label("中断されました。");
                        }
                        for f in &s.failures {
                            ui.colored_label(egui::Color32::from_rgb(200, 60, 60), f);
                        }
                    });
                }

                ui.add_space(8.0);
                ui.heading("実行オプション");
                ui.group(|ui| {
                    ui.add_enabled_ui(!self.running, |ui| {
                        ui.checkbox(&mut self.dry_run, "ドライラン（判定のみ。書き込まない）");
                        ui.checkbox(&mut self.force, "強制（キャッシュを無視して全て処理）");
                        ui.checkbox(&mut self.cfg.deep_verify, "内容まで検証（ファイル内容と保存済み7zを読む）");
                    });
                });

                ui.add_space(8.0);
                ui.heading("7-Zip");
                ui.group(|ui| {
                    if self.seven_ok {
                        ui.label(&self.seven_info);
                    } else {
                        ui.colored_label(egui::Color32::from_rgb(200, 60, 60), &self.seven_info);
                    }
                    ui.horizontal(|ui| {
                        if ui.button("7z.exe を指定…").clicked() {
                            if let Some(p) = rfd::FileDialog::new()
                                .add_filter("実行ファイル", &["exe"])
                                .pick_file()
                            {
                                self.cfg.seven_zip_path = p.display().to_string();
                                self.refresh_environment();
                            }
                        }
                        if ui.button("再検出").clicked() {
                            self.refresh_environment();
                        }
                    });
                });

                ui.add_space(8.0);
                ui.heading("タスクスケジューラ");
                ui.group(|ui| {
                    ui.label(if self.task_registered {
                        format!("タスク「{}」は登録済みです。", schedtask::TASK_NAME)
                    } else {
                        format!("タスク「{}」は未登録です。", schedtask::TASK_NAME)
                    });
                    ui.horizontal(|ui| {
                        ui.label("実行時刻:");
                        ui.add(
                            egui::TextEdit::singleline(&mut self.cfg.schedule_time)
                                .desired_width(60.0),
                        );
                        if ui.button("登録 / 更新").clicked() {
                            let exe = paths::launch_executable();
                            let time = self.cfg.schedule_time.clone();
                            match schedtask::install(&exe, &time) {
                                Ok(()) => {
                                    self.set_notice(format!("毎日 {time} で登録しました。"), false)
                                }
                                Err(e) => self.set_notice(e, true),
                            }
                            self.refresh_environment();
                        }
                        if self.task_registered && ui.button("削除").clicked() {
                            match schedtask::uninstall() {
                                Ok(()) => self.set_notice("タスクを削除しました。", false),
                                Err(e) => self.set_notice(e, true),
                            }
                            self.refresh_environment();
                        }
                    });
                });

                ui.add_space(8.0);
                ui.horizontal(|ui| {
                    if ui.button("ログフォルダを開く").clicked() {
                        open_in_explorer(&self.cfg.log_dir_path(&self.base));
                    }
                    if ui.button("設定ファイルの場所を開く").clicked() {
                        if let Some(d) = self.config_path.parent() {
                            open_in_explorer(d);
                        }
                    }
                });
            });
    }

    fn settings_tab(&mut self, ui: &mut egui::Ui) {
        if self.exclude_buffers.len() != self.cfg.targets.len() {
            self.sync_exclude_buffers();
        }

        // 作業領域の選択ダイアログの初期位置: 設定済みならその場所、無ければ exe の場所。
        let staging_start = {
            let s = self.cfg.staging_dir.trim();
            if s.is_empty() {
                self.base.clone()
            } else {
                PathBuf::from(s)
            }
        };

        egui::ScrollArea::vertical()
            .auto_shrink([false; 2])
            .show(ui, |ui| {
                ui.add_enabled_ui(!self.running, |ui| {
                    egui::CollapsingHeader::new("全体設定")
                        .default_open(true)
                        .show(ui, |ui| {
                            ui.group(|ui| {
                                egui::Grid::new("global")
                                    .num_columns(2)
                                    .spacing([12.0, 6.0])
                                    .show(ui, |ui| {
                                        ui.label("作業領域");
                                        ui.horizontal(|ui| {
                                            ui.add(
                                                egui::TextEdit::singleline(
                                                    &mut self.cfg.staging_dir,
                                                )
                                                .desired_width(460.0)
                                                .hint_text(
                                                    "空欄で %LOCALAPPDATA%\\AutoBackup\\staging",
                                                ),
                                            );
                                            if ui.button("選択…").clicked() {
                                                if let Some(p) = rfd::FileDialog::new()
                                                    .set_directory(&staging_start)
                                                    .pick_folder()
                                                {
                                                    self.cfg.staging_dir = p.display().to_string();
                                                }
                                            }
                                        });
                                        ui.end_row();

                                        ui.label("ログ出力先");
                                        ui.add(
                                            egui::TextEdit::singleline(&mut self.cfg.log_dir)
                                                .desired_width(460.0),
                                        );
                                        ui.end_row();

                                        ui.label("ログ保持日数");
                                        ui.add(egui::Slider::new(
                                            &mut self.cfg.log_retention_days,
                                            0..=365,
                                        ));
                                        ui.end_row();

                                        ui.label("キャッシュファイル");
                                        ui.add(
                                            egui::TextEdit::singleline(&mut self.cfg.cache_file)
                                                .desired_width(460.0),
                                        );
                                        ui.end_row();

                                        ui.label("ステータスファイル");
                                        ui.add(
                                            egui::TextEdit::singleline(&mut self.cfg.status_file)
                                                .desired_width(460.0),
                                        );
                                        ui.end_row();

                                        ui.label("7z.exe のパス");
                                        ui.add(
                                            egui::TextEdit::singleline(
                                                &mut self.cfg.seven_zip_path,
                                            )
                                            .desired_width(460.0)
                                            .hint_text("空欄で自動探索"),
                                        );
                                        ui.end_row();

                                        ui.label("鮮度警告の日数");
                                        ui.add(egui::Slider::new(
                                            &mut self.cfg.stale_warning_days,
                                            0..=30,
                                        ));
                                        ui.end_row();
                                    });

                                ui.checkbox(
                                    &mut self.cfg.verify_destination,
                                    "バックアップ先を検証してからスキップする（強く推奨）",
                                );
                                if !self.cfg.verify_destination {
                                    ui.colored_label(
                                        egui::Color32::from_rgb(200, 60, 60),
                                        "無効にすると、バックアップ先が消えても検出できなくなります。",
                                    );
                                }
                                ui.checkbox(
                                    &mut self.cfg.verify_archive,
                                    "作成したアーカイブを検証する",
                                );
                                ui.checkbox(&mut self.cfg.deep_verify, "内容まで検証（読み取り負荷が増えます）");
                                ui.checkbox(&mut self.cfg.exclude_codex_sandbox_offline, "所有者 CodexSandboxOffline の項目を除外する")
                                    .on_hover_text("フォルダは配下全体を除外します。除外パスはログで確認できます。まずドライランで確認してください。");
                                ui.label(format!("実際の専用作業領域: {}", self.cfg.staging_path(&self.base).display()));
                            });
                        });

                    ui.add_space(10.0);
                    ui.horizontal(|ui| {
                        ui.heading("ターゲット");
                        if ui.button("追加").clicked() {
                            let n = self.cfg.targets.len() + 1;
                            let t = Target {
                                name: format!("Target{n}"),
                                ..Default::default()
                            };
                            self.exclude_buffers.push(t.exclude.join("\n"));
                            self.cfg.targets.push(t);
                        }
                    });

                    let mut remove: Option<usize> = None;
                    for i in 0..self.cfg.targets.len() {
                        let title = format!("{}. {}", i + 1, self.cfg.targets[i].name);
                        // cfg.targets と exclude_buffers を別々に借りるため、
                        // フィールドを個別に取り出してから渡す。
                        let targets = &mut self.cfg.targets;
                        let buffers = &mut self.exclude_buffers;
                        let base = &self.base;
                        ui.push_id(i, |ui| {
                            egui::CollapsingHeader::new(title)
                                .default_open(true)
                                .show(ui, |ui| {
                                    target_editor(
                                        ui,
                                        &mut targets[i],
                                        &mut buffers[i],
                                        i,
                                        &mut remove,
                                        base,
                                    );
                                });
                        });
                    }
                    if let Some(i) = remove {
                        self.cfg.targets.remove(i);
                        self.exclude_buffers.remove(i);
                    }

                    ui.add_space(10.0);
                    ui.horizontal(|ui| {
                        if ui.button("保存").clicked() {
                            self.save_config();
                        }
                        if ui.button("再読み込み").clicked() {
                            match Config::load(&self.config_path) {
                                Ok(c) => {
                                    self.cfg = c;
                                    self.sync_exclude_buffers();
                                    self.refresh_environment();
                                    self.set_notice("再読み込みしました。", false);
                                }
                                Err(e) => self.set_notice(e, true),
                            }
                        }
                    });
                });
            });
    }

    fn log_tab(&mut self, ui: &mut egui::Ui) {
        ui.horizontal(|ui| {
            if ui.button("更新").clicked() {
                self.refresh_runs(false);
            }
            if ui.button("ログフォルダを開く").clicked() {
                open_in_explorer(&self.cfg.log_dir_path(&self.base));
            }
            ui.separator();
            ui.label(format!("{} 件の実行履歴", self.runs.len()));
            if self.running {
                ui.separator();
                ui.spinner();
                ui.label("実行中（完了後に一覧へ反映されます）");
            }
        });
        ui.separator();

        if self.runs.is_empty() && !self.running {
            ui.label("実行履歴がありません。「今すぐ実行」を押すとここに記録されます。");
            return;
        }

        self.ensure_detail_loaded();

        // 4 ブロックを上下に並べる。それぞれ折りたたみ可能で、開いているものだけが
        // 高さを取り合う。
        let open_count = [
            self.show_runs,
            self.show_targets,
            self.show_folders,
            self.show_detail,
        ]
        .iter()
        .filter(|b| **b)
        .count()
        .max(1) as f32;
        // 見出しの高さぶんを引いてから均等割りする
        let share = ((ui.available_height() - 4.0 * 28.0) / open_count).max(90.0);

        self.runs_section(ui, share);
        self.targets_section(ui, share);
        self.folders_section(ui, share);
        self.detail_section(ui, share);
    }

    /// ① ログ一覧 — 実行 1 回 = 1 行。
    fn runs_section(&mut self, ui: &mut egui::Ui, height: f32) {
        let header = egui::CollapsingHeader::new(format!("ログ一覧（{} 件）", self.runs.len()))
            .default_open(true)
            .show(ui, |ui| {
                let mut clicked: Option<usize> = None;
                let selected = self.selected_run;
                let runs = &self.runs;
                table(
                    ui,
                    height,
                    |body| {
                        body.rows(18.0, runs.len(), |mut row| {
                            let i = row.index();
                            row.set_selected(i == selected);
                            let e = &runs[i];
                            match &e.record {
                                Some(r) => {
                                    cell(&mut row, &to_local(&r.started_utc));
                                    cell(&mut row, &fmt_duration(r.duration_secs));
                                    cell(&mut row, &r.targets.len().to_string());
                                    cell(&mut row, &r.counts.folders.to_string());
                                    cell(&mut row, &r.counts.summary());
                                    cell(&mut row, &fmt_bytes(r.written_bytes()));
                                    cell(&mut row, &r.kind_label());
                                    cell(&mut row, &format!("{}/{}", r.warnings, r.errors));
                                    cell(&mut row, &exit_label(r.exit_code));
                                    cell(&mut row, &fmt_bytes(e.log_bytes));
                                }
                                None => {
                                    cell(&mut row, &e.file_name);
                                    for _ in 0..7 {
                                        cell(&mut row, "—");
                                    }
                                    cell(&mut row, "記録なし");
                                    cell(&mut row, &fmt_bytes(e.log_bytes));
                                }
                            }
                            if row.response().clicked() {
                                clicked = Some(i);
                            }
                        });
                    },
                    &[
                        ("開始日時", 150.0),
                        ("所要", 70.0),
                        ("対象数", 60.0),
                        ("フォルダ", 70.0),
                        ("結果", 210.0),
                        ("書込量", 90.0),
                        ("種別", 90.0),
                        ("警告/エラー", 90.0),
                        ("終了", 90.0),
                        ("ログ", 70.0),
                    ],
                );
                if let Some(i) = clicked {
                    self.selected_run = i;
                    self.selected_target = None;
                }
            });
        self.show_runs = header.openness > 0.5;
    }

    /// ② ターゲット一覧 — 選択中のログのターゲット単位。
    fn targets_section(&mut self, ui: &mut egui::Ui, height: f32) {
        let record = self
            .runs
            .get(self.selected_run)
            .and_then(|r| r.record.clone());
        let header = egui::CollapsingHeader::new("ターゲット一覧")
            .default_open(true)
            .show(ui, |ui| {
                let Some(rec) = &record else {
                    ui.label("この実行には構造化記録がありません（旧形式のログ）。");
                    return;
                };
                let mut clicked: Option<usize> = None;
                let selected = self.selected_target;
                table(
                    ui,
                    height,
                    |body| {
                        body.rows(18.0, rec.targets.len(), |mut row| {
                            let i = row.index();
                            row.set_selected(selected == Some(i));
                            let t = &rec.targets[i];
                            cell(&mut row, &t.name);
                            cell(&mut row, &mode_label(&t.mode));
                            cell(&mut row, &to_local(&t.started_utc));
                            cell(&mut row, &fmt_duration(t.duration_secs));
                            cell(&mut row, &t.counts.summary());
                            cell(&mut row, &t.files_included.to_string());
                            cell(&mut row, &fmt_bytes(t.bytes_included));
                            cell(&mut row, &fmt_bytes(t.written_bytes));
                            cell(&mut row, &t.source_dir);
                            cell(&mut row, &t.destination_dir);
                            if row.response().clicked() {
                                clicked = Some(i);
                            }
                        });
                    },
                    &[
                        ("ターゲット", 120.0),
                        ("モード", 80.0),
                        ("開始日時", 150.0),
                        ("所要", 70.0),
                        ("結果", 200.0),
                        ("対象ファイル", 90.0),
                        ("対象容量", 90.0),
                        ("書込量", 90.0),
                        ("元", 260.0),
                        ("先", 260.0),
                    ],
                );
                if let Some(i) = clicked {
                    // 同じ行をもう一度押したら絞り込みを解除する
                    self.selected_target = if self.selected_target == Some(i) {
                        None
                    } else {
                        Some(i)
                    };
                }
                for t in rec.targets.iter().filter(|t| !t.error.is_empty()) {
                    ui.colored_label(
                        egui::Color32::from_rgb(200, 60, 60),
                        format!("{}: {}", t.name, t.error),
                    );
                }
            });
        self.show_targets = header.openness > 0.5;
    }

    /// ③ ターゲット概要 — 選択中のログのフォルダ単位。
    fn folders_section(&mut self, ui: &mut egui::Ui, height: f32) {
        let record = self
            .runs
            .get(self.selected_run)
            .and_then(|r| r.record.clone());
        let filter = self
            .selected_target
            .and_then(|i| record.as_ref().and_then(|r| r.targets.get(i)))
            .map(|t| t.name.clone());

        let title = match &filter {
            Some(name) => format!("ターゲット概要（{name} で絞り込み中）"),
            None => "ターゲット概要".to_string(),
        };
        let header = egui::CollapsingHeader::new(title)
            .default_open(true)
            .show(ui, |ui| {
                let Some(rec) = &record else {
                    ui.label("この実行には構造化記録がありません（旧形式のログ）。");
                    return;
                };
                let rows: Vec<&crate::runlog::FolderRecord> = rec
                    .folders
                    .iter()
                    .filter(|f| filter.as_ref().is_none_or(|n| &f.target == n))
                    .collect();

                table(
                    ui,
                    height,
                    |body| {
                        body.rows(18.0, rows.len(), |mut row| {
                            let f = rows[row.index()];
                            cell(&mut row, &format!("{} \\ {}", f.target, f.sub_folder));
                            cell(&mut row, &to_local(&f.started_utc));
                            cell(&mut row, &fmt_duration(f.duration_secs));
                            outcome_cell(&mut row, &f.outcome);
                            cell(&mut row, &fmt_count(f.files_total));
                            cell(
                                &mut row,
                                &if f.dirs_excluded > 0 {
                                    format!(
                                        "{} ({}dir)",
                                        fmt_count(f.files_excluded),
                                        f.dirs_excluded
                                    )
                                } else {
                                    fmt_count(f.files_excluded)
                                },
                            );
                            cell(&mut row, &fmt_count(f.files_included));
                            cell(&mut row, &fmt_bytes(f.bytes_included));
                            cell(&mut row, &fmt_bytes(f.dest_bytes));
                            cell(
                                &mut row,
                                &f.compression_ratio()
                                    .map(|r| format!("{:.0}%", r * 100.0))
                                    .unwrap_or_else(|| "—".to_string()),
                            );
                            cell(&mut row, &f.detail);
                        });
                    },
                    &[
                        ("ターゲット \\ フォルダ", 220.0),
                        ("開始日時", 150.0),
                        ("所要", 70.0),
                        ("結果", 100.0),
                        ("除外前", 80.0),
                        ("除外", 70.0),
                        ("対象", 70.0),
                        ("対象容量", 90.0),
                        ("成果物", 90.0),
                        ("圧縮率", 70.0),
                        ("詳細", 420.0),
                    ],
                );

                if self.cfg.count_excluded_files {
                    ui.small("「除外前」は除外ディレクトリの中身も数えた実数です。");
                } else {
                    ui.small(
                        "「除外前」には除外ディレクトリ（node_modules 等）の中身は含まれません。\
                         正確に数えるには設定の count_excluded_files を有効にしてください。",
                    );
                }
            });
        self.show_folders = header.openness > 0.5;
    }

    /// ④ ログ詳細 — 原文。
    fn detail_section(&mut self, ui: &mut egui::Ui, height: f32) {
        let name = self
            .runs
            .get(self.selected_run)
            .map(|r| r.file_name.clone())
            .unwrap_or_default();
        let header = egui::CollapsingHeader::new(format!("ログ詳細 {name}"))
            .default_open(true)
            .show(ui, |ui| {
                // 実行中は書き込み途中のファイルを読むよりストリームの方が確実。
                let live = self.running;
                egui::ScrollArea::both()
                    .auto_shrink([false; 2])
                    .max_height(height)
                    .stick_to_bottom(live)
                    .show(ui, |ui| {
                        if live {
                            for line in &self.lines {
                                log_line(ui, line);
                            }
                            return;
                        }
                        if self.detail_text.is_empty() {
                            ui.label("（空のログです）");
                        }
                        for line in self.detail_text.lines() {
                            log_line(ui, line);
                        }
                    });
            });
        self.show_detail = header.openness > 0.5;
    }
}

fn log_line(ui: &mut egui::Ui, line: &str) {
    let color = if line.contains("[ERROR]") {
        Some(egui::Color32::from_rgb(210, 70, 70))
    } else if line.contains("[WARN]") {
        Some(egui::Color32::from_rgb(200, 150, 40))
    } else {
        None
    };
    let text = egui::RichText::new(line).monospace();
    match color {
        Some(c) => ui.colored_label(c, text),
        None => ui.label(text),
    };
}

/// 見出し付きのテーブルを描く共通処理。
fn table(
    ui: &mut egui::Ui,
    height: f32,
    body: impl FnOnce(egui_extras::TableBody<'_>),
    columns: &[(&str, f32)],
) {
    let mut builder = TableBuilder::new(ui)
        .striped(true)
        .sense(egui::Sense::click())
        .max_scroll_height(height)
        .cell_layout(egui::Layout::left_to_right(egui::Align::Center));
    for (_, w) in columns {
        builder = builder.column(
            Column::initial(*w)
                .at_least(40.0)
                .clip(true)
                .resizable(true),
        );
    }
    builder
        .header(20.0, |mut header| {
            for (name, _) in columns {
                header.col(|ui| {
                    ui.strong(*name);
                });
            }
        })
        .body(body);
}

fn cell(row: &mut egui_extras::TableRow<'_, '_>, text: &str) {
    row.col(|ui| {
        ui.label(text);
    });
}

fn outcome_cell(row: &mut egui_extras::TableRow<'_, '_>, outcome: &str) {
    let (label, color) = match outcome {
        "SKIP" => ("スキップ", None),
        "UPLOAD" => ("アップロード", Some(egui::Color32::from_rgb(60, 140, 80))),
        "COPIED" => ("コピー", Some(egui::Color32::from_rgb(60, 140, 80))),
        "COMPRESSED" => ("圧縮", Some(egui::Color32::from_rgb(60, 140, 80))),
        "ERROR" => ("失敗", Some(egui::Color32::from_rgb(210, 70, 70))),
        "ORPHAN" => ("孤立", Some(egui::Color32::from_rgb(200, 150, 40))),
        "DRYRUN" => ("要処理", None),
        other => (other, None),
    };
    row.col(|ui| match color {
        Some(c) => {
            ui.colored_label(c, label);
        }
        None => {
            ui.label(label);
        }
    });
}

fn mode_label(mode: &str) -> String {
    match mode {
        "Copy" => "単純コピー".to_string(),
        "7z_Archive" => "7z 圧縮".to_string(),
        other => other.to_string(),
    }
}

fn exit_label(code: i32) -> String {
    match code {
        0 => "成功".to_string(),
        1 => "部分失敗".to_string(),
        2 => "致命的".to_string(),
        3 => "多重起動".to_string(),
        4 => "中断".to_string(),
        5 => "対象なし".to_string(),
        other => format!("コード {other}"),
    }
}

fn fmt_duration(secs: f64) -> String {
    if secs < 1.0 {
        return format!("{:.0}ms", secs * 1000.0);
    }
    if secs < 60.0 {
        return format!("{secs:.1}秒");
    }
    let total = secs.round() as u64;
    let (h, m, s) = (total / 3600, (total % 3600) / 60, total % 60);
    if h > 0 {
        format!("{h}時間{m}分{s}秒")
    } else {
        format!("{m}分{s}秒")
    }
}

fn fmt_bytes(bytes: u64) -> String {
    const UNITS: [&str; 5] = ["B", "KB", "MB", "GB", "TB"];
    if bytes == 0 {
        return "0".to_string();
    }
    let mut v = bytes as f64;
    let mut i = 0;
    while v >= 1024.0 && i < UNITS.len() - 1 {
        v /= 1024.0;
        i += 1;
    }
    if i == 0 {
        format!("{bytes} B")
    } else {
        format!("{v:.1} {}", UNITS[i])
    }
}

fn fmt_count(n: u64) -> String {
    // 3 桁区切り
    let s = n.to_string();
    let mut out = String::new();
    for (i, c) in s.chars().enumerate() {
        if i > 0 && (s.len() - i) % 3 == 0 {
            out.push(',');
        }
        out.push(c);
    }
    out
}

fn target_editor(
    ui: &mut egui::Ui,
    t: &mut Target,
    exclude_buffer: &mut String,
    i: usize,
    remove: &mut Option<usize>,
    base: &Path,
) {
    egui::Grid::new("target")
        .num_columns(2)
        .spacing([12.0, 6.0])
        .show(ui, |ui| {
            ui.label("名前");
            ui.add(egui::TextEdit::singleline(&mut t.name).desired_width(300.0));
            ui.end_row();

            ui.label("有効");
            ui.checkbox(&mut t.enabled, "このターゲットを実行する");
            ui.end_row();

            ui.label("バックアップ元");
            ui.horizontal(|ui| {
                ui.add(egui::TextEdit::singleline(&mut t.source_dir).desired_width(460.0));
                if ui.button("選択…").clicked() {
                    if let Some(p) = rfd::FileDialog::new().pick_folder() {
                        t.source_dir = p.display().to_string();
                    }
                }
            });
            ui.end_row();

            ui.label("バックアップ先");
            ui.horizontal(|ui| {
                ui.add(egui::TextEdit::singleline(&mut t.destination_dir).desired_width(460.0));
                if ui.button("選択…").clicked() {
                    if let Some(p) = rfd::FileDialog::new().pick_folder() {
                        t.destination_dir = p.display().to_string();
                    }
                }
            });
            ui.end_row();

            ui.label("モード");
            ui.horizontal(|ui| {
                ui.radio_value(&mut t.mode, Mode::Copy, "単純コピー");
                ui.radio_value(&mut t.mode, Mode::SevenZip, "7z 圧縮");
            });
            ui.end_row();

            ui.label("分割");
            ui.checkbox(&mut t.git_units, "Git管理単位");
            ui.end_row();

            ui.label("OneDrive");
            ui.checkbox(&mut t.onedrive.enabled, "アップロードする");
            ui.end_row();
            if t.onedrive.enabled {
                ui.label("クライアントID");
                ui.text_edit_singleline(&mut t.onedrive.client_id);
                ui.end_row();
                ui.label("OneDrive 保存先");
                ui.text_edit_singleline(&mut t.onedrive.remote_folder);
                ui.end_row();
                ui.label("");
                onedrive_connection(ui, &t.onedrive, base);
                ui.end_row();
            }

            if t.mode == Mode::SevenZip {
                ui.label("圧縮レベル");
                ui.add(egui::Slider::new(&mut t.compression_level, 0..=9));
                ui.end_row();

                ui.label("暗号化");
                ui.horizontal(|ui| {
                    ui.add(
                        egui::TextEdit::singleline(&mut t.password_env)
                            .desired_width(260.0)
                            .hint_text("パスワードを入れた環境変数名（空欄で暗号化なし）"),
                    );
                });
                ui.end_row();
            } else {
                ui.label("宛先の掃除");
                ui.checkbox(
                    &mut t.delete_extraneous,
                    "バックアップ元に無いファイルを宛先から削除する",
                );
                ui.end_row();
            }

            ui.label("除外パターン");
            ui.add(
                egui::TextEdit::multiline(exclude_buffer)
                    .desired_width(460.0)
                    .desired_rows(4)
                    .hint_text("1 行に 1 パターン。例: node_modules / *.tmp / ~$*"),
            );
            ui.end_row();
            ui.label("直下ファイル");
            ui.checkbox(&mut t.include_root_files, "元フォルダ直下のファイルも含める");
            ui.end_row();
            ui.label("成果物ごとの旧世代保持数");
            ui.add(egui::DragValue::new(&mut t.history_count).range(0..=10000));
            ui.end_row();
            ui.label("旧世代の保持日数");
            ui.add(egui::DragValue::new(&mut t.history_days).range(0..=36500));
            ui.end_row();
            ui.label("旧世代の容量上限（バイト）");
            ui.add(egui::DragValue::new(&mut t.history_max_bytes).speed(1048576));
            ui.end_row();
            ui.label(""); ui.label("全て0で世代保存なし。成果物ごとに上限を適用し、直近1世代は上限を超えても保持します。"); ui.end_row();
        });

    if ui.button("このターゲットを削除").clicked() {
        *remove = Some(i);
    }
}

#[derive(Default)]
struct OneDriveConnection {
    running: bool,
    message: String,
    cancel: Arc<AtomicBool>,
}

fn onedrive_connection(ui: &mut egui::Ui, settings: &crate::onedrive::Settings, base: &Path) {
    let id = egui::Id::new(("onedrive_connection", settings.client_id.to_lowercase()));
    let state = ui.ctx().data_mut(|data| {
        data.get_temp_mut_or_default::<Arc<Mutex<OneDriveConnection>>>(id)
            .clone()
    });
    let mut current = state.lock().unwrap();
    ui.vertical(|ui| {
        ui.horizontal(|ui| {
            if ui
                .add_enabled(!current.running, egui::Button::new("接続"))
                .clicked()
            {
                current.running = true;
                current.message = "接続を開始しています…".into();
                current.cancel = Arc::new(AtomicBool::new(false));
                let cancel = current.cancel.clone();
                let state = state.clone();
                let settings = settings.clone();
                let lock_path = base.join("autobackup.lock");
                let ctx = ui.ctx().clone();
                std::thread::spawn(move || {
                    let result = (|| {
                        let _lock = winfs::acquire_lock(&lock_path)
                            .map_err(|_| "バックアップ実行中は接続できません。".to_string())?;
                        crate::onedrive::login_cancellable(&settings, &cancel, |message| {
                            state.lock().unwrap().message = message.into();
                            ctx.request_repaint();
                        })
                    })();
                    let mut state = state.lock().unwrap();
                    state.running = false;
                    state.message = match result {
                        Ok(()) => "接続しました。".into(),
                        Err(e) => e,
                    };
                    ctx.request_repaint();
                });
            }
            if current.running && ui.button("接続を中止").clicked() {
                current.cancel.store(true, Ordering::Relaxed);
            }
            ui.hyperlink_to("サインイン画面", "https://microsoft.com/devicelogin");
        });
        if !current.message.is_empty() {
            ui.label(&current.message);
        }
    });
}

fn open_in_explorer(path: &Path) {
    let _ = std::fs::create_dir_all(path);
    let _ = std::process::Command::new("explorer").arg(path).spawn();
}

/// RFC3339(UTC) の文字列をローカル時刻の表示に直す。解釈できなければそのまま返す。
fn to_local(s: &str) -> String {
    if s.is_empty() {
        return "—".to_string();
    }
    match chrono::DateTime::parse_from_rfc3339(s) {
        Ok(t) => t
            .with_timezone(&chrono::Local)
            .format("%Y-%m-%d %H:%M:%S")
            .to_string(),
        Err(_) => s.to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn new_panels_render_at_supported_sizes() {
        let ctx = egui::Context::default();
        install_japanese_font(&ctx);
        let base = std::env::temp_dir().join("autobackup_gui_render_no_config");
        let mut app = App::new(base.clone(), base.join("absent.json"));
        let mut text = String::new();
        fn collect(shape: &egui::epaint::Shape, text: &mut String) {
            match shape {
                egui::epaint::Shape::Text(t) => {
                    text.push_str(&t.galley.job.text);
                    text.push('\n');
                }
                egui::epaint::Shape::Vec(v) => {
                    for s in v {
                        collect(s, text);
                    }
                }
                _ => {}
            }
        }
        for size in [[760.0, 520.0], [1020.0, 740.0]] {
            for tab in [Tab::Status, Tab::Settings, Tab::Recovery] {
                let output = ctx.run(
                    egui::RawInput {
                        screen_rect: Some(egui::Rect::from_min_size(
                            egui::Pos2::ZERO,
                            egui::vec2(size[0], size[1]),
                        )),
                        ..Default::default()
                    },
                    |ctx| {
                        egui::CentralPanel::default().show(ctx, |ui| match tab {
                            Tab::Status => app.status_tab(ui),
                            Tab::Settings => app.settings_tab(ui),
                            Tab::Recovery => app.recovery_tab(ui, ctx),
                            _ => {}
                        });
                    },
                );
                assert!(!output.shapes.is_empty());
                for shape in &output.shapes {
                    collect(&shape.shape, &mut text);
                }
            }
        }
        assert!(text.contains("ターゲット別の状態"));
        assert!(text.contains("別フォルダへの復元"));
        assert!(text.contains("診断を取得"));
    }

    #[test]
    fn empty_timestamp_renders_placeholder() {
        assert_eq!(to_local(""), "—");
    }

    #[test]
    fn durations_scale_by_magnitude() {
        assert_eq!(fmt_duration(0.25), "250ms");
        assert_eq!(fmt_duration(12.34), "12.3秒");
        assert_eq!(fmt_duration(90.0), "1分30秒");
        assert_eq!(fmt_duration(3661.0), "1時間1分1秒");
    }

    #[test]
    fn bytes_scale_by_magnitude() {
        assert_eq!(fmt_bytes(0), "0");
        assert_eq!(fmt_bytes(512), "512 B");
        assert_eq!(fmt_bytes(1024), "1.0 KB");
        assert_eq!(fmt_bytes(1024 * 1024 * 3 / 2), "1.5 MB");
    }

    #[test]
    fn counts_get_thousand_separators() {
        assert_eq!(fmt_count(0), "0");
        assert_eq!(fmt_count(999), "999");
        assert_eq!(fmt_count(1000), "1,000");
        assert_eq!(fmt_count(1234567), "1,234,567");
    }

    #[test]
    fn labels_are_translated() {
        assert_eq!(mode_label("7z_Archive"), "7z 圧縮");
        assert_eq!(mode_label("Copy"), "単純コピー");
        assert_eq!(exit_label(0), "成功");
        assert_eq!(exit_label(3), "多重起動");
        assert_eq!(exit_label(9), "コード 9");
    }

    #[test]
    fn invalid_timestamp_passes_through() {
        assert_eq!(to_local("not-a-date"), "not-a-date");
    }

    #[test]
    fn valid_timestamp_is_reformatted() {
        let out = to_local("2026-07-31T03:00:12Z");
        assert!(out.starts_with("2026-07-31") || out.starts_with("2026-07-30"));
        assert!(!out.contains('T'));
    }
}

/// バックアップを再実行せず、今回の結果だけを閉じるまで表示する。
pub fn show_result(text: String) -> Result<(), String> {
    struct ResultApp {
        text: String,
    }
    impl eframe::App for ResultApp {
        fn update(&mut self, ctx: &egui::Context, _frame: &mut eframe::Frame) {
            egui::CentralPanel::default().show(ctx, |ui| {
                ui.heading("バックアップで問題が見つかりました");
                ui.label("内容を確認してから、このウィンドウを閉じてください。");
                ui.separator();
                egui::ScrollArea::both().show(ui, |ui| {
                    ui.label(&self.text);
                });
            });
        }
    }
    eframe::run_native(
        "AutoBackup — 実行結果",
        eframe::NativeOptions {
            viewport: egui::ViewportBuilder::default()
                .with_inner_size([1000.0, 700.0])
                .with_always_on_top(),
            ..Default::default()
        },
        Box::new(move |cc| {
            install_japanese_font(&cc.egui_ctx);
            Ok(Box::new(ResultApp { text }))
        }),
    )
    .map_err(|e| e.to_string())
}
