//! バックアップ処理本体。
//!
//! ここでの最重要ルールは 2 つ。
//! 1. バックアップ先を実測して検証しない限りスキップしない（FR-40〜45）。
//! 2. 1 件でも失敗したサブフォルダのキャッシュは更新しない（FR-60）。
//!
//! どちらも「バックアップが存在しないのに正常に見える」状態を防ぐためのもの。

use std::cell::Cell;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Instant;

use crate::cache::{self, Cache};
use crate::config::{Config, Mode, Target};
use crate::copymode;
use crate::generations;
use crate::globmatch::Patterns;
use crate::logging::Logger;
use crate::paths;
use crate::runlog::{FolderRecord, RunRecord, TargetRecord};
use crate::scan::{self, DirScan};
use crate::sevenzip;
use crate::status::now_rfc3339;
use crate::winfs::{self, FileTimes};

#[link(name = "kernel32")]
extern "system" {
    fn GetDiskFreeSpaceExW(
        path: *const u16,
        available: *mut u64,
        total: *mut u64,
        free: *mut u64,
    ) -> i32;
}

fn free_bytes(path: &Path) -> Result<u64, String> {
    use std::os::windows::ffi::OsStrExt;
    let mut wide: Vec<u16> = path.as_os_str().encode_wide().collect();
    wide.push(0);
    let mut available = 0;
    let mut total = 0;
    let mut free = 0;
    if unsafe { GetDiskFreeSpaceExW(wide.as_ptr(), &mut available, &mut total, &mut free) } == 0 {
        return Err(format!("{} の空き容量を取得できません", path.display()));
    }
    Ok(available)
}

#[derive(Clone, Debug, Default)]
pub struct RunOptions {
    pub dry_run: bool,
    pub force: bool,
    pub only_target: Option<String>,
}

#[derive(Clone, Debug, Default)]
pub struct RunSummary {
    pub total: u64,
    pub skipped: u64,
    pub succeeded: u64,
    pub failed: u64,
    pub failures: Vec<String>,
    pub fatal: bool,
    pub cancelled: bool,
    /// ログ一覧 UI 用の構造化記録。
    pub record: RunRecord,
}

impl RunSummary {
    pub fn exit_code(&self) -> i32 {
        if self.cancelled {
            4
        } else if self.fatal {
            2
        } else if self.failed > 0 {
            1
        } else if self.total == 0 {
            5
        } else {
            0
        }
    }

    fn fail(&mut self, log: &Logger, who: String, msg: String) {
        self.failed += 1;
        self.failures.push(format!("{who}: {msg}"));
        log.error(format!("{who}: {msg}"));
    }
}

enum Outcome {
    Skip(String),
    Done(String, String),
    Dry(String),
}

pub fn run(
    cfg: &Config,
    base: &Path,
    opts: &RunOptions,
    log: &Logger,
    cancel: &AtomicBool,
) -> RunSummary {
    let mut summary = RunSummary::default();

    // GUI の保存時だけでなく、CLI とスケジュール実行も同じ安全検証を通す。
    let validation = cfg.validate(base);
    if !validation.is_empty() {
        for msg in validation {
            log.error(format!("設定エラー: {msg}"));
        }
        summary.fatal = true;
        return summary;
    }

    // バックアップ先の衝突（元は別でも先の同名サブフォルダが競合する設定）は、
    // 他ターゲットによる無言の上書きと、以後の再検証での相互上書きの振動が
    // 実害として確定しているため、他の警告と違いここで実行そのものを止める。
    // CLI・GUI のどちらの経路からもこの関数を通るため、ここ 1 箇所で防ぐ。
    let collisions = cfg.destination_collisions();
    if !collisions.is_empty() {
        for msg in &collisions {
            log.error(format!("設定エラー: {msg}"));
        }
        log.error("バックアップ先の衝突を解消するまで実行しません。");
        summary.fatal = true;
        return summary;
    }

    if !cfg.verify_destination {
        log.warn(
            "宛先検証が無効です。バックアップ先が失われても検出できません（verify_destination）。",
        );
    }
    if opts.dry_run {
        log.info("ドライラン: バックアップ先への書き込みは行いません。");
    }
    if opts.force {
        log.info("強制モード: キャッシュを無視して全サブフォルダを処理します。");
    }

    let cache_path = cfg.cache_path(base);
    let (mut cache, cache_warn) = Cache::load(&cache_path);
    if let Some(w) = cache_warn {
        log.warn(w);
    }

    let staging = cfg.staging_path(base);
    // ドライランは作業領域も変更しない。
    if !opts.dry_run {
        if let Err(e) = std::fs::create_dir_all(&staging) {
            log.error(format!(
                "作業領域を作成できません ({}): {e}",
                staging.display()
            ));
            summary.fatal = true;
            return summary;
        }
        cleanup_staging(&staging, log);
    }

    let selected: Vec<&Target> = cfg
        .targets
        .iter()
        .filter(|t| t.enabled)
        .filter(|t| match &opts.only_target {
            None => true,
            Some(name) => t.name.eq_ignore_ascii_case(name),
        })
        .collect();

    if selected.is_empty() {
        match &opts.only_target {
            Some(n) => log.error(format!("有効なターゲット「{n}」が見つかりません。")),
            None => log.warn("有効なターゲットがありません。"),
        }
        if opts.only_target.is_some() {
            summary.fatal = true;
        }
        return summary;
    }

    for t in selected {
        if cancel.load(Ordering::Relaxed) {
            summary.cancelled = true;
            log.warn("中断が要求されました。");
            break;
        }
        process_target(
            cfg,
            base,
            t,
            opts,
            log,
            cancel,
            &mut cache,
            &cache_path,
            &staging,
            &mut summary,
        );
    }

    summary
}

