//! 要求 R01〜R04/R11 の実行経路を通す回帰試験。

use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{SystemTime, UNIX_EPOCH};

use crate::backup::{self, RunOptions};
use crate::config::{Config, Mode, Target};
use crate::logging::Logger;

fn root(tag: &str) -> PathBuf {
    let value = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap()
        .as_nanos();
    let path = std::env::temp_dir().join(format!("autobackup_feature_{tag}_{value}"));
    std::fs::create_dir_all(&path).unwrap();
    path
}

fn config(root: &Path, source: &Path, destination: &Path) -> Config {
    let mut cfg = Config::default();
    cfg.staging_dir = root.join("stage").display().to_string();
    cfg.cache_file = root.join("cache.json").display().to_string();
    cfg.status_file = root.join("status.json").display().to_string();
    cfg.targets.push(Target {
        name: "test".into(),
        source_dir: source.display().to_string(),
        destination_dir: destination.display().to_string(),
        mode: Mode::Copy,
        exclude: vec!["*.tmp".into()],
        ..Default::default()
    });
    cfg
}

fn run(cfg: &Config, root: &Path, options: RunOptions) -> backup::RunSummary {
    backup::run(
        cfg,
        root,
        &options,
        &Logger::stdout_only(),
        &AtomicBool::new(false),
    )
}

