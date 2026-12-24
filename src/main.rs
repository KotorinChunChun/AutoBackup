#![cfg_attr(windows, windows_subsystem = "windows")]

//! AutoBackup — サブフォルダ単位の自動バックアップツール。
//!
//! 引数なしで起動すると GUI、`--run` を付けるとサイレント実行（タスクスケジューラ用）。

mod backup;
mod cache;
mod config;
mod copymode;
#[cfg(test)]
mod feature_tests;
mod generations;
mod gitunits;
mod globmatch;
mod gui;
mod logging;
mod management;
mod monitor;
mod onedrive;
mod owner;
mod paths;
mod restore;
mod runlog;
mod scan;
mod schedtask;
mod sevenzip;
mod status;
mod winfs;

use std::path::Path;
use std::process::ExitCode;
use std::sync::atomic::AtomicBool;
use std::time::Instant;

use backup::RunOptions;
use config::Config;
use logging::Logger;
use status::Status;

const VERSION: &str = env!("CARGO_PKG_VERSION");

const HELP: &str = r#"AutoBackup — サブフォルダ単位の自動バックアップツール

使い方:
  autobackup.exe                      GUI を起動します
  autobackup.exe --run                サイレント実行して終了します（タスクスケジューラ用）

オプション:
  --startup                 画面を開かず管理要求を待つ（バックアップは実行しない）
  --run                     バックアップを実行して終了する
  --hide                    非表示で実行し、警告・エラーがある場合だけ結果画面を表示する
  --config <PATH>           設定ファイルを指定する（既定: exe と同じディレクトリの config.json）
  --target <NAME>           指定した名前のターゲットのみ処理する
  --dry-run                 判定のみ行い、バックアップ先へ書き込まない
  --monitor                 運用中のバックアップを監視する画面を開く
  --force                   キャッシュを無視して全サブフォルダを処理する
  --deep-verify             内容ハッシュと保存済み7zを検証して実行する
  --diagnose-task           実タスクの設定と実行状態を表示する（変更しない）
  --onedrive-login          --target で指定したターゲットの個人用OneDriveに接続する
  --restore <PATH>          コピー済みフォルダまたは7zを別の空フォルダへ復元する
  --restore-to <PATH>       復元先（--restore と併用）
  --password-env <NAME>     復元時のパスワードを格納した環境変数名
  --install-task            タスクスケジューラに毎日実行のタスクを登録する
  --time <HH:MM>            --install-task の実行時刻（既定: 設定の schedule_time）
  --uninstall-task          登録したタスクを削除する
  -h, --help                このヘルプを表示する
  -V, --version             バージョンを表示する

終了コード:
  0  全て成功（スキップを含む）
  1  部分失敗（1 つ以上のサブフォルダが失敗）
  2  致命的エラー（設定不備など）
  3  多重起動のため実行せず終了
  4  中断
  5  対象なし
"#;

#[derive(Default, Debug, PartialEq)]
struct Args {
    startup: bool,
    origin: Option<String>,
    run: bool,
    hide: bool,
    config: Option<String>,
    target: Option<String>,
    dry_run: bool,
    monitor: bool,
    force: bool,
    deep_verify: bool,
    diagnose_task: bool,
    onedrive_login: bool,
    restore: Option<String>,
    restore_to: Option<String>,
    password_env: Option<String>,
    install_task: bool,
    uninstall_task: bool,
    time: Option<String>,
    help: bool,
    version: bool,
    error: Option<String>,
}