#[allow(clippy::too_many_arguments)]
fn process_target(
    cfg: &Config,
    _base: &Path,
    t: &Target,
    opts: &RunOptions,
    log: &Logger,
    cancel: &AtomicBool,
    cache: &mut Cache,
    cache_path: &Path,
    staging: &Path,
    summary: &mut RunSummary,
) {
    log.info(format!(
        "--- ターゲット「{}」 モード={} 元={} 先={}",
        t.name,
        t.mode.as_str(),
        t.source_dir,
        t.destination_dir
    ));

    let src = PathBuf::from(&t.source_dir);
    let configured_dst = PathBuf::from(&t.destination_dir);
    let dst = if t.git_units {
        configured_dst.join("_git_units")
    } else {
        configured_dst.clone()
    };
    let who = format!("ターゲット「{}」", t.name);

    let target_started = Instant::now();
    let mut trec = TargetRecord {
        name: t.name.clone(),
        mode: t.mode.as_str().to_string(),
        source_dir: t.source_dir.clone(),
        destination_dir: t.destination_dir.clone(),
        started_utc: now_rfc3339(),
        ..Default::default()
    };

    if !src.is_dir() {
        abort_target(
            summary,
            log,
            trec,
            target_started,
            who,
            format!("バックアップ元が存在しません: {}", src.display()),
        );
        return;
    }
    match crate::owner::excluded(&src, cfg.exclude_codex_sandbox_offline) {
        Ok(true) => {
            log.info(format!(
                "[OWNER EXCLUDE] {}（{}）",
                src.display(),
                crate::owner::REASON
            ));
            finish_target(summary, trec, target_started);
            return;
        }
        Ok(false) => {}
        Err(e) => {
            abort_target(summary, log, trec, target_started, who, e);
            return;
        }
    }
    if paths::is_within(&src, &configured_dst) || paths::is_within(&configured_dst, &src) {
        abort_target(
            summary,
            log,
            trec,
            target_started,
            who,
            "バックアップ元と先が同一、または包含関係にあります。".to_string(),
        );
        return;
    }
    if !opts.dry_run {
        let capacity_path = if dst.exists() {
            dst.as_path()
        } else {
            dst.parent().unwrap_or(&dst)
        };
        match free_bytes(capacity_path) {
            Ok(free) => log.info(format!("{who}: 宛先の空き容量は {free} バイトです。")),
            Err(_) => log.warn(format!("{who}: 宛先の空き容量を確認できません。")),
        }
        if let Err(e) = std::fs::create_dir_all(&dst) {
            abort_target(
                summary,
                log,
                trec,
                target_started,
                who,
                format!("バックアップ先を作成できません ({}): {e}", dst.display()),
            );
            return;
        }
        cleanup_dest_temp(&dst, log);
    }

    // 7z モードに必要な前提を先に解決する。ここで失敗したらターゲットごと中止（FR-62）。
    let mut seven: Option<PathBuf> = None;
    let mut password: Option<String> = None;
    if t.mode == Mode::SevenZip {
        match sevenzip::find(&cfg.seven_zip_path, &paths::exe_dir()) {
            Ok(p) => {
                log.info(format!("7z.exe: {}", p.display()));
                seven = Some(p);
            }
            Err(nf) => {
                abort_target(summary, log, trec, target_started, who, nf.message());
                return;
            }
        }
        if !t.password_env.trim().is_empty() {
            match std::env::var(t.password_env.trim()) {
                Ok(v) if !v.is_empty() => password = Some(v),
                _ => {
                    abort_target(
                        summary,
                        log,
                        trec,
                        target_started,
                        who,
                        format!(
                            "暗号化パスワードの環境変数「{}」が設定されていません。\
                             暗号化なしで保存することは避けるため、処理を中止します。",
                            t.password_env.trim()
                        ),
                    );
                    return;
                }
            }
        }
    } else if !t.password_env.trim().is_empty() {
        log.warn(format!(
            "{who}: Copy モードでは password_env は無視されます。"
        ));
    }

    let pats = Patterns::new(&t.exclude);
    if !pats.is_empty() {
        log.info(format!("除外パターン: {}", t.exclude.join(", ")));
    }
    let subs = match list_subfolders(&src, &pats) {
        Ok(v) => v,
        Err(e) => {
            abort_target(summary, log, trec, target_started, who, e);
            return;
        }
    };
    let mut subs = subs;
    if cfg.exclude_codex_sandbox_offline {
        let mut included = Vec::new();
        for sub in subs {
            match crate::owner::excluded(&src.join(&sub), true) {
                Ok(true) => log.info(format!(
                    "[OWNER EXCLUDE] {}（{}）",
                    src.join(&sub).display(),
                    crate::owner::REASON
                )),
                Ok(false) => included.push(sub),
                Err(e) => {
                    abort_target(summary, log, trec, target_started, who, e);
                    return;
                }
            }
        }
        subs = included;
    }
    let root_scan = match scan::scan_root_files_with_owner(
        &src,
        &pats,
        Some(cancel),
        cfg.exclude_codex_sandbox_offline,
    ) {
        Ok(s) => s,
        Err(e) => {
            abort_target(summary, log, trec, target_started, who, e);
            return;
        }
    };
    if !t.include_root_files && root_scan.file_count() > 0 {
        log.warn(format!(
            "{}: 直下の {} ファイルは対象外です。設定「直下ファイル」で含められます。",
            t.name,
            root_scan.file_count()
        ));
    }
    for (path, reason) in &root_scan.excluded_paths {
        if reason == crate::owner::REASON {
            log.info(format!(
                "[OWNER EXCLUDE] {}（{reason}）",
                src.join(path).display()
            ));
        }
    }
    if opts.dry_run {
        for (path, reason) in &root_scan.excluded_paths {
            log.info(format!("[DRYRUN EXCLUDE] {path}（{reason}）"));
        }
        if let Ok(entries) = std::fs::read_dir(&src) {
            for entry in entries.flatten() {
                let name = entry.file_name().to_string_lossy().to_string();
                if entry.file_type().is_ok_and(|ft| ft.is_dir()) {
                    if let Some(reason) = pats.reason(&name, &name) {
                        log.info(format!("[DRYRUN EXCLUDE] {name}/（{reason}、配下全体）"));
                    }
                }
            }
        }
    }
    if t.include_root_files {
        subs.push("__root_files__".to_string());
    }
    if t.git_units {
        let tops: Vec<String> = subs
            .iter()
            .filter(|s| *s != "__root_files__")
            .cloned()
            .collect();
        subs = match crate::gitunits::discover(
            &src,
            &tops,
            &t.exclude,
            cfg.exclude_codex_sandbox_offline,
            cancel,
            &|message| log.info(message),
        ) {
            Ok(units) => units,
            Err(e) => {
                if cancel.load(Ordering::Relaxed) {
                    summary.cancelled = true;
                }
                abort_target(summary, log, trec, target_started, who, e);
                return;
            }
        };
        if t.include_root_files && !subs.iter().any(|s| s == ".") {
            subs.push("__root_files__".into());
        }
        log.info(format!(
            "Git管理単位: {} 件（管理外領域を含む）",
            subs.len()
        ));
    }
    if subs.is_empty() {
        log.warn(format!("{who}: 直下にサブフォルダがありません。"));
    }
    log.info(format!("処理単位: {} 件", subs.len()));

    for sub in &subs {
        if cancel.load(Ordering::Relaxed) {
            summary.cancelled = true;
            finish_target(summary, trec, target_started);
            return;
        }
        summary.total += 1;

        let artifact = if t.git_units {
            crate::gitunits::name(sub)
        } else {
            sub.clone()
        };
        let mut unit_target = t.clone();
        let mut scoped_pats = pats.clone();
        if t.git_units {
            let mut local = crate::gitunits::children(sub, &subs);
            local.push(".git".into());
            let prefix = sub
                .split_once('/')
                .map(|(_, tail)| format!("{tail}/"))
                .unwrap_or_default();
            scoped_pats = Patterns::scoped(&t.exclude, &prefix, &local);
            unit_target.exclude.extend(local.iter().cloned());
        }
        let ctx = SubContext {
            cfg,
            t: &unit_target,
            opts,
            src: &src,
            dst: &dst,
            sub,
            artifact: &artifact,
            pats: &scoped_pats,
            staging,
            seven: seven.as_deref(),
            password: password.as_deref(),
            cancel,
        };

        let mut rec = FolderRecord {
            target: t.name.clone(),
            sub_folder: sub.clone(),
            started_utc: now_rfc3339(),
            ..Default::default()
        };
        let folder_started = Instant::now();

        let outcome = process_sub(&ctx, log, cache, &mut rec).and_then(|outcome| {
            if !t.onedrive.enabled {
                return Ok(outcome);
            }
            let artifact = destination_path(t.mode, &dst, &artifact);
            if opts.dry_run {
                log.info(format!(
                    "[DRYRUN OneDrive] {} → {}/{}",
                    artifact.display(),
                    t.onedrive.remote_folder,
                    artifact.file_name().unwrap_or_default().to_string_lossy()
                ));
                return Ok(outcome);
            }
            log.info(format!("{} / {}: OneDriveへアップロード中", t.name, sub));
            crate::onedrive::upload(&t.onedrive, &artifact, cancel)?;
            log.info(format!("{} / {}: OneDriveアップロード完了", t.name, sub));
            Ok(match outcome {
                Outcome::Done(tag, detail) => {
                    Outcome::Done(tag, format!("{detail} / OneDrive送信完了"))
                }
                Outcome::Skip(reason) => {
                    Outcome::Done("UPLOAD".into(), format!("{reason} / OneDrive送信完了"))
                }
                other => other,
            })
        });
        match outcome {
            Err(e) => {
                if cancel.load(Ordering::Relaxed) {
                    summary.cancelled = true;
                }
                summary.failed += 1;
                trec.counts.failed += 1;
                summary
                    .failures
                    .push(format!("{} / {}: {}", t.name, sub, e));
                log.result("ERROR", &t.name, sub, &e);
                rec.outcome = "ERROR".to_string();
                rec.detail = e;
            }
            Ok(Outcome::Skip(reason)) => {
                summary.skipped += 1;
                trec.counts.skipped += 1;
                log.result("SKIP", &t.name, sub, &reason);
                rec.outcome = "SKIP".to_string();
                rec.detail = reason;
            }
            Ok(Outcome::Dry(reason)) => {
                summary.succeeded += 1;
                trec.counts.succeeded += 1;
                log.result("DRYRUN", &t.name, sub, &reason);
                rec.outcome = "DRYRUN".to_string();
                rec.detail = reason;
            }
            Ok(Outcome::Done(tag, detail)) => {
                summary.succeeded += 1;
                trec.counts.succeeded += 1;
                log.result(&tag, &t.name, sub, &detail);
                rec.outcome = tag;
                rec.detail = detail;
                if let Err(e) = cache.save(cache_path) {
                    // キャッシュ保存の失敗はバックアップ自体の失敗ではないが、
                    // 次回に無駄な再処理が起きるため警告する。
                    log.warn(format!("キャッシュを保存できません: {e}"));
                }
            }
        }

        rec.duration_secs = folder_started.elapsed().as_secs_f64();
        trec.counts.folders += 1;
        trec.files_included += rec.files_included;
        trec.bytes_included += rec.bytes_included;
        trec.written_bytes += rec.written_bytes;
        summary.record.folders.push(rec);
    }

    let artifacts: Vec<String> = subs
        .iter()
        .map(|s| {
            if t.git_units {
                crate::gitunits::name(s)
            } else {
                s.clone()
            }
        })
        .collect();
    trec.counts.orphan = report_orphans(t, &dst, &artifacts, log, &mut summary.record.folders);
    finish_target(summary, trec, target_started);
}

