//! Copy モードのツリーコピー（FR-21, FR-23, FR-55, FR-71）。
//!
//! 各ファイルは一時名で書いてからリネームするため、最終ファイル名が
//! 不完全な内容で存在する瞬間が無い。クラウド同期先を宛先にするうえで重要。

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};

use walkdir::WalkDir;

use crate::scan::DirScan;
use crate::winfs::{self, FileTimes, TEMP_SUFFIX};

#[derive(Default, Debug, Clone, Copy)]
pub struct CopyStats {
    pub copied: u64,
    pub reused: u64,
    pub deleted: u64,
    pub bytes: u64,
    pub temp_cleaned: u64,
}

impl CopyStats {
    pub fn summary(&self) -> String {
        let mut s = format!(
            "{} ファイルコピー / {} ファイル据置 / {} バイト",
            self.copied, self.reused, self.bytes
        );
        if self.deleted > 0 {
            s.push_str(&format!(" / {} ファイル削除", self.deleted));
        }
        if self.temp_cleaned > 0 {
            s.push_str(&format!(" / 残留一時ファイル {} 件削除", self.temp_cleaned));
        }
        s
    }
}

struct DestFile {
    size: u64,
    mtime: i64,
}

/// 宛先側の既存ファイルを列挙し、残留一時ファイルは削除する（FR-56）。
fn survey_destination(dst: &Path) -> Result<(HashMap<String, DestFile>, u64), String> {
    let mut map = HashMap::new();
    let mut cleaned = 0u64;
    if !dst.is_dir() {
        return Ok((map, cleaned));
    }
    for entry in WalkDir::new(dst).follow_links(false) {
        let entry = entry.map_err(|e| format!("{} を走査できません: {e}", dst.display()))?;
        if entry.depth() == 0 || entry.file_type().is_dir() {
            continue;
        }
        let name = entry.file_name().to_string_lossy().to_string();
        if name.ends_with(TEMP_SUFFIX) {
            if winfs::remove_file_force(entry.path()).is_ok() {
                cleaned += 1;
            }
            continue;
        }
        let Ok(rel) = entry.path().strip_prefix(dst) else {
            continue;
        };
        let md = entry
            .metadata()
            .map_err(|e| format!("{} の情報を取得できません: {e}", entry.path().display()))?;
        let mtime = md
            .modified()
            .map(winfs::systemtime_to_secs)
            .unwrap_or(i64::MIN);
        map.insert(
            rel.to_string_lossy().replace('\\', "/"),
            DestFile {
                size: md.len(),
                mtime,
            },
        );
    }
    Ok((map, cleaned))
}

#[cfg(test)]
pub fn copy_tree(
    src: &Path,
    dst: &Path,
    scan: &DirScan,
    delete_extraneous: bool,
) -> Result<CopyStats, String> {
    copy_tree_cancellable(src, dst, scan, delete_extraneous, None)
}

/// 中断要求を確認しながらコピーする版。大きなツリーでもファイル単位で応答する。
#[cfg(test)]
pub fn copy_tree_cancellable(
    src: &Path,
    dst: &Path,
    scan: &DirScan,
    delete_extraneous: bool,
    cancel: Option<&AtomicBool>,
) -> Result<CopyStats, String> {
    copy_tree_verified(src, dst, scan, delete_extraneous, false, cancel)
}

/// deep_verify 時はサイズ・時刻が同一でも内容を比較して破損を修復する。
#[cfg(test)]
pub fn copy_tree_verified(
    src: &Path,
    dst: &Path,
    scan: &DirScan,
    delete_extraneous: bool,
    deep_verify: bool,
    cancel: Option<&AtomicBool>,
) -> Result<CopyStats, String> {
    copy_tree_observed(src, dst, scan, delete_extraneous, deep_verify, cancel, None)
}