fn parse_args<I: IntoIterator<Item = String>>(iter: I) -> Args {
    let mut a = Args::default();
    let mut it = iter.into_iter();
    while let Some(arg) = it.next() {
        let mut value = |name: &str, err: &mut Option<String>| -> Option<String> {
            match it.next() {
                Some(v) if !v.starts_with('-') => Some(v),
                _ => {
                    *err = Some(format!("{name} には値が必要です。"));
                    None
                }
            }
        };
        match arg.as_str() {
            "--startup" => a.startup = true,
            "--launch-origin" => a.origin = value("--launch-origin", &mut a.error),
            "--run" => a.run = true,
            "--hide" => {
                a.hide = true;
                a.run = true;
            }
            "--dry-run" => a.dry_run = true,
            "--monitor" => a.monitor = true,
            "--force" => a.force = true,
            "--deep-verify" => a.deep_verify = true,
            "--diagnose-task" => a.diagnose_task = true,
            "--onedrive-login" => a.onedrive_login = true,
            "--restore" => a.restore = value("--restore", &mut a.error),
            "--restore-to" => a.restore_to = value("--restore-to", &mut a.error),
            "--password-env" => a.password_env = value("--password-env", &mut a.error),
            "--install-task" => a.install_task = true,
            "--uninstall-task" => a.uninstall_task = true,
            "-h" | "--help" => a.help = true,
            "-V" | "--version" => a.version = true,
            "--config" => a.config = value("--config", &mut a.error),
            "--target" => a.target = value("--target", &mut a.error),
            "--time" => a.time = value("--time", &mut a.error),
            other => a.error = Some(format!("不明な引数です: {other}")),
        }
        if a.error.is_some() {
            break;
        }
    }
    let actions = usize::from(a.run || a.deep_verify || a.dry_run || a.force)
        + usize::from(a.restore.is_some())
        + usize::from(a.diagnose_task)
        + usize::from(a.onedrive_login)
        + usize::from(a.install_task)
        + usize::from(a.uninstall_task);
    if a.startup && (actions > 0 || a.monitor || a.config.is_some() || a.target.is_some()) {
        a.error = Some("管理起動とバックアップ操作は併用できません。".into());
    }
    if a.origin
        .as_deref()
        .is_some_and(|o| !matches!(o, "direct_task" | "via_kotorintoys" | "host_manual"))
    {
        a.error = Some("起動元が不正です。".into());
    }
    if actions > 1 || (a.monitor && actions > 0) {
        a.error = Some("実行・復元・診断・タスク操作は同時に指定できません。".into());
    }
    if a.restore.is_some() != a.restore_to.is_some() {
        a.error = Some("--restore と --restore-to は一緒に指定してください。".into());
    }
    if a.password_env.is_some() && a.restore.is_none() {
        a.error = Some("--password-env は復元時に指定してください。".into());
    }
    if a.deep_verify || a.dry_run || a.force {
        a.run = true;
    }
    a
}

fn main() -> ExitCode {
    let args = parse_args(std::env::args().skip(1));

    if !args.hide
        && (args.run
            || args.help
            || args.version
            || args.install_task
            || args.uninstall_task
            || args.diagnose_task
            || args.onedrive_login
            || args.restore.is_some()
            || args.error.is_some())
    {
        winfs::attach_console();
    }
    if let Some(e) = &args.error {
        if args.hide {
            show_problem(e);
        }
        eprintln!("{e}\n{HELP}");
        return ExitCode::from(2);
    }
    if args.help {
        println!("{HELP}");
        return ExitCode::SUCCESS;
    }
    if args.version {
        println!("autobackup {VERSION}");
        return ExitCode::SUCCESS;
    }

    let base = if args.monitor {
        args.config
            .as_deref()
            .filter(|p| Path::new(p).is_absolute())
            .and_then(|p| Path::new(p).parent())
            .map(Path::to_path_buf)
            .unwrap_or_else(|| {
                std::env::var_os("LOCALAPPDATA")
                    .map(std::path::PathBuf::from)
                    .unwrap_or_else(paths::data_dir)
                    .join("AutoBackup")
            })
    } else {
        paths::data_dir()
    };
    let config_path = args
        .config
        .as_deref()
        .map(|c| paths::resolve(&base, c))
        .unwrap_or_else(|| base.join("config.json"));

    if args.install_task || args.uninstall_task {
        return ExitCode::from(handle_task(&args, &base, &config_path));
    }

    if args.onedrive_login {
        let result = (|| {
            if args.hide || args.dry_run {
                return Err("OneDrive接続に --hide / --dry-run は使用できません。".into());
            }
            let cfg = Config::load(&config_path)?;
            let target = cfg
                .targets
                .iter()
                .find(|t| {
                    args.target
                        .as_deref()
                        .is_some_and(|name| name.eq_ignore_ascii_case(&t.name))
                })
                .ok_or_else(|| "--target で接続するターゲット名を指定してください。".to_string())?;
            target.onedrive.validate()?;
            let _lock = winfs::acquire_lock(&cfg.lock_path(&base))
                .map_err(|_| "バックアップ実行中は接続できません。".to_string())?;
            onedrive::login(&target.onedrive, |message| println!("{message}"))
        })();
        return match result {
            Ok(()) => {
                println!("OneDriveに接続しました。");
                ExitCode::SUCCESS
            }
            Err(e) => {
                eprintln!("{e}");
                ExitCode::from(2)
            }
        };
    }

    if args.diagnose_task {
        return match schedtask::diagnostics() {
            Ok(text) => {
                println!("{text}");
                ExitCode::SUCCESS
            }
            Err(e) => {
                eprintln!("{e}");
                ExitCode::from(2)
            }
        };
    }
    if let (Some(source), Some(destination)) = (&args.restore, &args.restore_to) {
        let cfg = Config::load(&config_path).unwrap_or_default();
        let _lock = match winfs::acquire_lock(&cfg.lock_path(&base)) {
            Ok(lock) => lock,
            Err(e) => {
                eprintln!("復元用ロックを取得できません: {e}");
                return ExitCode::from(3);
            }
        };
        let seven = sevenzip::find(&cfg.seven_zip_path, &base).ok();
        let password = match args.password_env.as_deref().map(std::env::var).transpose() {
            Ok(value) => value,
            Err(_) => {
                eprintln!("指定したパスワード環境変数を読み取れません。");
                return ExitCode::from(2);
            }
        };
        return match restore::restore(
            Path::new(source),
            Path::new(destination),
            seven.as_deref(),
            password.as_deref(),
            &AtomicBool::new(false),
        ) {
            Ok(message) => {
                println!("{message}");
                ExitCode::SUCCESS
            }
            Err(e) => {
                eprintln!("{e}");
                ExitCode::from(1)
            }
        };
    }

    if args.run {
        let opts = RunOptions {
            dry_run: args.dry_run,
            force: args.force,
            only_target: args.target.clone(),
        };
        ExitCode::from(run_cli(
            &base,
            &config_path,
            &opts,
            args.hide,
            args.deep_verify,
        ))
    } else {
        // GUI ではコンソールウィンドウが不要なので閉じる。
        winfs::free_console();
        let endpoint = if args.monitor || args.config.is_some() || paths::is_packaged() {
            None
        } else {
            let origin = args.origin.unwrap_or_else(|| "standalone".into());
            match management::Endpoint::start(origin) {
                Ok(ep) if args.startup && !ep.wait_for_show() => return ExitCode::SUCCESS,
                Ok(ep) => Some(ep),
                Err(_) if !args.startup && management::activate_existing().is_ok() => {
                    return ExitCode::SUCCESS
                }
                Err(_) => return ExitCode::from(3),
            }
        };
        match gui::run(base, config_path, endpoint) {
            Ok(()) => ExitCode::SUCCESS,
            Err(e) => {
                eprintln!("GUI を起動できません: {e}");
                ExitCode::from(2)
            }
        }
    }
}