/// ターゲット記録を締めて実行記録へ積む。
fn finish_target(summary: &mut RunSummary, mut trec: TargetRecord, started: Instant) {
    trec.duration_secs = started.elapsed().as_secs_f64();
    summary.record.counts.add(&trec.counts);
    summary.record.targets.push(trec);
}

/// ターゲット全体に影響するエラーで中止する（FR-62）。記録にも理由を残す。
fn abort_target(
    summary: &mut RunSummary,
    log: &Logger,
    mut trec: TargetRecord,
    started: Instant,
    who: String,
    msg: String,
) {
    trec.error = msg.clone();
    trec.counts.failed += 1;
    summary.fail(log, who, msg);
    finish_target(summary, trec, started);
}

struct SubContext<'a> {
    cfg: &'a Config,
    t: &'a Target,
    opts: &'a RunOptions,
    src: &'a Path,
    dst: &'a Path,
    sub: &'a str,
    artifact: &'a str,
    pats: &'a Patterns,
    staging: &'a Path,
    seven: Option<&'a Path>,
    password: Option<&'a str>,
    cancel: &'a AtomicBool,
}

fn process_sub(
    ctx: &SubContext,
    log: &Logger,
    cache: &mut Cache,
    rec: &mut FolderRecord,
) -> Result<Outcome, String> {
    let preserved = Cell::new(false);
    match process_sub_once(ctx, log, cache, rec, &preserved) {
        Err(e) if e.contains("処理中にバックアップ元が変化") => {
            log.warn(format!(
                "{} / {}: 元データの変化を検出したため 1 回だけ再試行します。",
                ctx.t.name, ctx.sub
            ));
            process_sub_once(ctx, log, cache, rec, &preserved)
        }
        result => result,
    }
}