fn git_unit_fixture(mode: Mode) {
    let base = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("dev/temp/git-units")
        .join(format!(
            "{:?}-{}",
            mode,
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
    let src = base.join("src");
    let dst = base.join("dst");
    for dir in [
        "test/parent/.git",
        "test/parent/child",
        "test/other/.git",
        "test/parent/assets/child",
    ] {
        std::fs::create_dir_all(src.join(dir)).unwrap();
    }
    for (path, content) in [
        ("test/loose.txt", "loose"),
        ("test/parent/own.txt", "own"),
        ("test/parent/child/.git", "gitdir: ../../.git/modules/child"),
        ("test/parent/child/file.txt", "child"),
        ("test/other/file.txt", "other"),
        ("test/parent/assets/child/keep.txt", "keep"),
        ("test/parent/child/hidden.tmp", "exclude"),
    ] {
        std::fs::write(src.join(path), content).unwrap();
    }
    let mut cfg = config(&base, &src, &dst);
    cfg.targets[0].git_units = true;
    cfg.targets[0].mode = mode;
    // パス形式の除外は、分割前のtest起点のまま適用する。
    cfg.targets[0].exclude = vec!["parent/child/hidden.tmp".into()];
    let first = run(&cfg, &base, RunOptions::default());
    assert_eq!(first.failed, 0, "{:?}", first.failures);
    assert_eq!(first.succeeded, 4);
    assert_eq!(
        first
            .record
            .folders
            .iter()
            .map(|r| r.files_included)
            .sum::<u64>(),
        5
    );
    let child_name = crate::gitunits::name("test/parent/child");
    let parent_name = crate::gitunits::name("test/parent");
    if mode == Mode::Copy {
        assert!(dst
            .join("_git_units")
            .join(&parent_name)
            .join("assets/child/keep.txt")
            .exists());
        assert!(!dst
            .join("_git_units")
            .join(&parent_name)
            .join("child")
            .exists());
        assert!(!dst
            .join("_git_units")
            .join(&child_name)
            .join(".git")
            .exists());
    } else {
        let seven = crate::sevenzip::find("", &base).unwrap_or_else(|e| panic!("{}", e.message()));
        let restored = base.join("restore");
        std::fs::create_dir_all(&restored).unwrap();
        crate::restore::restore(
            &dst.join("_git_units").join(format!("{parent_name}.7z")),
            &restored,
            Some(&seven),
            None,
            &AtomicBool::new(false),
        )
        .unwrap();
        assert!(restored.join("unit/assets/child/keep.txt").exists());
        assert!(!restored.join("unit/child").exists());
        assert!(!restored.join("unit/.git").exists());
    }
    assert_eq!(run(&cfg, &base, RunOptions::default()).skipped, 4);
    std::fs::write(
        src.join("test/parent/child/file.txt"),
        b"changed child contents",
    )
    .unwrap();
    let changed = run(&cfg, &base, RunOptions::default());
    assert_eq!(changed.failed, 0, "{:?}", changed.failures);
    assert_eq!(changed.skipped, 3);
    assert_eq!(changed.succeeded, 1);
    assert!(changed
        .record
        .folders
        .iter()
        .any(|r| r.sub_folder == "test/parent/child" && r.outcome != "SKIP"));
    let before = std::fs::read(cfg.cache_path(&base)).unwrap();
    let dry = run(
        &cfg,
        &base,
        RunOptions {
            dry_run: true,
            ..Default::default()
        },
    );
    assert_eq!(dry.skipped, 4);
    assert_eq!(before, std::fs::read(cfg.cache_path(&base)).unwrap());
}

#[test]
fn git_units_copy_isolates_nested_and_uncommitted_changes() {
    git_unit_fixture(Mode::Copy);
}

fn junction_backup_fixture(mode: Mode, git_units: bool) {
    let base = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("dev/temp/junction-backup")
        .join(format!(
            "{:?}-{}",
            mode,
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
    let src = base.join("src");
    let dst = base.join("dst");
    let real = src.join("project/real");
    std::fs::create_dir_all(&real).unwrap();
    std::fs::create_dir_all(src.join("project/.git")).unwrap();
    std::fs::write(real.join("keep.txt"), b"real content").unwrap();
    let outside = base.join("outside");
    std::fs::create_dir_all(&outside).unwrap();
    std::fs::write(outside.join("never.txt"), b"outside source").unwrap();
    for (name, target) in [
        ("alias", real.clone()),
        ("loop", src.join("project")),
        ("external", outside),
    ] {
        let result = std::process::Command::new("pwsh")
            .args(["-NoProfile", "-Command", "$ErrorActionPreference='Stop'; New-Item -ItemType Junction -Path $env:AB_TEST_LINK -Target $env:AB_TEST_TARGET | Out-Null"])
            .env("AB_TEST_LINK", src.join("project").join(name))
            .env("AB_TEST_TARGET", target)
            .output().unwrap();
        assert!(
            result.status.success(),
            "{}",
            String::from_utf8_lossy(&result.stderr)
        );
    }
    let scan = crate::scan::scan_dir(
        &src.join("project"),
        &crate::globmatch::Patterns::new(&[".git".into()]),
        Default::default(),
    )
    .unwrap();
    assert_eq!(scan.file_count(), 1);
    assert_eq!(
        scan.excluded_paths
            .iter()
            .filter(|(_, reason)| reason == crate::scan::LINK_REASON)
            .count(),
        3
    );
    let mut cfg = config(&base, &src, &dst);
    cfg.targets[0].git_units = git_units;
    cfg.targets[0].exclude = vec![".git".into()];
    cfg.targets[0].mode = mode;
    let result = run(&cfg, &base, RunOptions::default());
    assert_eq!(result.failed, 0, "{:?}", result.failures);
    assert_eq!(result.succeeded, 1);
    let name = if git_units {
        crate::gitunits::name("project")
    } else {
        "project".into()
    };
    let destination = if git_units {
        dst.join("_git_units")
    } else {
        dst.clone()
    };
    let saved = if mode == Mode::Copy {
        destination.join(name)
    } else {
        let seven = crate::sevenzip::find("", &base).unwrap_or_else(|e| panic!("{}", e.message()));
        let restored = base.join("restore");
        std::fs::create_dir_all(&restored).unwrap();
        crate::restore::restore(
            &destination.join(format!("{name}.7z")),
            &restored,
            Some(&seven),
            None,
            &AtomicBool::new(false),
        )
        .unwrap();
        restored.join(if git_units { "unit" } else { "project" })
    };
    assert_eq!(
        std::fs::read(saved.join("real/keep.txt")).unwrap(),
        b"real content"
    );
    for name in ["alias", "loop", "external"] {
        assert!(!saved.join(name).exists());
    }
    assert_eq!(run(&cfg, &base, RunOptions::default()).skipped, 1);
}

#[test]
fn junction_copy_preserves_real_content_without_following_links() {
    junction_backup_fixture(Mode::Copy, true);
}

#[test]
#[ignore = "実機の7zを使用"]
fn junction_sevenzip_preserves_real_content_without_following_links() {
    junction_backup_fixture(Mode::SevenZip, true);
}

#[test]
#[ignore = "実機の7zを使用"]
fn junction_normal_sevenzip_preserves_real_content_without_following_links() {
    junction_backup_fixture(Mode::SevenZip, false);
}

#[test]
fn locked_comfyui_file_exclusion_keeps_database() {
    use std::os::windows::fs::OpenOptionsExt;
    let base = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("dev/temp/locked-comfyui")
        .join(
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
                .to_string(),
        );
    let src = base.join("src");
    let user = src.join("ImageGenerate/output/qwen-image-2.1/ComfyUI/user");
    std::fs::create_dir_all(&user).unwrap();
    std::fs::write(user.join("comfyui.db"), b"database content").unwrap();
    let locked = std::fs::OpenOptions::new()
        .write(true)
        .create(true)
        .truncate(true)
        .share_mode(0)
        .open(user.join("comfyui.db.lock"))
        .unwrap();
    let dst = base.join("dst");
    let mut cfg = config(&base, &src, &dst);
    cfg.targets[0].git_units = true;
    cfg.targets[0].exclude = vec!["output/qwen-image-2.1/ComfyUI/user/comfyui.db.lock".into()];
    let result = run(&cfg, &base, RunOptions::default());
    assert_eq!(result.failed, 0, "{:?}", result.failures);
    let saved = dst
        .join("_git_units")
        .join(crate::gitunits::name("ImageGenerate"))
        .join("output/qwen-image-2.1/ComfyUI/user");
    assert_eq!(
        std::fs::read(saved.join("comfyui.db")).unwrap(),
        b"database content"
    );
    assert!(!saved.join("comfyui.db.lock").exists());
    drop(locked);
}

#[test]
fn git_units_root_repository_and_duplicate_names_are_safe() {
    let base = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("dev/temp/git-root")
        .join(
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
                .to_string(),
        );
    let src = base.join("src");
    let dst = base.join("dst");
    for dir in [".git", "a/repo/.git", "b/repo/.git"] {
        std::fs::create_dir_all(src.join(dir)).unwrap();
    }
    for file in ["loose.txt", "a/repo/file.txt", "b/repo/file.txt"] {
        std::fs::write(src.join(file), b"contents").unwrap();
    }
    let mut cfg = config(&base, &src, &dst);
    cfg.targets[0].git_units = true;
    cfg.targets[0].include_root_files = true;
    let result = run(&cfg, &base, RunOptions::default());
    assert_eq!(result.failed, 0, "{:?}", result.failures);
    assert_eq!(result.succeeded, 3);
    assert_eq!(
        result
            .record
            .folders
            .iter()
            .map(|r| r.files_included)
            .sum::<u64>(),
        3
    );
    assert_ne!(
        crate::gitunits::name("a/repo"),
        crate::gitunits::name("b/repo")
    );
    assert!(dst
        .join("_git_units")
        .join(crate::gitunits::name("."))
        .join("loose.txt")
        .exists());
    assert_eq!(run(&cfg, &base, RunOptions::default()).skipped, 3);
}

#[test]
#[ignore = "実機7zの結合試験。別途明示実行する"]
fn git_units_sevenzip_isolates_nested_and_uncommitted_changes() {
    git_unit_fixture(Mode::SevenZip);
}

#[test]
fn onedrive_failure_retries_cached_artifact_and_dry_run_never_uploads() {
    let base = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .join("dev/temp/onedrive-integration")
        .join(format!(
            "{}",
            SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
    let src = base.join("src");
    let dst = base.join("dst");
    std::fs::create_dir_all(src.join("project")).unwrap();
    std::fs::write(src.join("project/file.txt"), b"backup").unwrap();
    let mut cfg = config(&base, &src, &dst);
    assert_eq!(run(&cfg, &base, RunOptions::default()).exit_code(), 0);
    cfg.targets[0].onedrive.enabled = true;
    cfg.targets[0].onedrive.client_id = "00000000-0000-0000-0000-000000000001".into();
    let calls = crate::onedrive::with_test_upload(Err("送信試験エラー".into()), || {
        for _ in 0..2 {
            let result = run(&cfg, &base, RunOptions::default());
            assert_eq!(result.exit_code(), 1);
            assert_eq!(result.failed, 1);
            assert_eq!(result.succeeded, 0);
            assert!(result.record.folders[0].detail.contains("送信試験エラー"));
            assert_eq!(
                std::fs::read(dst.join("project/file.txt")).unwrap(),
                b"backup"
            );
        }
    });
    assert_eq!(calls, 2);
    assert_eq!(
        crate::onedrive::with_test_upload(Ok(()), || {
            let result = run(&cfg, &base, RunOptions::default());
            assert_eq!(result.exit_code(), 0);
            assert_eq!(result.succeeded, 1);
            assert_eq!(result.record.folders[0].outcome, "UPLOAD");
        }),
        1
    );
    let cache_before = std::fs::read(cfg.cache_path(&base)).unwrap();
    assert_eq!(
        crate::onedrive::with_test_upload(Err("呼ばれてはいけない".into()), || {
            assert_eq!(
                run(
                    &cfg,
                    &base,
                    RunOptions {
                        dry_run: true,
                        ..Default::default()
                    }
                )
                .exit_code(),
                0
            );
        }),
        0
    );
    assert_eq!(std::fs::read(cfg.cache_path(&base)).unwrap(), cache_before);
}

fn owner_fixture(mode: Mode) {
    let root = root("owner_exclusion");
    let src = root.join("src");
    let dst = root.join("dst");
    for dir in [
        "project/excluded-dir",
        "project/keep-dir",
        "excluded-project",
    ] {
        std::fs::create_dir_all(src.join(dir)).unwrap();
    }
    for file in [
        "project/keep.txt",
        "project/excluded.txt",
        "project/excluded-dir/child.txt",
        "project/keep-dir/keep.txt",
        "excluded-project/child.txt",
        "loose.txt",
        "excluded-root.txt",
    ] {
        std::fs::write(src.join(file), b"test contents").unwrap();
    }
    let _owners = crate::owner::test_owners(vec![
        src.join("project/excluded.txt"),
        src.join("project/excluded-dir"),
        src.join("excluded-project"),
        src.join("excluded-root.txt"),
    ]);
    let mut cfg = config(&root, &src, &dst);
    cfg.exclude_codex_sandbox_offline = true;
    cfg.targets[0].mode = mode;
    cfg.targets[0].include_root_files = true;
    let result = run(&cfg, &root, RunOptions::default());
    assert_eq!(result.failed, 0, "{:?}", result.failures);
    assert_eq!(result.succeeded, 2);
    let checked = if mode == Mode::Copy {
        dst.clone()
    } else {
        let seven = crate::sevenzip::find("", &root).unwrap_or_else(|e| panic!("{}", e.message()));
        let restored = root.join("restored");
        std::fs::create_dir_all(&restored).unwrap();
        crate::restore::restore(
            &dst.join("project.7z"),
            &restored,
            Some(&seven),
            None,
            &AtomicBool::new(false),
        )
        .unwrap();
        assert!(!dst.join("excluded-project.7z").exists());
        let restored_root = root.join("restored-root");
        std::fs::create_dir_all(&restored_root).unwrap();
        crate::restore::restore(
            &dst.join("__root_files__.7z"),
            &restored_root,
            Some(&seven),
            None,
            &AtomicBool::new(false),
        )
        .unwrap();
        assert!(restored_root.join("__root_files__/loose.txt").exists());
        assert!(!restored_root
            .join("__root_files__/excluded-root.txt")
            .exists());
        restored
    };
    assert!(checked.join("project/keep.txt").exists());
    assert!(checked.join("project/keep-dir/keep.txt").exists());
    assert!(!checked.join("project/excluded.txt").exists());
    assert!(!checked.join("project/excluded-dir").exists());
    assert!(!checked.join("excluded-project").exists());
    if mode == Mode::Copy {
        assert!(checked.join("__root_files__/loose.txt").exists());
        assert!(!checked.join("__root_files__/excluded-root.txt").exists());
    }
    let second = run(&cfg, &root, RunOptions::default());
    assert_eq!(second.skipped, 2);
    cfg.exclude_codex_sandbox_offline = false;
    let third = run(&cfg, &root, RunOptions::default());
    assert_eq!(third.succeeded, 3);
    assert_eq!(third.skipped, 0);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn owner_exclusions_copy_and_option_changes() {
    owner_fixture(Mode::Copy);
}

#[test]
#[ignore = "実機の 7z.exe を使う結合試験。別途明示実行する"]
fn owner_exclusions_sevenzip_and_restore() {
    owner_fixture(Mode::SevenZip);
}

#[test]
fn owner_exclusions_dry_run_reports_and_keeps_existing_data() {
    let root = root("owner_dry");
    let src = root.join("src");
    let dst = root.join("dst");
    std::fs::create_dir_all(src.join("project/owned-dir")).unwrap();
    std::fs::write(src.join("project/owned-dir/child"), b"data").unwrap();
    std::fs::write(src.join("project/keep"), b"keep").unwrap();
    let _owners = crate::owner::test_owners(vec![src.join("project/owned-dir")]);
    let mut cfg = config(&root, &src, &dst);
    assert_eq!(run(&cfg, &root, RunOptions::default()).succeeded, 1);
    cfg.exclude_codex_sandbox_offline = true;
    cfg.targets[0].delete_extraneous = true;
    let lines = Arc::new(std::sync::Mutex::new(Vec::new()));
    let sink = lines.clone();
    let logger = Logger::new_at(
        &root.join("dry.log"),
        false,
        Some(Box::new(move |line| sink.lock().unwrap().push(line))),
    );
    let result = backup::run(
        &cfg,
        &root,
        &RunOptions {
            dry_run: true,
            ..Default::default()
        },
        &logger,
        &AtomicBool::new(false),
    );
    assert_eq!(result.failed, 0);
    assert!(dst.join("project/owned-dir/child").exists());
    assert!(lines
        .lock()
        .unwrap()
        .iter()
        .any(|s| s.contains("OWNER EXCLUDE") && s.contains("owned-dir")));
    assert!(lines
        .lock()
        .unwrap()
        .iter()
        .any(|s| s.contains("DRYRUN DELETE") && s.contains("child")));
    cfg.targets[0].delete_extraneous = false;
    assert_eq!(run(&cfg, &root, RunOptions::default()).failed, 0);
    assert!(dst.join("project/owned-dir/child").exists());
    cfg.targets[0].delete_extraneous = true;
    assert_eq!(run(&cfg, &root, RunOptions::default()).failed, 0);
    assert!(!dst.join("project/owned-dir/child").exists());
    drop(logger);
    std::fs::remove_dir_all(root).unwrap();
}

#[test]
fn staging_normal_file_is_never_cleaned() {
    let root = root("staging");
    let src = root.join("src");
    let dst = root.join("dst");
    std::fs::create_dir_all(src.join("project")).unwrap();
    std::fs::write(src.join("project/a"), b"a").unwrap();
    let cfg = config(&root, &src, &dst);
    let stage = cfg.staging_path(&root);
    std::fs::create_dir_all(&stage).unwrap();
    std::fs::write(stage.join("ordinary.txt"), b"keep").unwrap();
    assert_eq!(run(&cfg, &root, RunOptions::default()).failed, 0);
    assert_eq!(std::fs::read(stage.join("ordinary.txt")).unwrap(), b"keep");
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn dry_run_reports_new_excluded_extraneous_file_even_with_cached_source() {
    let root = root("cached_deletion");
    let src = root.join("src");
    let dst = root.join("dst");
    std::fs::create_dir_all(src.join("project")).unwrap();
    std::fs::write(src.join("project/a"), b"a").unwrap();
    let mut cfg = config(&root, &src, &dst);
    cfg.targets[0].delete_extraneous = true;
    assert_eq!(run(&cfg, &root, RunOptions::default()).exit_code(), 0);
    std::fs::write(dst.join("project/extra.tmp"), b"old").unwrap();
    let messages = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let sink = messages.clone();
    let logger = Logger::new_at(
        &root.join("test.log"),
        false,
        Some(Box::new(move |line| sink.lock().unwrap().push(line))),
    );
    let summary = backup::run(
        &cfg,
        &root,
        &RunOptions {
            dry_run: true,
            ..Default::default()
        },
        &logger,
        &AtomicBool::new(false),
    );
    assert_eq!(summary.skipped, 0);
    assert!(messages
        .lock()
        .unwrap()
        .iter()
        .any(|line| line.contains("DRYRUN DELETE") && line.contains("extra.tmp")));
    assert!(dst.join("project/extra.tmp").exists());
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn deep_verification_recreates_missing_destination_file() {
    let root = root("deep_missing");
    let src = root.join("src");
    let dst = root.join("dst");
    std::fs::create_dir_all(src.join("project")).unwrap();
    std::fs::write(src.join("project/a"), b"original").unwrap();
    let mut cfg = config(&root, &src, &dst);
    cfg.deep_verify = true;
    assert_eq!(run(&cfg, &root, RunOptions::default()).exit_code(), 0);
    std::fs::remove_file(dst.join("project/a")).unwrap();
    assert_eq!(run(&cfg, &root, RunOptions::default()).exit_code(), 0);
    assert_eq!(std::fs::read(dst.join("project/a")).unwrap(), b"original");
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn dry_run_keeps_data_state_and_reports_delete_and_exclusion() {
    let root = root("dryrun");
    let src = root.join("src");
    let dst = root.join("dst");
    std::fs::create_dir_all(src.join("project")).unwrap();
    std::fs::create_dir_all(dst.join("project")).unwrap();
    std::fs::write(src.join("project/keep.txt"), b"new").unwrap();
    std::fs::write(src.join("project/hidden.tmp"), b"x").unwrap();
    std::fs::write(dst.join("project/delete.txt"), b"old").unwrap();
    let mut cfg = config(&root, &src, &dst);
    cfg.targets[0].delete_extraneous = true;
    let stage = cfg.staging_path(&root);
    std::fs::create_dir_all(&stage).unwrap();
    std::fs::write(stage.join("ordinary.txt"), b"keep").unwrap();
    std::fs::write(cfg.cache_path(&root), b"cache-before").unwrap();
    std::fs::write(cfg.status_path(&root), b"status-before").unwrap();
    let source_before = std::fs::read(src.join("project/keep.txt")).unwrap();
    let dest_before = std::fs::read(dst.join("project/delete.txt")).unwrap();
    let log_path = root.join("dryrun.log");
    let log = Logger::new_at(&log_path, false, None);
    let summary = backup::run(
        &cfg,
        &root,
        &RunOptions {
            dry_run: true,
            ..Default::default()
        },
        &log,
        &AtomicBool::new(false),
    );
    assert_eq!(summary.failed, 0);
    assert_eq!(
        std::fs::read(src.join("project/keep.txt")).unwrap(),
        source_before
    );
    assert_eq!(
        std::fs::read(dst.join("project/delete.txt")).unwrap(),
        dest_before
    );
    assert_eq!(std::fs::read(stage.join("ordinary.txt")).unwrap(), b"keep");
    assert_eq!(
        std::fs::read(cfg.cache_path(&root)).unwrap(),
        b"cache-before"
    );
    assert_eq!(
        std::fs::read(cfg.status_path(&root)).unwrap(),
        b"status-before"
    );
    let log_text = std::fs::read_to_string(log_path).unwrap();
    assert!(log_text.contains("[DRYRUN DELETE]"));
    assert!(log_text.contains("[DRYRUN EXCLUDE] project / hidden.tmp"));
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn config_fingerprint_change_prevents_skip() {
    let root = root("fingerprint");
    let src = root.join("src");
    let dst = root.join("dst");
    std::fs::create_dir_all(src.join("project")).unwrap();
    std::fs::write(src.join("project/a"), b"a").unwrap();
    let mut cfg = config(&root, &src, &dst);
    assert_eq!(run(&cfg, &root, RunOptions::default()).succeeded, 1);
    cfg.targets[0].compression_level = 8;
    let second = run(&cfg, &root, RunOptions::default());
    assert_eq!(second.skipped, 0);
    assert_eq!(second.succeeded, 1);
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn root_files_virtual_and_real_folder_are_distinct() {
    let root = root("rootfiles");
    let src = root.join("src");
    let dst = root.join("dst");
    std::fs::create_dir_all(src.join("__root_files__")).unwrap();
    std::fs::write(src.join("__root_files__/inside"), b"dir").unwrap();
    std::fs::write(src.join("loose.txt"), b"root").unwrap();
    let mut cfg = config(&root, &src, &dst);
    assert_eq!(run(&cfg, &root, RunOptions::default()).succeeded, 1);
    assert!(dst.join("__root_files__/inside").exists());
    assert!(!dst.join("__root_files__/loose.txt").exists());
    cfg.targets[0].include_root_files = true;
    // 予約名との衝突は安全のため設定エラーとなる。
    assert!(run(&cfg, &root, RunOptions::default()).fatal);
    let src2 = root.join("src-virtual");
    let dst2 = root.join("dst-virtual");
    std::fs::create_dir_all(&src2).unwrap();
    std::fs::write(src2.join("loose.txt"), b"root").unwrap();
    let mut virtual_cfg = config(&root, &src2, &dst2);
    virtual_cfg.targets[0].include_root_files = true;
    assert_eq!(run(&virtual_cfg, &root, RunOptions::default()).succeeded, 1);
    assert_eq!(
        std::fs::read(dst2.join("__root_files__/loose.txt")).unwrap(),
        b"root"
    );
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn cancel_and_empty_target_have_distinct_exit_codes() {
    let root = root("cancel");
    let src = root.join("src");
    let dst = root.join("dst");
    std::fs::create_dir_all(src.join("project")).unwrap();
    let cfg = config(&root, &src, &dst);
    let cancel = AtomicBool::new(true);
    let cancelled = backup::run(
        &cfg,
        &root,
        &RunOptions::default(),
        &Logger::stdout_only(),
        &cancel,
    );
    assert!(cancelled.cancelled);
    assert_eq!(cancelled.exit_code(), 4);
    let mut none = config(&root, &src, &dst);
    none.targets[0].enabled = false;
    let empty = backup::run(
        &none,
        &root,
        &RunOptions::default(),
        &Logger::stdout_only(),
        &AtomicBool::new(false),
    );
    assert_eq!(empty.exit_code(), 5);
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn source_change_during_copy_retries_once_and_preserves_only_baseline() {
    let root = root("retry");
    let src = root.join("src");
    let dst = root.join("dst");
    std::fs::create_dir_all(src.join("project")).unwrap();
    std::fs::write(src.join("project/a.txt"), b"baseline").unwrap();
    let mut cfg = config(&root, &src, &dst);
    cfg.targets[0].history_count = 3;
    assert_eq!(run(&cfg, &root, RunOptions::default()).succeeded, 1);
    std::fs::write(src.join("project/a.txt"), b"second-version").unwrap();
    let changed = Arc::new(AtomicBool::new(false));
    let source_file = src.join("project/a.txt");
    let changed_in_sink = changed.clone();
    let log_path = root.join("retry.log");
    let log = Logger::new_at(
        &log_path,
        false,
        Some(Box::new(move |line| {
            if line.contains("コピー 1/") && !changed_in_sink.swap(true, Ordering::SeqCst) {
                std::fs::write(&source_file, b"third-version-with-different-length").unwrap();
            }
        })),
    );
    let summary = backup::run(
        &cfg,
        &root,
        &RunOptions::default(),
        &log,
        &AtomicBool::new(false),
    );
    assert_eq!(summary.succeeded, 1);
    assert_eq!(
        std::fs::read(dst.join("project/a.txt")).unwrap(),
        b"third-version-with-different-length"
    );
    assert!(std::fs::read_to_string(log_path)
        .unwrap()
        .contains("1 回だけ再試行"));
    let manifests = walkdir::WalkDir::new(dst.join(".autobackup-history"))
        .into_iter()
        .filter_map(Result::ok)
        .filter(|e| e.file_name() == "manifest.json")
        .count();
    assert_eq!(manifests, 1);
    let _ = std::fs::remove_dir_all(root);
}

#[test]
fn cancellation_from_copy_progress_keeps_previous_destination() {
    let root = root("copycancel");
    let src = root.join("src");
    let dst = root.join("dst");
    std::fs::create_dir_all(src.join("project")).unwrap();
    std::fs::write(src.join("project/a.bin"), b"old").unwrap();
    let cfg = config(&root, &src, &dst);
    assert_eq!(run(&cfg, &root, RunOptions::default()).succeeded, 1);
    std::fs::write(src.join("project/a.bin"), vec![7u8; 2 * 1024 * 1024]).unwrap();
    let cancel = Arc::new(AtomicBool::new(false));
    let trigger = cancel.clone();
    let log = Logger::new_at(
        &root.join("cancel.log"),
        false,
        Some(Box::new(move |line| {
            if line.contains("コピー 1/") {
                trigger.store(true, Ordering::SeqCst);
            }
        })),
    );
    let summary = backup::run(&cfg, &root, &RunOptions::default(), &log, cancel.as_ref());
    assert!(summary.cancelled);
    assert_eq!(summary.exit_code(), 4);
    assert_eq!(std::fs::read(dst.join("project/a.bin")).unwrap(), b"old");
    let _ = std::fs::remove_dir_all(root);
}