fn handle_task(args: &Args, _base: &Path, config_path: &Path) -> u8 {
    if args.uninstall_task {
        return match schedtask::uninstall() {
            Ok(()) => {
                println!("タスク「{}」を削除しました。", schedtask::TASK_NAME);
                0
            }
            Err(e) => {
                eprintln!("{e}");
                2
            }
        };
    }

    let time = args.time.clone().unwrap_or_else(|| {
        Config::load(config_path)
            .map(|c| c.schedule_time)
            .unwrap_or_else(|_| "03:00".to_string())
    });
    let exe = paths::launch_executable();
    match schedtask::install(&exe, &time) {
        Ok(()) => {
            println!(
                "タスク「{}」を登録しました（毎日 {time}）。",
                schedtask::TASK_NAME
            );
            0
        }
        Err(e) => {
            eprintln!("{e}");
            2
        }
    }
}

/// 設定を読み込む。存在しなければテンプレートを生成して中断する（FR-12）。
fn ensure_config(config_path: &Path) -> Result<Config, String> {
    if config_path.exists() {
        return Config::load(config_path);
    }
    Config::template().save(config_path)?;
    Err(format!("設定ファイルを生成しました: {}\nバックアップ元・先を設定し、targets[].enabled を true にしてから再実行してください。", config_path.display()))
}

fn show_problem(message: &str) {
    if let Err(e) = gui::show_result(message.to_string()) {
        rfd::MessageDialog::new()
            .set_title("AutoBackup — 問題が見つかりました")
            .set_description(format!("{message}\n結果画面の起動エラー: {e}"))
            .set_level(rfd::MessageLevel::Error)
            .show();
    }
}