fn process_sub_once(
    ctx: &SubContext,
    log: &Logger,
    cache: &mut Cache,
    rec: &mut FolderRecord,
    preserved: &Cell<bool>,
) -> Result<Outcome, String> {
    let is_root_files = ctx.t.include_root_files && ctx.sub == "__root_files__";
    let sub_src = if is_root_files {
        ctx.src.to_path_buf()
    } else {
        ctx.src.join(ctx.sub)
    };
    log.info(format!("{} / {}: 走査中", ctx.t.name, ctx.sub));
    let scan_started = Instant::now();
    let scan = if is_root_files {
        scan::scan_root_files_with_owner(
            &sub_src,
            ctx.pats,
            Some(ctx.cancel),
            ctx.cfg.exclude_codex_sandbox_offline,
        )?
    } else {
        scan::scan_dir_observed(
            &sub_src,
            ctx.pats,
            scan::ScanOptions {
                count_excluded: ctx.cfg.count_excluded_files,
                exclude_codex_sandbox_offline: ctx.cfg.exclude_codex_sandbox_offline,
            },
            Some(ctx.cancel),
            Some(&|message| log.info(message)),
        )?
    };
    rec.scan_duration_secs = scan_started.elapsed().as_secs_f64();
    if rec.scan_duration_secs >= 30.0 {
        log.warn(format!("{} / {}: 走査に {:.1} 秒かかりました。巨大データは対象を分割するか Copy モードを検討してください。", ctx.t.name, ctx.sub, rec.scan_duration_secs));
    }

    // 走査でわかる統計は、この先で失敗しても残せるようここで記録しておく。
    rec.files_total = scan.total_files_before_exclude();
    rec.files_excluded = scan.excluded_files;
    rec.dirs_excluded = scan.excluded_dirs;
    rec.files_included = scan.file_count();
    rec.dirs_included = scan.dirs.len() as u64;
    rec.bytes_included = scan.total_bytes;
    log.info(format!(
        "{} / {}: 走査 {:.3} 秒 / {} ファイル / {} バイト",
        ctx.t.name,
        ctx.sub,
        rec.scan_duration_secs,
        scan.file_count(),
        scan.total_bytes
    ));
    for (path, reason) in &scan.excluded_paths {
        if reason == scan::LINK_REASON {
            log.info(format!(
                "[LINK EXCLUDE] {}（{reason}）",
                sub_src.join(path).display()
            ));
        }
        if reason == crate::owner::REASON {
            log.info(format!(
                "[OWNER EXCLUDE] {}（{reason}）",
                sub_src.join(path).display()
            ));
        }
    }
    if ctx.opts.dry_run {
        for (path, reason) in &scan.excluded_paths {
            log.info(format!("[DRYRUN EXCLUDE] {} / {path}（{reason}）", ctx.sub));
        }
    }

    let source_content_hash = if ctx.cfg.deep_verify {
        Some(scan::content_hash(&sub_src, &scan, Some(ctx.cancel))?)
    } else {
        None
    };
    let source_hash_for_cache = source_content_hash.as_ref().unwrap_or(&scan.hash);

    let config_fingerprint = target_config_fingerprint(ctx.t, ctx.cfg);
    let key = cache::make_key_with_config(
        ctx.t.mode.as_str(),
        ctx.src,
        ctx.dst,
        ctx.sub,
        &config_fingerprint,
    );
    let dest_path = destination_path(ctx.t.mode, ctx.dst, ctx.artifact);

    let deletion_pending = ctx.t.mode == Mode::Copy
        && ctx.t.delete_extraneous
        && dest_path.is_dir()
        && !no_extra_files(&dest_path, &scan)?;
    if !ctx.opts.force && !deletion_pending {
        // パスワード値は保存・比較しない。暗号化時は値変更を見逃さないよう再生成する。
        if ctx.t.password_env.trim().is_empty() {
            if let Some(entry) = cache.get(&key) {
                if entry.source_hash == *source_hash_for_cache {
                    if ctx.cfg.deep_verify {
                        let ok = match ctx.t.mode {
                            Mode::Copy => {
                                copy_destination_matches(
                                    &sub_src,
                                    &dest_path,
                                    &scan,
                                    Some(ctx.cancel),
                                )? && (!ctx.t.delete_extraneous
                                    || no_extra_files(&dest_path, &scan)?)
                            }
                            Mode::SevenZip => {
                                sevenzip::test_archive_cancellable(
                                    ctx.seven.ok_or_else(|| {
                                        "7z.exe が解決されていません。".to_string()
                                    })?,
                                    &dest_path,
                                    ctx.password,
                                    ctx.cancel,
                                )
                                .is_ok()
                                    && !entry.destination_content_hash.is_empty()
                                    && scan::file_hash(&dest_path, Some(ctx.cancel))?
                                        == entry.destination_content_hash
                            }
                        };
                        if ok {
                            return Ok(Outcome::Skip("変更なし / 内容検証 OK".to_string()));
                        }
                        log.warn(format!(
                            "{} / {}: 深い宛先検証が不一致です。再生成します。",
                            ctx.t.name, ctx.sub
                        ));
                    } else if !ctx.cfg.verify_destination {
                        return Ok(Outcome::Skip("変更なし（宛先検証は無効）".to_string()));
                    } else {
                        match dest_fingerprint(ctx.t.mode, &dest_path, ctx.pats) {
                            Ok(fp) if !fp.is_empty() && fp == entry.dest_fingerprint => {
                                return Ok(Outcome::Skip("変更なし / 宛先検証 OK".to_string()));
                            }
                            Ok(fp) => {
                                let why = if fp.is_empty() {
                                    "バックアップ先が存在しません"
                                } else {
                                    "バックアップ先が前回の記録と一致しません"
                                };
                                log.warn(format!(
                                    "{} / {}: {why}。再度バックアップします。",
                                    ctx.t.name, ctx.sub
                                ));
                            }
                            Err(e) => {
                                log.warn(format!(
                            "{} / {}: バックアップ先を検証できません ({e})。再度バックアップします。",
                            ctx.t.name, ctx.sub
                        ));
                            }
                        }
                    }
                }
            }
        }
    }

    if ctx.opts.dry_run {
        if ctx.t.mode == Mode::Copy {
            match scan::scan_dir_optional(&dest_path, &Patterns::default())? {
                Some(dest) => {
                    let old: std::collections::BTreeMap<_, _> = dest
                        .entries
                        .iter()
                        .map(|e| (&e.rel, (e.size, e.mtime)))
                        .collect();
                    let new: std::collections::BTreeMap<_, _> = scan
                        .entries
                        .iter()
                        .map(|e| (&e.rel, (e.size, e.mtime)))
                        .collect();
                    for (p, v) in &new {
                        log.info(if old.get(*p).is_none() {
                            format!("[DRYRUN ADD] {} / {}", ctx.sub, p)
                        } else if old.get(*p) != Some(v)
                            || (ctx.cfg.deep_verify
                                && !copymode::files_equal(
                                    &sub_src.join(p),
                                    &dest_path.join(p),
                                    Some(ctx.cancel),
                                )?)
                        {
                            format!("[DRYRUN UPDATE] {} / {}", ctx.sub, p)
                        } else {
                            continue;
                        });
                    }
                    if ctx.t.delete_extraneous {
                        for p in old
                            .keys()
                            .filter(|p| !new.contains_key(**p) && !p.ends_with(winfs::TEMP_SUFFIX))
                        {
                            log.info(format!("[DRYRUN DELETE] {} / {}", ctx.sub, p));
                        }
                    }
                }
                None => {
                    for e in &scan.entries {
                        log.info(format!("[DRYRUN ADD] {} / {}", ctx.sub, e.rel));
                    }
                }
            }
        } else {
            log.info(format!(
                "[DRYRUN ARCHIVE] {} を{}",
                dest_path.display(),
                if dest_path.exists() {
                    "再生成"
                } else {
                    "新規作成"
                }
            ));
            for file in &scan.entries {
                log.info(format!("[DRYRUN INCLUDE] {} / {}", ctx.sub, file.rel));
            }
        }
        if rec.files_excluded > 0 || rec.dirs_excluded > 0 {
            log.info(format!(
                "[DRYRUN EXCLUDE] {}: ファイル {} 件 / ディレクトリ {} 件",
                ctx.sub, rec.files_excluded, rec.dirs_excluded
            ));
        }
        let what = match ctx.t.mode {
            Mode::Copy => "コピー",
            Mode::SevenZip => "圧縮",
        };
        return Ok(Outcome::Dry(format!(
            "{what}が必要です（{} ファイル / {} バイト）",
            scan.file_count(),
            scan.total_bytes
        )));
    }

    // スキップ判定後にだけ容量を要求する。Copy は書き換える候補全体を上限として
    // 見積もり、7z は staging に元データ一式を置ける容量を確認する。
    let history_bytes =
        if ctx.t.history_count > 0 || ctx.t.history_days > 0 || ctx.t.history_max_bytes > 0 {
            if dest_path.is_dir() {
                scan::scan_dir_optional(&dest_path, &Patterns::default())?
                    .map(|s| s.total_bytes)
                    .unwrap_or(0)
            } else {
                std::fs::metadata(&dest_path).map(|m| m.len()).unwrap_or(0)
            }
        } else {
            0
        };
    let changed_bytes = if ctx.t.mode == Mode::Copy {
        let mut bytes = 0u64;
        for file in &scan.entries {
            let path = dest_path.join(&file.rel);
            let same = std::fs::metadata(&path).ok().is_some_and(|m| {
                m.len() == file.size
                    && m.modified().map(winfs::systemtime_to_secs).ok() == Some(file.mtime)
            });
            if !same
                || (ctx.cfg.deep_verify
                    && !copymode::files_equal(&sub_src.join(&file.rel), &path, Some(ctx.cancel))?)
            {
                bytes = bytes.saturating_add(file.size);
            }
        }
        bytes
    } else {
        scan.total_bytes.saturating_add(65536)
    };
    let required = changed_bytes.saturating_add(history_bytes);
    let target_free = free_bytes(ctx.dst).map_err(|e| format!("宛先容量確認: {e}"))?;
    if target_free < required {
        return Err(format!(
            "宛先の空き容量が不足しています（必要 {required} バイト、空き {target_free} バイト）。"
        ));
    }
    if ctx.t.mode == Mode::SevenZip {
        let staging_free = free_bytes(ctx.staging).map_err(|e| format!("作業領域容量確認: {e}"))?;
        let staging_required = scan
            .total_bytes
            .saturating_mul(
                if is_root_files || ctx.t.git_units || ctx.cfg.exclude_codex_sandbox_offline {
                    2
                } else {
                    1
                },
            )
            .saturating_add(65536);
        if staging_free < staging_required {
            return Err(format!("作業領域の空き容量が不足しています（必要 {required} バイト、空き {staging_free} バイト）。"));
        }
    }

    let (tag, detail) = match ctx.t.mode {
        Mode::Copy => {
            log.info(format!(
                "{} / {}: コピー中（{} ファイル）",
                ctx.t.name,
                ctx.sub,
                scan.file_count()
            ));
            preserve_once(&dest_path, ctx.t, preserved)?;
            let stats = copymode::copy_tree_observed(
                &sub_src,
                &dest_path,
                &scan,
                ctx.t.delete_extraneous,
                ctx.cfg.deep_verify,
                Some(ctx.cancel),
                Some(&|message| log.info(message)),
            )?;
            rec.copied_files = stats.copied;
            rec.reused_files = stats.reused;
            rec.deleted_files = stats.deleted;
            rec.written_bytes = stats.bytes;
            rec.dest_bytes = scan.total_bytes;
            ("COPIED".to_string(), stats.summary())
        }
        Mode::SevenZip => {
            log.info(format!(
                "{} / {}: 圧縮・検証中（中断できます）",
                ctx.t.name, ctx.sub
            ));
            let size = make_archive(ctx, &scan, &dest_path, log, preserved)?;
            rec.written_bytes = size;
            rec.dest_bytes = size;
            ("COMPRESSED".to_string(), format!("{size} バイト"))
        }
    };

    // コピー／圧縮の間に元が変わった成果物は成功キャッシュへ登録しない。
    let after = if is_root_files {
        scan::scan_root_files_with_owner(
            &sub_src,
            ctx.pats,
            Some(ctx.cancel),
            ctx.cfg.exclude_codex_sandbox_offline,
        )?
    } else {
        scan::scan_dir_cancellable(
            &sub_src,
            ctx.pats,
            scan::ScanOptions {
                count_excluded: ctx.cfg.count_excluded_files,
                exclude_codex_sandbox_offline: ctx.cfg.exclude_codex_sandbox_offline,
            },
            Some(ctx.cancel),
        )?
    };
    if after.hash != scan.hash
        || (ctx.cfg.deep_verify
            && scan::content_hash(&sub_src, &after, Some(ctx.cancel))? != *source_hash_for_cache)
    {
        return Err("処理中にバックアップ元が変化しました。次回に再試行します。".to_string());
    }

    let fp = dest_fingerprint(ctx.t.mode, &dest_path, ctx.pats).unwrap_or_default();
    if fp.is_empty() {
        return Err("バックアップ後の宛先を確認できませんでした。".to_string());
    }
    if ctx.cfg.deep_verify
        && ctx.t.mode == Mode::Copy
        && !copy_destination_matches(&sub_src, &dest_path, &scan, Some(ctx.cancel))?
    {
        return Err("バックアップ後の内容が元データと一致しません。".into());
    }
    let destination_content_hash = if ctx.cfg.deep_verify && ctx.t.mode == Mode::SevenZip {
        scan::file_hash(&dest_path, Some(ctx.cancel))?
    } else {
        String::new()
    };
    generations::prune(&dest_path, ctx.t)?;
    cache.put(
        key,
        cache::Entry {
            target_name: ctx.t.name.clone(),
            sub_folder: ctx.sub.to_string(),
            mode: ctx.t.mode.as_str().to_string(),
            source_dir: ctx.src.display().to_string(),
            destination_dir: ctx.dst.display().to_string(),
            source_hash: source_hash_for_cache.clone(),
            source_content_hash: source_content_hash.unwrap_or_default(),
            dest_fingerprint: fp,
            destination_content_hash,
            dest_path: dest_path.display().to_string(),
            file_count: scan.file_count(),
            total_bytes: scan.total_bytes,
            last_success_utc: now_rfc3339(),
            config_fingerprint,
        },
    );

    Ok(Outcome::Done(tag, detail))
}