pub fn copy_tree_observed(
    src: &Path,
    dst: &Path,
    scan: &DirScan,
    delete_extraneous: bool,
    deep_verify: bool,
    cancel: Option<&AtomicBool>,
    progress: Option<&dyn Fn(&str)>,
) -> Result<CopyStats, String> {
    let mut stats = CopyStats::default();

    std::fs::create_dir_all(dst).map_err(|e| format!("{} を作成できません: {e}", dst.display()))?;

    let (existing, cleaned) = survey_destination(dst)?;
    stats.temp_cleaned = cleaned;

    // 親が先に来るよう昇順（scan.dirs はソート済み）
    for d in &scan.dirs {
        if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            return Err("コピーを中断しました。".to_string());
        }
        let p = dst.join(d);
        std::fs::create_dir_all(&p)
            .map_err(|e| format!("{} を作成できません: {e}", p.display()))?;
    }

    let mut last_progress = std::time::Instant::now();
    for (index, e) in scan.entries.iter().enumerate() {
        if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            return Err("コピーを中断しました。".to_string());
        }
        let s = src.join(&e.rel);
        let d = dst.join(&e.rel);
        if index == 0
            || index + 1 == scan.entries.len()
            || last_progress.elapsed().as_millis() >= 500
        {
            if let Some(notify) = progress {
                notify(&format!(
                    "コピー {}/{}: {}",
                    index + 1,
                    scan.entries.len(),
                    e.rel
                ));
            }
            last_progress = std::time::Instant::now();
        }

        // 既に同一（サイズ・更新日時）なら書き込まない。
        // 無駄な書き込みはクラウドの再アップロードを誘発するため避ける。
        if let Some(cur) = existing.get(&e.rel) {
            if cur.size == e.size
                && cur.mtime == e.mtime
                && (!deep_verify || files_equal(&s, &d, cancel)?)
            {
                stats.reused += 1;
                continue;
            }
        }

        let md = std::fs::metadata(&s)
            .map_err(|err| format!("{} の情報を取得できません: {err}", s.display()))?;
        let times = FileTimes::from_metadata(&md);

        let tmp = temp_path(&d);
        if tmp.exists() {
            let _ = winfs::remove_file_force(&tmp);
        }
        if let Err(e) = copy_file_chunked(&s, &tmp, cancel, progress) {
            let _ = winfs::remove_file_force(&tmp);
            return Err(e);
        }
        winfs::set_times(&tmp, &times)
            .map_err(|err| format!("{} のタイムスタンプを設定できません: {err}", tmp.display()))?;
        winfs::replace_atomically(&tmp, &d)
            .map_err(|err| format!("{} を配置できません: {err}", d.display()))?;

        stats.copied += 1;
        stats.bytes += e.size;
    }

    if delete_extraneous {
        let expected: std::collections::HashSet<&str> =
            scan.entries.iter().map(|e| e.rel.as_str()).collect();
        for rel in existing.keys() {
            if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                return Err("コピーを中断しました。".to_string());
            }
            if expected.contains(rel.as_str()) {
                continue;
            }
            let p = dst.join(rel);
            match winfs::remove_file_force(&p) {
                Ok(()) => stats.deleted += 1,
                Err(e) => return Err(format!("{} を削除できません: {e}", p.display())),
            }
        }
    }

    // ディレクトリのタイムスタンプは配下の書き込みで変わってしまうので、
    // 全ファイルを処理し終えてから深い順に設定する（FR-23）。
    for d in scan.dirs.iter().rev() {
        let sp = src.join(d);
        let dp = dst.join(d);
        if let Ok(md) = std::fs::metadata(&sp) {
            let _ = winfs::set_times(&dp, &FileTimes::from_metadata(&md));
        }
    }
    if let Ok(md) = std::fs::metadata(src) {
        let _ = winfs::set_times(dst, &FileTimes::from_metadata(&md));
    }

    Ok(stats)
}

pub fn files_equal(left: &Path, right: &Path, cancel: Option<&AtomicBool>) -> Result<bool, String> {
    use std::io::Read;
    let mut a =
        std::fs::File::open(left).map_err(|e| format!("{} を読めません: {e}", left.display()))?;
    let mut b =
        std::fs::File::open(right).map_err(|e| format!("{} を読めません: {e}", right.display()))?;
    let mut ab = [0u8; 64 * 1024];
    let mut bb = [0u8; 64 * 1024];
    loop {
        if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            return Err("コピーを中断しました。".to_string());
        }
        let an = a.read(&mut ab).map_err(|e| e.to_string())?;
        let bn = b.read(&mut bb).map_err(|e| e.to_string())?;
        if an != bn || ab[..an] != bb[..bn] {
            return Ok(false);
        }
        if an == 0 {
            return Ok(true);
        }
    }
}

pub fn copy_file_chunked(
    source: &Path,
    destination: &Path,
    cancel: Option<&AtomicBool>,
    progress: Option<&dyn Fn(&str)>,
) -> Result<(), String> {
    use std::io::{Read, Write};
    let mut input = std::fs::File::open(source)
        .map_err(|e| format!("{} を読めません: {e}", source.display()))?;
    let mut output = std::fs::File::create(destination)
        .map_err(|e| format!("{} を書けません: {e}", destination.display()))?;
    let mut buf = vec![0u8; 1024 * 1024];
    let mut bytes = 0u64;
    let mut last = std::time::Instant::now();
    loop {
        if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            return Err("コピーを中断しました。".into());
        }
        let n = input
            .read(&mut buf)
            .map_err(|e| format!("{} を読めません: {e}", source.display()))?;
        if n == 0 {
            break;
        }
        output
            .write_all(&buf[..n])
            .map_err(|e| format!("{} を書けません: {e}", destination.display()))?;
        bytes += n as u64;
        if last.elapsed().as_millis() >= 500 {
            if let Some(notify) = progress {
                notify(&format!(
                    "コピー中: {} / {} バイト",
                    source.display(),
                    bytes
                ));
            }
            last = std::time::Instant::now();
        }
    }
    output
        .flush()
        .map_err(|e| format!("{} の書込みを完了できません: {e}", destination.display()))
}