fn run_cli(
    base: &Path,
    config_path: &Path,
    opts: &RunOptions,
    hide: bool,
    deep_verify: bool,
) -> u8 {
    let loaded = if opts.dry_run {
        Config::load(config_path)
    } else {
        ensure_config(config_path)
    };
    let mut cfg = match loaded {
        Ok(c) => c,
        Err(message) => {
            eprintln!("{message}");
            if hide {
                show_problem(&message);
            }
            return 2;
        }
    };
    cfg.deep_verify |= deep_verify;
    let messages = std::sync::Arc::new(std::sync::Mutex::new(Vec::<String>::new()));
    let captured = messages.clone();
    let log_dir = cfg.log_dir_path(base);
    let log_path = logging::new_run_log_path(&log_dir);
    let logger = Logger::new_at(
        &log_path,
        !hide,
        Some(Box::new(move |line| {
            if let Ok(mut lines) = captured.lock() {
                lines.push(line);
            }
        })),
    );
    let code = run_logged(base, config_path, opts, &cfg, &logger, &log_path);
    if hide && needs_result(code, logger.warn_count(), logger.error_count()) {
        let text = messages
            .lock()
            .map(|lines| lines.join("\n"))
            .unwrap_or_default();
        show_problem(&format!(
            "終了コード: {code}\nログ: {}\n\n{text}",
            log_path.display()
        ));
    }
    code
}

fn needs_result(code: u8, warnings: u64, errors: u64) -> bool {
    code != 0 || warnings > 0 || errors > 0
}

fn run_logged(
    base: &Path,
    config_path: &Path,
    opts: &RunOptions,
    cfg: &Config,
    logger: &Logger,
    log_path: &Path,
) -> u8 {
    let log_dir = cfg.log_dir_path(base);
    if !opts.dry_run {
        logging::rotate(&log_dir, cfg.log_retention_days, &logger);
    }

    logger.info(format!("=== AutoBackup {VERSION} 開始 ==="));
    logger.info(format!("設定ファイル: {}", config_path.display()));
    for msg in cfg.validate(base) {
        logger.warn(format!("設定の警告: {msg}"));
    }

    let lock_path = cfg.lock_path(base);
    let _lock = match winfs::acquire_lock(&lock_path) {
        Ok(l) => l,
        Err(e) if winfs::is_locked_by_other(&e) => {
            logger.warn("別のインスタンスが実行中のため、今回は実行しません。");
            return 3;
        }
        Err(e) => {
            logger.error(format!(
                "ロックファイルを取得できません ({}): {e}",
                lock_path.display()
            ));
            return 2;
        }
    };

    let cancel = AtomicBool::new(false);
    let summary = execute(&cfg, base, opts, &logger, &cancel, &log_path, config_path);
    for f in &summary.failures {
        logger.error(format!("失敗: {f}"));
    }
    summary.exit_code() as u8
}

/// CLI と GUI で共有する実行処理。実行後に status.json と実行記録を更新する。
pub fn execute(
    cfg: &Config,
    base: &Path,
    opts: &RunOptions,
    logger: &Logger,
    cancel: &AtomicBool,
    log_path: &Path,
    config_path: &Path,
) -> backup::RunSummary {
    let started = Instant::now();
    let started_utc = status::now_rfc3339();
    let mut summary = backup::run(cfg, base, opts, logger, cancel);
    let elapsed = started.elapsed();
    let duration = elapsed.as_secs();

    logger.info(format!(
        "=== 終了: 対象 {} / スキップ {} / 成功 {} / 失敗 {} / 所要 {} 秒 ===",
        summary.total, summary.skipped, summary.succeeded, summary.failed, duration
    ));

    if !opts.dry_run {
        write_status(cfg, base, &summary, duration, summary.exit_code(), logger);
    }

    // 一覧表示用の構造化記録は、ドライランでも書く（何が処理されるはずだったかを
    // 後から確認できるようにするため）。
    let exit_code = summary.exit_code();
    let cancelled = summary.cancelled;
    let rec = &mut summary.record;
    rec.version = 1;
    rec.tool_version = VERSION.to_string();
    rec.started_utc = started_utc;
    rec.finished_utc = status::now_rfc3339();
    rec.duration_secs = elapsed.as_secs_f64();
    rec.exit_code = exit_code;
    rec.dry_run = opts.dry_run;
    rec.forced = opts.force;
    rec.cancelled = cancelled;
    rec.config_path = config_path.display().to_string();
    rec.log_file = log_path
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_default();
    rec.warnings = logger.warn_count();
    rec.errors = logger.error_count();

    if let Err(e) = summary.record.save(&runlog::record_path_for(log_path)) {
        logger.warn(format!("実行記録を保存できません: {e}"));
    }
    summary
}