fn target_config_fingerprint(t: &Target, cfg: &Config) -> String {
    let excludes = t.exclude.join("\u{1f}");
    let previous = scan::hash_hex(&[
        t.mode.as_str(),
        &t.compression_level.to_string(),
        &excludes,
        &t.delete_extraneous.to_string(),
        &t.password_env,
        &t.include_root_files.to_string(),
        &cfg.verify_archive.to_string(),
        &cfg.deep_verify.to_string(),
    ]);
    if t.git_units {
        scan::hash_hex(&[
            &previous,
            "git_units=true",
            &cfg.exclude_codex_sandbox_offline.to_string(),
        ])
    } else if cfg.exclude_codex_sandbox_offline {
        scan::hash_hex(&[&previous, "exclude_codex_sandbox_offline=true"])
    } else {
        previous
    }
}

fn copy_destination_matches(
    source: &Path,
    destination: &Path,
    scan: &DirScan,
    cancel: Option<&AtomicBool>,
) -> Result<bool, String> {
    if !destination.is_dir() {
        return Ok(false);
    }
    for dir in &scan.dirs {
        if !destination.join(dir).is_dir() {
            return Ok(false);
        }
    }
    for entry in &scan.entries {
        if !destination.join(&entry.rel).is_file() {
            return Ok(false);
        }
        if !copymode::files_equal(
            &source.join(&entry.rel),
            &destination.join(&entry.rel),
            cancel,
        )? {
            return Ok(false);
        }
    }
    Ok(true)
}

fn no_extra_files(destination: &Path, scan: &DirScan) -> Result<bool, String> {
    let Some(dest) = scan::scan_dir_optional(destination, &Patterns::default())? else {
        return Ok(false);
    };
    let expected: std::collections::HashSet<&str> = scan
        .entries
        .iter()
        .map(|entry| entry.rel.as_str())
        .collect();
    Ok(dest
        .entries
        .iter()
        .filter(|e| !e.rel.ends_with(winfs::TEMP_SUFFIX))
        .all(|e| expected.contains(e.rel.as_str())))
}