pub fn temp_path(final_path: &Path) -> PathBuf {
    let name = final_path
        .file_name()
        .map(|s| s.to_string_lossy().to_string())
        .unwrap_or_else(|| "tmp".to_string());
    final_path.with_file_name(format!("{name}{TEMP_SUFFIX}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::globmatch::Patterns;
    use crate::scan::{scan_dir, ScanOptions};
    use std::fs;

    #[test]
    fn cancelled_copy_keeps_previous_file() {
        let root = tmpdir("cancelled");
        let src = root.join("src");
        let dst = root.join("dst");
        fs::create_dir_all(&src).unwrap();
        fs::create_dir_all(&dst).unwrap();
        fs::write(src.join("x"), b"new-data").unwrap();
        fs::write(dst.join("x"), b"old").unwrap();
        let scan = scan_dir(&src, &Patterns::default(), ScanOptions::default()).unwrap();
        assert!(copy_tree_observed(
            &src,
            &dst,
            &scan,
            false,
            true,
            Some(&AtomicBool::new(true)),
            None
        )
        .is_err());
        assert_eq!(fs::read(dst.join("x")).unwrap(), b"old");
        fs::remove_dir_all(root).unwrap();
    }

    fn tmpdir(tag: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!(
            "autobackup_copy_{}_{}_{tag}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn copies_tree_and_preserves_timestamps() {
        let root = tmpdir("basic");
        let src = root.join("src");
        let dst = root.join("dst");
        fs::create_dir_all(src.join("inner")).unwrap();
        fs::write(src.join("a.txt"), b"hello").unwrap();
        fs::write(src.join("inner/b.txt"), b"world").unwrap();

        let want = winfs::secs_to_systemtime(1_500_000_000);
        for p in [src.join("a.txt"), src.join("inner/b.txt")] {
            winfs::set_times(
                &p,
                &FileTimes {
                    created: Some(want),
                    accessed: Some(want),
                    modified: Some(want),
                },
            )
            .unwrap();
        }

        let scan = scan_dir(&src, &Patterns::default(), ScanOptions::default()).unwrap();
        let stats = copy_tree(&src, &dst, &scan, false).unwrap();
        assert_eq!(stats.copied, 2);

        let md = fs::metadata(dst.join("a.txt")).unwrap();
        assert_eq!(
            winfs::systemtime_to_secs(md.modified().unwrap()),
            1_500_000_000
        );
        assert_eq!(
            winfs::systemtime_to_secs(md.created().unwrap()),
            1_500_000_000
        );
        assert_eq!(fs::read(dst.join("inner/b.txt")).unwrap(), b"world");

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn second_run_reuses_identical_files() {
        let root = tmpdir("reuse");
        let src = root.join("src");
        let dst = root.join("dst");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("a.txt"), b"hello").unwrap();

        let scan = scan_dir(&src, &Patterns::default(), ScanOptions::default()).unwrap();
        copy_tree(&src, &dst, &scan, false).unwrap();
        let second = copy_tree(&src, &dst, &scan, false).unwrap();
        assert_eq!(second.copied, 0);
        assert_eq!(second.reused, 1);

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn extraneous_removed_only_when_enabled() {
        let root = tmpdir("extra");
        let src = root.join("src");
        let dst = root.join("dst");
        fs::create_dir_all(&src).unwrap();
        fs::write(src.join("a.txt"), b"a").unwrap();

        let scan = scan_dir(&src, &Patterns::default(), ScanOptions::default()).unwrap();
        copy_tree(&src, &dst, &scan, false).unwrap();
        fs::write(dst.join("orphan.txt"), b"x").unwrap();

        let keep = copy_tree(&src, &dst, &scan, false).unwrap();
        assert_eq!(keep.deleted, 0);
        assert!(dst.join("orphan.txt").exists());

        let purge = copy_tree(&src, &dst, &scan, true).unwrap();
        assert_eq!(purge.deleted, 1);
        assert!(!dst.join("orphan.txt").exists());

        let _ = fs::remove_dir_all(&root);
    }

    #[test]
    fn leftover_temp_files_are_cleaned() {
        let root = tmpdir("leftover");
        let src = root.join("src");
        let dst = root.join("dst");
        fs::create_dir_all(&src).unwrap();
        fs::create_dir_all(&dst).unwrap();
        fs::write(src.join("a.txt"), b"a").unwrap();
        fs::write(dst.join(format!("stale.bin{TEMP_SUFFIX}")), b"garbage").unwrap();

        let scan = scan_dir(&src, &Patterns::default(), ScanOptions::default()).unwrap();
        let stats = copy_tree(&src, &dst, &scan, false).unwrap();
        assert_eq!(stats.temp_cleaned, 1);
        assert!(!dst.join(format!("stale.bin{TEMP_SUFFIX}")).exists());

        let _ = fs::remove_dir_all(&root);
    }
}