fn write_status(
    cfg: &Config,
    base: &Path,
    summary: &backup::RunSummary,
    duration: u64,
    code: i32,
    logger: &Logger,
) {
    let path = cfg.status_path(base);
    let mut prev = Status::load(&path).unwrap_or_default();
    let now = status::now_rfc3339();
    status::update_targets(&mut prev.targets, &summary.record, summary.cancelled, &now);
    let all_selected = cfg.targets.iter().filter(|t| t.enabled).all(|t| {
        summary
            .record
            .targets
            .iter()
            .any(|r| r.name == t.name && r.counts.folders > 0)
    });
    let st = Status {
        last_success_utc: if code == 0 && !summary.cancelled && summary.total > 0 && all_selected {
            now.clone()
        } else {
            prev.last_success_utc
        },
        last_run_utc: now,
        exit_code: code,
        duration_secs: duration,
        total: summary.total,
        skipped: summary.skipped,
        succeeded: summary.succeeded,
        failed: summary.failed,
        failures: summary.failures.clone(),
        targets: prev.targets,
    };
    if let Err(e) = st.save(&path) {
        logger.warn(format!("status.json を保存できません: {e}"));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn monitor_is_gui_only_and_refuses_backup_flags() {
        let a = args(&["--monitor"]);
        assert!(a.monitor && !a.run && a.error.is_none());
        assert!(args(&["--monitor", "--run"]).error.is_some());
    }

    #[test]
    fn startup_never_runs_backup() {
        let a = args(&["--startup", "--launch-origin", "direct_task"]);
        assert!(a.startup && !a.run && a.error.is_none());
        for flag in [
            "--run",
            "--hide",
            "--force",
            "--monitor",
            "--install-task",
            "--uninstall-task",
        ] {
            assert!(args(&["--startup", flag]).error.is_some());
        }
    }

    fn args(v: &[&str]) -> Args {
        parse_args(v.iter().map(|s| s.to_string()))
    }

    #[test]
    fn parses_new_actions_without_ambiguous_combinations() {
        assert!(args(&["--deep-verify"]).run);
        assert!(args(&["--dry-run"]).run);
        assert!(
            args(&["--restore", "C:\\backup", "--restore-to", "C:\\restored"])
                .error
                .is_none()
        );
        assert!(args(&["--restore", "C:\\backup"]).error.is_some());
        assert!(args(&["--run", "--diagnose-task"]).error.is_some());
        assert!(args(&[
            "--restore",
            "C:\\backup",
            "--restore-to",
            "C:\\restored",
            "--dry-run"
        ])
        .error
        .is_some());
        assert!(args(&["--install-task", "--uninstall-task"])
            .error
            .is_some());
    }

    #[test]
    fn status_does_not_promote_cancelled_or_empty_run() {
        let root =
            std::env::temp_dir().join(format!("autobackup_status_guard_{}", std::process::id()));
        std::fs::create_dir_all(&root).unwrap();
        let cfg = Config::default();
        let path = cfg.status_path(&root);
        Status {
            last_success_utc: "2026-01-01T00:00:00Z".into(),
            ..Default::default()
        }
        .save(&path)
        .unwrap();
        let log = Logger::stdout_only();
        write_status(&cfg, &root, &backup::RunSummary::default(), 0, 0, &log);
        assert_eq!(
            Status::load(&path).unwrap().last_success_utc,
            "2026-01-01T00:00:00Z"
        );
        write_status(
            &cfg,
            &root,
            &backup::RunSummary {
                total: 1,
                cancelled: true,
                ..Default::default()
            },
            0,
            0,
            &log,
        );
        assert_eq!(
            Status::load(&path).unwrap().last_success_utc,
            "2026-01-01T00:00:00Z"
        );
        std::fs::remove_dir_all(root).unwrap();
    }

    #[test]
    fn parses_flags() {
        let a = args(&["--run", "--hide", "--force", "--dry-run"]);
        assert!(a.hide);
        assert!(a.run && a.force && a.dry_run);
        assert!(a.error.is_none());
    }

    #[test]
    fn result_visibility() {
        assert!(!needs_result(0, 0, 0));
        for code in 1..=3 {
            assert!(needs_result(code, 0, 0));
        }
        assert!(needs_result(0, 1, 0));
        assert!(needs_result(0, 0, 1));
        assert!(args(&["--hide"]).run);
    }

    #[test]
    fn parses_values() {
        let a = args(&["--run", "--config", r"C:\x\config.json", "--target", "Work"]);
        assert_eq!(a.config.as_deref(), Some(r"C:\x\config.json"));
        assert_eq!(a.target.as_deref(), Some("Work"));
    }

    #[test]
    fn missing_value_is_an_error() {
        assert!(args(&["--config"]).error.is_some());
        assert!(args(&["--config", "--run"]).error.is_some());
    }

    #[test]
    fn unknown_argument_is_an_error() {
        assert!(args(&["--nope"]).error.unwrap().contains("--nope"));
    }

    #[test]
    fn empty_args_means_gui() {
        let a = args(&[]);
        assert!(!a.run && !a.help && a.error.is_none());
    }
}