/// 作業領域でアーカイブを作り、検証してから宛先へ原子的に配置する（FR-50〜54）。
fn make_archive(
    ctx: &SubContext,
    scan: &DirScan,
    dest_path: &Path,
    log: &Logger,
    preserved: &Cell<bool>,
) -> Result<u64, String> {
    let seven = ctx
        .seven
        .ok_or_else(|| "7z.exe が解決されていません。".to_string())?;

    let workspace = ArchiveWorkspace::new(ctx.staging)?;
    let staging_file = workspace.0.join("archive.7z");

    // 直下ファイルは staging 内の仮想ディレクトリへ複製し、既存の 7z API で
    // `__root_files__` をトップレベルにしたアーカイブとして扱う。
    let (archive_source, archive_sub) = if ctx.t.include_root_files && ctx.sub == "__root_files__" {
        let virtual_root = workspace.0.join("source");
        let files = virtual_root.join("__root_files__");
        std::fs::create_dir_all(&files)
            .map_err(|e| format!("{} を作成できません: {e}", files.display()))?;
        for e in &scan.entries {
            if ctx.cancel.load(Ordering::Relaxed) {
                return Err("圧縮を中断しました。".to_string());
            }
            let source = ctx.src.join(&e.rel);
            let destination = files.join(&e.rel);
            let times =
                FileTimes::from_metadata(&std::fs::metadata(&source).map_err(|e| e.to_string())?);
            copymode::copy_file_chunked(
                &source,
                &destination,
                Some(ctx.cancel),
                Some(&|message| log.info(message)),
            )?;
            winfs::set_times(&destination, &times).map_err(|e| e.to_string())?;
        }
        (virtual_root, "__root_files__")
    } else if ctx.t.git_units {
        let virtual_root = workspace.0.join("source");
        copymode::copy_tree_observed(
            &ctx.src.join(ctx.sub),
            &virtual_root.join("unit"),
            scan,
            false,
            false,
            Some(ctx.cancel),
            Some(&|message| log.info(message)),
        )?;
        (virtual_root, "unit")
    } else if ctx.cfg.exclude_codex_sandbox_offline
        || scan
            .excluded_paths
            .iter()
            .any(|(_, reason)| reason == scan::LINK_REASON)
    {
        let virtual_root = workspace.0.join("source");
        copymode::copy_tree_observed(
            &ctx.src.join(ctx.sub),
            &virtual_root.join(ctx.sub),
            scan,
            false,
            false,
            Some(ctx.cancel),
            Some(&|message| log.info(message)),
        )?;
        (virtual_root, ctx.sub)
    } else {
        (ctx.src.to_path_buf(), ctx.sub)
    };
    sevenzip::create_archive_observed(
        seven,
        &archive_source,
        archive_sub,
        &staging_file,
        ctx.t.compression_level,
        ctx.password,
        if ctx.cfg.exclude_codex_sandbox_offline || ctx.t.git_units {
            &[]
        } else {
            &ctx.t.exclude
        },
        ctx.cancel,
        Some(&|percent| log.info(format!("[PROGRESS] {percent}%"))),
    )?;

    if ctx.cfg.verify_archive || ctx.cfg.deep_verify {
        log.info(format!("{} / {}: アーカイブ検証中", ctx.t.name, ctx.sub));
        sevenzip::test_archive_cancellable(seven, &staging_file, ctx.password, ctx.cancel)?;
    }

    // アーカイブ自身のタイムスタンプを「配下の最新ファイル」に合わせる（FR-25）。
    let ts = winfs::secs_to_systemtime(scan.newest_mtime);
    let times = FileTimes {
        created: Some(ts),
        accessed: Some(ts),
        modified: Some(ts),
    };
    winfs::set_times(&staging_file, &times).map_err(|e| {
        format!(
            "{} のタイムスタンプを設定できません: {e}",
            staging_file.display()
        )
    })?;

    // 宛先ディレクトリ内で一時名 → リネーム。最終名が不完全な状態で存在しない。
    let tmp_final = copymode::temp_path(dest_path);
    if tmp_final.exists() {
        let _ = winfs::remove_file_force(&tmp_final);
    }
    copymode::copy_file_chunked(
        &staging_file,
        &tmp_final,
        Some(ctx.cancel),
        Some(&|message| log.info(message)),
    )?;
    winfs::set_times(&tmp_final, &times).map_err(|e| {
        format!(
            "{} のタイムスタンプを設定できません: {e}",
            tmp_final.display()
        )
    })?;
    // 最終名を置換する直前にだけ旧成果物を保存する。
    preserve_once(dest_path, ctx.t, preserved)?;
    winfs::replace_atomically(&tmp_final, dest_path)
        .map_err(|e| format!("{} を配置できません: {e}", dest_path.display()))?;

    let size = std::fs::metadata(dest_path).map(|m| m.len()).unwrap_or(0);
    let _ = winfs::remove_file_force(&staging_file);
    Ok(size)
}

fn preserve_once(path: &Path, target: &Target, preserved: &Cell<bool>) -> Result<(), String> {
    if !preserved.replace(true) {
        generations::preserve(path, target)?;
    }
    Ok(())
}

struct ArchiveWorkspace(std::path::PathBuf);
impl ArchiveWorkspace {
    fn new(root: &Path) -> Result<Self, String> {
        let stamp = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_nanos();
        let dir = root.join(format!("run-{}-{stamp}", std::process::id()));
        std::fs::create_dir(&dir).map_err(|e| format!("専用一時領域を作成できません: {e}"))?;
        Ok(Self(dir))
    }
}
impl Drop for ArchiveWorkspace {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn destination_path(mode: Mode, dst: &Path, sub: &str) -> PathBuf {
    match mode {
        Mode::Copy => dst.join(sub),
        Mode::SevenZip => dst.join(format!("{sub}.7z")),
    }
}

/// バックアップ先の状態を表す値を実測して求める。存在しなければ空文字列。
fn dest_fingerprint(mode: Mode, dest: &Path, pats: &Patterns) -> Result<String, String> {
    match mode {
        Mode::SevenZip => match std::fs::metadata(dest) {
            Err(_) => Ok(String::new()),
            Ok(md) => {
                let mtime = md.modified().map(winfs::systemtime_to_secs).unwrap_or(0);
                Ok(scan::hash_hex(&[
                    "7z",
                    &md.len().to_string(),
                    &mtime.to_string(),
                ]))
            }
        },
        Mode::Copy => Ok(scan::scan_dir_optional(dest, pats)?
            .map(|s| s.hash)
            .unwrap_or_default()),
    }
}

fn list_subfolders(src: &Path, pats: &Patterns) -> Result<Vec<String>, String> {
    let mut v = Vec::new();
    let rd =
        std::fs::read_dir(src).map_err(|e| format!("{} を読み取れません: {e}", src.display()))?;
    for entry in rd {
        let entry = entry.map_err(|e| format!("{} を読み取れません: {e}", src.display()))?;
        let ft = entry
            .file_type()
            .map_err(|e| format!("{} の種別を取得できません: {e}", entry.path().display()))?;
        // シンボリックリンク／ジャンクションは追跡しない（FR-33）
        if !ft.is_dir() || ft.is_symlink() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().to_string();
        if name == ".autobackup-history" {
            continue;
        }
        if pats.matches(&name, &name) {
            continue;
        }
        v.push(name);
    }
    v.sort();
    Ok(v)
}

/// バックアップ元から消えたサブフォルダに対応する成果物を報告する。削除はしない（FR-72）。
///
/// 見つけた件数を返し、一覧表示用に記録へも積む。
fn report_orphans(
    t: &Target,
    dst: &Path,
    subs: &[String],
    log: &Logger,
    folders: &mut Vec<FolderRecord>,
) -> u64 {
    let mut found = 0u64;
    let known: Vec<String> = subs.iter().map(|s| s.to_lowercase()).collect();
    let Ok(rd) = std::fs::read_dir(dst) else {
        return found;
    };
    for entry in rd.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if name == ".autobackup-history" {
            continue;
        }
        let Ok(ft) = entry.file_type() else { continue };
        let orphan_name = match t.mode {
            Mode::Copy if ft.is_dir() => Some(name.clone()),
            Mode::SevenZip if ft.is_file() && name.to_lowercase().ends_with(".7z") => {
                Some(name[..name.len() - 3].to_string())
            }
            _ => None,
        };
        if let Some(stem) = orphan_name {
            if !known.contains(&stem.to_lowercase()) {
                let detail = "バックアップ元に対応するフォルダがありません（削除はしません）";
                log.result("ORPHAN", &t.name, &name, detail);
                found += 1;
                folders.push(FolderRecord {
                    target: t.name.clone(),
                    sub_folder: name.clone(),
                    started_utc: now_rfc3339(),
                    outcome: "ORPHAN".to_string(),
                    detail: detail.to_string(),
                    dest_bytes: entry.metadata().map(|m| m.len()).unwrap_or(0),
                    ..Default::default()
                });
            }
        }
    }
    found
}

/// 中断で残ったバックアップ先直下の一時ファイルを片付ける（FR-56）。
fn cleanup_dest_temp(dst: &Path, log: &Logger) {
    let Ok(rd) = std::fs::read_dir(dst) else {
        return;
    };
    let mut n = 0;
    for entry in rd.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        if name.ends_with(winfs::TEMP_SUFFIX)
            && entry.file_type().map(|f| f.is_file()).unwrap_or(false)
            && winfs::remove_file_force(&entry.path()).is_ok()
        {
            n += 1;
        }
    }
    if n > 0 {
        log.info(format!(
            "バックアップ先の残留一時ファイルを {n} 件削除しました。"
        ));
    }
}

fn cleanup_staging(staging: &Path, log: &Logger) {
    use std::os::windows::fs::MetadataExt;
    use std::path::{Component, Prefix};

    const REPARSE_POINT: u32 = 0x400;
    // PID はこのPCのものなので、共有ドライブでは自動削除しない。
    let local = staging.canonicalize().is_ok_and(|path| {
        matches!(path.components().next(), Some(Component::Prefix(p))
            if matches!(p.kind(), Prefix::Disk(_) | Prefix::VerbatimDisk(_)))
    });
    let plain_root = std::fs::symlink_metadata(staging)
        .is_ok_and(|md| md.is_dir() && md.file_attributes() & REPARSE_POINT == 0);
    if !local || !plain_root {
        log.warn("作業領域がローカルの通常フォルダと確認できないため、残留項目を保持します。");
        return;
    }
    if let Err(e) = prune_staging(staging, log) {
        log.warn(format!(
            "残留作業領域を確認できません（{}）: {e}",
            staging.display()
        ));
    }
}

fn workspace_pid(name: &str) -> Option<u32> {
    let (pid, stamp) = name.strip_prefix("run-")?.split_once('-')?;
    let id: u32 = pid.parse().ok()?;
    let time: u128 = stamp.parse().ok()?;
    (id != 0 && time != 0 && id.to_string() == pid && time.to_string() == stamp).then_some(id)
}

fn prune_staging(staging: &Path, log: &Logger) -> Result<(), String> {
    use std::os::windows::fs::MetadataExt;
    const REPARSE_POINT: u32 = 0x400;

    let mut candidates = Vec::new();
    for entry in std::fs::read_dir(staging).map_err(|e| e.to_string())? {
        let entry = entry.map_err(|e| e.to_string())?;
        let Some(pid) = entry.file_name().to_str().and_then(workspace_pid) else {
            continue;
        };
        let md = std::fs::symlink_metadata(entry.path()).map_err(|e| e.to_string())?;
        if md.is_dir()
            && md.file_attributes() & REPARSE_POINT == 0
            && crate::monitor::process_has_ended(pid)
        {
            candidates.push((entry.path(), pid));
        }
    }
    if candidates.is_empty() {
        return Ok(());
    }
    // 親の終了を確認した後で子を照会する。先に照会すると、直後に起動した子を見逃す。
    let parents = crate::monitor::live_parent_ids()?;
    for (path, pid) in candidates {
        if parents.contains(&pid) {
            continue;
        }
        let entries = std::fs::read_dir(&path).map_err(|e| e.to_string())?;
        let mut known = true;
        for entry in entries {
            let entry = entry.map_err(|e| e.to_string())?;
            let md = std::fs::symlink_metadata(entry.path()).map_err(|e| e.to_string())?;
            known &= md.file_attributes() & REPARSE_POINT == 0
                && match entry.file_name().to_str() {
                    Some("archive.7z") => md.is_file(),
                    Some("source") => md.is_dir(),
                    _ => false,
                };
        }
        if !known {
            log.warn(format!(
                "形式が不明な作業領域を保持します: {}",
                path.display()
            ));
            continue;
        }
        // Windowsのremove_dir_allは配下のシンボリックリンクやジャンクションを追跡しない。
        match std::fs::remove_dir_all(&path) {
            Ok(()) => log.info(format!("残留作業領域を削除しました: {}", path.display())),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => (),
            Err(e) => log.warn(format!(
                "残留作業領域を削除できません（{}）: {e}",
                path.display()
            )),
        };
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::config::Target;

    #[test]
    fn staging_cleanup_preserves_live_unknown_and_dry_run_entries() {
        let base = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("dev/temp")
            .join(format!(
                "staging-cleanup-{}-{}",
                std::process::id(),
                std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .unwrap()
                    .as_nanos()
            ));
        let cfg = Config {
            staging_dir: base.join("staging").display().to_string(),
            targets: vec![Target {
                name: "test".into(),
                source_dir: base.join("input").display().to_string(),
                destination_dir: base.join("output").display().to_string(),
                mode: Mode::Copy,
                ..Default::default()
            }],
            ..Default::default()
        };
        std::fs::create_dir_all(base.join("input/project")).unwrap();
        std::fs::write(base.join("input/project/keep.txt"), b"backup data").unwrap();
        let staging = cfg.staging_path(&base);
        // WindowsのPIDはこの値を使用しない。
        let stale = staging.join("run-4294967295-1");
        let live = staging.join(format!("run-{}-1", std::process::id()));
        let unknown = staging.join("run-4294967295-2");
        let junction = staging.join("run-4294967295-3");
        let outside = base.join("outside");
        for path in [&stale, &live, &unknown, &outside] {
            std::fs::create_dir_all(path).unwrap();
            std::fs::write(path.join("archive.7z"), b"test").unwrap();
        }
        std::fs::write(unknown.join("unrelated.txt"), b"keep").unwrap();
        let result = std::process::Command::new("pwsh")
            .args(["-NoProfile", "-Command", "$ErrorActionPreference='Stop'; New-Item -ItemType Junction -Path $env:AB_TEST_LINK -Target $env:AB_TEST_TARGET | Out-Null"])
            .env("AB_TEST_LINK", &junction)
            .env("AB_TEST_TARGET", &outside)
            .output().unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
        let log = Logger::stdout_only();
        let cancel = AtomicBool::new(false);
        run(
            &cfg,
            &base,
            &RunOptions {
                dry_run: true,
                ..Default::default()
            },
            &log,
            &cancel,
        );
        assert!(stale.exists());
        run(&cfg, &base, &RunOptions::default(), &log, &cancel);
        assert!(!stale.exists());
        assert!(base.join("output/project/keep.txt").is_file());
        assert!(live.join("archive.7z").is_file());
        assert!(unknown.join("unrelated.txt").is_file());
        assert!(junction.exists());
        assert!(outside.join("archive.7z").is_file());
        std::fs::remove_dir_all(base).unwrap();
    }

    #[test]
    fn run_refuses_when_destinations_collide() {
        let base =
            std::env::temp_dir().join(format!("autobackup_collide_guard_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        std::fs::create_dir_all(&base).unwrap();

        let mut cfg = Config::default();
        cfg.targets.push(Target {
            name: "A".into(),
            enabled: true,
            source_dir: r"C:\dataA".into(),
            destination_dir: r"C:\shared".into(),
            ..Default::default()
        });
        cfg.targets.push(Target {
            name: "B".into(),
            enabled: true,
            source_dir: r"C:\dataB".into(),
            destination_dir: r"C:\shared".into(),
            ..Default::default()
        });

        let log = Logger::stdout_only();
        let cancel = AtomicBool::new(false);
        let summary = run(&cfg, &base, &RunOptions::default(), &log, &cancel);

        // 実際には両ターゲットとも元フォルダすら存在しないが、衝突ガードは
        // フォルダ走査より前に働くので、そこまで到達せず fatal で止まる。
        assert!(summary.fatal);
        assert_eq!(summary.total, 0);

        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn destination_paths_by_mode() {
        let dst = Path::new(r"C:\backup");
        assert_eq!(
            destination_path(Mode::Copy, dst, "ProjectA"),
            PathBuf::from(r"C:\backup\ProjectA")
        );
        assert_eq!(
            destination_path(Mode::SevenZip, dst, "ProjectA"),
            PathBuf::from(r"C:\backup\ProjectA.7z")
        );
    }

    #[test]
    fn fingerprint_is_empty_when_destination_missing() {
        let p = Path::new(r"C:\definitely\not\here\x.7z");
        assert_eq!(
            dest_fingerprint(Mode::SevenZip, p, &Patterns::default()).unwrap(),
            ""
        );
        assert_eq!(
            dest_fingerprint(Mode::Copy, p, &Patterns::default()).unwrap(),
            ""
        );
    }

    #[test]
    fn exit_codes() {
        let mut s = RunSummary::default();
        assert_eq!(s.exit_code(), 5);
        s.total = 1;
        assert_eq!(s.exit_code(), 0);
        s.failed = 1;
        assert_eq!(s.exit_code(), 1);
        s.fatal = true;
        assert_eq!(s.exit_code(), 2);
        s.cancelled = true;
        assert_eq!(s.exit_code(), 4);
    }

    #[test]
    fn subfolders_respect_exclusions() {
        let d = std::env::temp_dir().join(format!("autobackup_subs_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(d.join("keep")).unwrap();
        std::fs::create_dir_all(d.join("node_modules")).unwrap();
        std::fs::write(d.join("file.txt"), b"x").unwrap();

        let pats = Patterns::new(&["node_modules".to_string()]);
        let subs = list_subfolders(&d, &pats).unwrap();
        assert_eq!(subs, vec!["keep".to_string()]);
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn target_defaults_are_sane() {
        let t = Target::default();
        assert!(t.enabled);
        assert_eq!(t.compression_level, 5);
        assert!(!t.delete_extraneous);
    }

    #[test]
    fn updated_copy_preserves_one_generation_and_skip_does_not_add_one() {
        let base =
            std::env::temp_dir().join(format!("autobackup_history_run_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let src = base.join("source");
        let dst = base.join("destination");
        std::fs::create_dir_all(src.join("project")).unwrap();
        std::fs::write(src.join("project/a.txt"), b"old").unwrap();
        let mut cfg = Config::default();
        cfg.cache_file = base.join("cache.json").display().to_string();
        cfg.staging_dir = base.join("staging").display().to_string();
        cfg.targets.push(Target {
            name: "history".into(),
            source_dir: src.display().to_string(),
            destination_dir: dst.display().to_string(),
            mode: Mode::Copy,
            history_count: 2,
            ..Default::default()
        });
        let log = Logger::stdout_only();
        let cancel = AtomicBool::new(false);
        assert_eq!(
            run(&cfg, &base, &RunOptions::default(), &log, &cancel).failed,
            0
        );
        std::fs::write(src.join("project/a.txt"), b"new-content").unwrap();
        assert_eq!(
            run(&cfg, &base, &RunOptions::default(), &log, &cancel).failed,
            0
        );
        let history = dst.join(".autobackup-history");
        let before = std::fs::read_dir(&history).unwrap().count();
        assert_eq!(
            run(&cfg, &base, &RunOptions::default(), &log, &cancel).skipped,
            1
        );
        assert_eq!(std::fs::read_dir(&history).unwrap().count(), before);
        let _ = std::fs::remove_dir_all(&base);
    }

    #[test]
    fn deep_copy_check_allows_extra_destination_files_but_detects_same_metadata_damage() {
        let base =
            std::env::temp_dir().join(format!("autobackup_deep_copy_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let src = base.join("src");
        let dst = base.join("dst");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::create_dir_all(&dst).unwrap();
        std::fs::write(src.join("a.txt"), b"same").unwrap();
        let p = Patterns::default();
        let cancel = AtomicBool::new(false);
        let scan = scan::scan_dir(&src, &p, scan::ScanOptions::default()).unwrap();
        copymode::copy_tree_observed(&src, &dst, &scan, false, true, Some(&cancel), None).unwrap();
        std::fs::write(dst.join("extra.txt"), b"keep").unwrap();
        assert!(copy_destination_matches(&src, &dst, &scan, Some(&cancel)).unwrap());
        std::fs::write(dst.join("a.txt"), b"DIFF").unwrap();
        assert!(!copy_destination_matches(&src, &dst, &scan, Some(&cancel)).unwrap());
        copymode::copy_tree_observed(&src, &dst, &scan, false, true, Some(&cancel), None).unwrap();
        assert_eq!(std::fs::read(dst.join("a.txt")).unwrap(), b"same");
        assert!(dst.join("extra.txt").exists());
        let _ = std::fs::remove_dir_all(&base);
    }
}
