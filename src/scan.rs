//! ディレクトリのメタデータ走査とハッシュ算出（FR-30〜34）。
//!
//! ファイルの中身は一切読まない。相対パス・サイズ・最終更新日時（秒精度）だけから
//! SHA-256 を作ることで、大きなフォルダでも走査コストを抑える。

use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

use sha2::{Digest, Sha256};
use walkdir::WalkDir;

use crate::globmatch::Patterns;
use crate::winfs;

pub const LINK_REASON: &str = "ジャンクション・シンボリックリンクは追跡しません";

#[derive(Clone, Debug)]
pub struct FileEntry {
    /// サブフォルダからの相対パス（`/` 区切り）
    pub rel: String,
    pub size: u64,
    /// UNIX 秒（切り捨て）
    pub mtime: i64,
}

#[derive(Clone, Debug)]
pub struct DirScan {
    pub entries: Vec<FileEntry>,
    /// 相対パス（`/` 区切り）。昇順ソート済みなので、逆順に辿れば深い方から処理できる。
    pub dirs: Vec<String>,
    pub total_bytes: u64,
    /// 配下の最新ファイルの更新日時。ファイルが無い場合はディレクトリ自身の更新日時。
    pub newest_mtime: i64,
    pub hash: String,
    /// 除外パターンで除かれたファイル数（`count_excluded` が false のときは
    /// 除外ディレクトリの中身を数えないため、その分は含まれない）。
    pub excluded_files: u64,
    /// 除外パターンで丸ごと除かれたディレクトリ数。
    pub excluded_dirs: u64,
    pub excluded_paths: Vec<(String, String)>,
}

impl DirScan {
    pub fn file_count(&self) -> u64 {
        self.entries.len() as u64
    }

    /// 除外を適用する前のファイル数。
    pub fn total_files_before_exclude(&self) -> u64 {
        self.file_count() + self.excluded_files
    }
}

/// 走査の挙動。
#[derive(Clone, Copy, Debug, Default)]
pub struct ScanOptions {
    /// 除外ディレクトリの中に入ってファイル数だけ数えるか。
    ///
    /// 数えるとレポートの「除外前の総ファイル数」が正確になるが、`node_modules` の
    /// ような巨大なディレクトリを列挙するコストが毎回かかる。既定は数えない。
    /// なお中身のメタデータ（サイズ等）は取得しないので、コストは列挙のみ。
    pub count_excluded: bool,
    pub exclude_codex_sandbox_offline: bool,
}

/// `root` 配下を走査する。1 件でも読めないエントリがあればエラーを返す（FR-60）。
pub fn scan_dir(root: &Path, pats: &Patterns, opts: ScanOptions) -> Result<DirScan, String> {
    scan_dir_cancellable(root, pats, opts, None)
}

/// 中断要求を確認しながら走査する版。中断した走査結果を成功判定に使わない。
pub fn scan_dir_cancellable(
    root: &Path,
    pats: &Patterns,
    opts: ScanOptions,
    cancel: Option<&AtomicBool>,
) -> Result<DirScan, String> {
    scan_dir_observed(root, pats, opts, cancel, None)
}

pub fn scan_dir_observed(
    root: &Path,
    pats: &Patterns,
    opts: ScanOptions,
    cancel: Option<&AtomicBool>,
    progress: Option<&dyn Fn(&str)>,
) -> Result<DirScan, String> {
    if crate::owner::excluded(root, opts.exclude_codex_sandbox_offline)? {
        return Err(format!(
            "{} は所有者による除外対象に変わりました。次回実行で対象一覧を更新してください。",
            root.display()
        ));
    }
    let root_md =
        std::fs::metadata(root).map_err(|e| format!("{} を参照できません: {e}", root.display()))?;
    // ファイルが 1 つも無いときのフォールバック。
    let root_mtime = root_md
        .modified()
        .map(winfs::systemtime_to_secs)
        .unwrap_or(0);
    let mut newest: Option<i64> = None;

    let mut entries: Vec<FileEntry> = Vec::new();
    let mut dirs: Vec<String> = Vec::new();
    let mut total_bytes: u64 = 0;
    let mut excluded_files: u64 = 0;
    let mut excluded_dirs: u64 = 0;
    let mut excluded_paths = Vec::new();
    let mut last_progress = std::time::Instant::now();

    let mut it = WalkDir::new(root)
        .follow_links(false)
        .sort_by_file_name()
        .into_iter();

    loop {
        if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            return Err("走査を中断しました。".to_string());
        }
        let next = match it.next() {
            None => break,
            Some(r) => r,
        };
        let entry = next.map_err(|e| {
            let p = e
                .path()
                .map(|p| p.display().to_string())
                .unwrap_or_else(|| root.display().to_string());
            format!("{p} を走査できません: {e}")
        })?;
        if last_progress.elapsed().as_millis() >= 500 {
            if let Some(notify) = progress {
                notify(&format!(
                    "走査中: {} ファイル / {} バイト",
                    entries.len(),
                    total_bytes
                ));
            }
            last_progress = std::time::Instant::now();
        }

        if entry.depth() == 0 {
            continue;
        }

        let rel = match entry.path().strip_prefix(root) {
            Ok(r) => r.to_string_lossy().replace('\\', "/"),
            Err(_) => continue,
        };
        let name = entry.file_name().to_string_lossy().to_string();
        let is_dir = entry.file_type().is_dir();

        // WalkDirはリンクを追跡しないが、リンク自身は列挙する。
        // ファイル一覧に登録すると後段でディレクトリリンクをFile::openしてしまう。
        if entry.file_type().is_symlink() {
            excluded_paths.push((rel, LINK_REASON.to_string()));
            use std::os::windows::fs::MetadataExt;
            if entry
                .metadata()
                .map_err(|e| e.to_string())?
                .file_attributes()
                & 0x10
                != 0
            {
                excluded_dirs += 1;
            } else {
                excluded_files += 1;
            }
            // follow_links(false)のリンクは元から降下しない。
            // skip_current_dirを呼ぶと親の残りの実ファイルまで省略してしまう。
            continue;
        }

        let reason = match pats.reason(&rel, &name) {
            Some(reason) => Some(reason),
            None if crate::owner::excluded(entry.path(), opts.exclude_codex_sandbox_offline)? => {
                Some(crate::owner::REASON.to_string())
            }
            None => None,
        };
        if let Some(reason) = reason {
            let owner_excluded = reason == crate::owner::REASON;
            excluded_paths.push((rel, reason));
            if is_dir {
                excluded_dirs += 1;
                if opts.count_excluded && !owner_excluded {
                    excluded_files += count_files_shallowly(entry.path());
                }
                it.skip_current_dir();
            } else {
                excluded_files += 1;
            }
            continue;
        }

        if is_dir {
            dirs.push(rel);
            continue;
        }

        // シンボリックリンク／ジャンクションは追跡せず、リンク自身のメタデータを使う。
        let md = entry
            .metadata()
            .map_err(|e| format!("{} の情報を取得できません: {e}", entry.path().display()))?;
        let mtime = md
            .modified()
            .map(winfs::systemtime_to_secs)
            .map_err(|e| format!("{} の更新日時を取得できません: {e}", entry.path().display()))?;
        total_bytes += md.len();
        newest = Some(newest.map_or(mtime, |n: i64| n.max(mtime)));
        entries.push(FileEntry {
            rel,
            size: md.len(),
            mtime,
        });
    }

    // OS の列挙順に依存しないよう、明示的にソートしてからハッシュ化する（FR-31）。
    entries.sort_by(|a, b| a.rel.cmp(&b.rel));
    dirs.sort();

    let mut h = Sha256::new();
    for d in &dirs {
        h.update(b"D\n");
        h.update(d.as_bytes());
        h.update(b"\n");
    }
    for e in &entries {
        h.update(b"F\n");
        h.update(e.rel.as_bytes());
        h.update(b"\n");
        h.update(e.size.to_string().as_bytes());
        h.update(b"\n");
        h.update(e.mtime.to_string().as_bytes());
        h.update(b"\n");
    }

    Ok(DirScan {
        entries,
        dirs,
        total_bytes,
        newest_mtime: newest.unwrap_or(root_mtime),
        hash: format!("{:x}", h.finalize()),
        excluded_files,
        excluded_dirs,
        excluded_paths,
    })
}

/// 内容も含めた SHA-256。`DirScan::hash` のメタデータ判定とは別に、検証時だけ使う。
pub fn content_hash(
    root: &Path,
    scan: &DirScan,
    cancel: Option<&AtomicBool>,
) -> Result<String, String> {
    use std::io::Read;
    let mut h = Sha256::new();
    for d in &scan.dirs {
        h.update(b"D");
        h.update((d.len() as u64).to_le_bytes());
        h.update(d.as_bytes());
    }
    for e in &scan.entries {
        if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            return Err("内容検証を中断しました。".to_string());
        }
        h.update(b"F");
        h.update((e.rel.len() as u64).to_le_bytes());
        h.update(e.rel.as_bytes());
        h.update(e.size.to_le_bytes());
        let mut f = std::fs::File::open(root.join(&e.rel))
            .map_err(|x| format!("{} を読めません: {x}", root.join(&e.rel).display()))?;
        let mut buf = [0u8; 64 * 1024];
        loop {
            if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
                return Err("内容検証を中断しました。".to_string());
            }
            let n = f
                .read(&mut buf)
                .map_err(|x| format!("{} を読めません: {x}", root.join(&e.rel).display()))?;
            if n == 0 {
                break;
            }
            h.update(&buf[..n]);
        }
    }
    Ok(format!("{:x}", h.finalize()))
}

pub fn file_hash(path: &Path, cancel: Option<&AtomicBool>) -> Result<String, String> {
    use std::io::Read;
    let mut file =
        std::fs::File::open(path).map_err(|e| format!("{} を読めません: {e}", path.display()))?;
    let mut hasher = Sha256::new();
    let mut buffer = [0u8; 64 * 1024];
    loop {
        if cancel.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
            return Err("内容検証を中断しました。".into());
        }
        let n = file
            .read(&mut buffer)
            .map_err(|e| format!("{} を読めません: {e}", path.display()))?;
        if n == 0 {
            break;
        }
        hasher.update(&buffer[..n]);
    }
    Ok(format!("{:x}", hasher.finalize()))
}

/// 除外ディレクトリ配下のファイル数だけを数える。
///
/// メタデータは取得せず、列挙で得られる種別だけを見る。読めない場所は黙って諦める
/// （ここでの失敗は統計が不正確になるだけで、バックアップの成否とは無関係のため）。
fn count_files_shallowly(root: &Path) -> u64 {
    WalkDir::new(root)
        .follow_links(false)
        .into_iter()
        .filter_map(|e| e.ok())
        .filter(|e| e.file_type().is_file())
        .count() as u64
}

/// 存在しなければ `None` を返す版。バックアップ先の検証に使う。
///
/// 宛先の統計は表示しないので、除外ディレクトリの計数は常に行わない。
pub fn scan_dir_optional(root: &Path, pats: &Patterns) -> Result<Option<DirScan>, String> {
    if !root.is_dir() {
        return Ok(None);
    }
    scan_dir(root, pats, ScanOptions::default()).map(Some)
}

/// ディレクトリ直下の通常ファイルだけを仮想単位として走査する。
pub fn scan_root_files_with_owner(
    root: &Path,
    pats: &Patterns,
    cancel: Option<&AtomicBool>,
    exclude_owner: bool,
) -> Result<DirScan, String> {
    if crate::owner::excluded(root, exclude_owner)? {
        return Err(format!(
            "{} は所有者による除外対象に変わりました。次回実行で対象一覧を更新してください。",
            root.display()
        ));
    }
    let mut entries = Vec::new();
    let mut total_bytes = 0;
    let mut newest = 0;
    let mut excluded_files = 0;
    let mut excluded_paths = Vec::new();
    for item in
        std::fs::read_dir(root).map_err(|e| format!("{} を読み取れません: {e}", root.display()))?
    {
        if cancel.is_some_and(|c| c.load(Ordering::Relaxed)) {
            return Err("走査を中断しました。".to_string());
        }
        let item = item.map_err(|e| format!("{} を読み取れません: {e}", root.display()))?;
        let ft = item
            .file_type()
            .map_err(|e| format!("{} の種別を取得できません: {e}", item.path().display()))?;
        if !ft.is_file() || ft.is_symlink() {
            continue;
        }
        let rel = item.file_name().to_string_lossy().to_string();
        let reason = match pats.reason(&rel, &rel) {
            Some(reason) => Some(reason),
            None if crate::owner::excluded(&item.path(), exclude_owner)? => {
                Some(crate::owner::REASON.to_string())
            }
            None => None,
        };
        if let Some(reason) = reason {
            excluded_paths.push((rel, reason));
            excluded_files += 1;
            continue;
        }
        let md = item
            .metadata()
            .map_err(|e| format!("{} の情報を取得できません: {e}", item.path().display()))?;
        let mtime = md
            .modified()
            .map(winfs::systemtime_to_secs)
            .map_err(|e| format!("{} の更新日時を取得できません: {e}", item.path().display()))?;
        total_bytes += md.len();
        newest = newest.max(mtime);
        entries.push(FileEntry {
            rel,
            size: md.len(),
            mtime,
        });
    }
    entries.sort_by(|a, b| a.rel.cmp(&b.rel));
    let mut h = Sha256::new();
    for e in &entries {
        h.update(b"F\n");
        h.update(e.rel.as_bytes());
        h.update(b"\n");
        h.update(e.size.to_string().as_bytes());
        h.update(b"\n");
        h.update(e.mtime.to_string().as_bytes());
        h.update(b"\n");
    }
    Ok(DirScan {
        entries,
        dirs: Vec::new(),
        total_bytes,
        newest_mtime: newest,
        hash: format!("{:x}", h.finalize()),
        excluded_files,
        excluded_dirs: 0,
        excluded_paths,
    })
}

pub fn hash_hex(parts: &[&str]) -> String {
    let mut h = Sha256::new();
    for p in parts {
        h.update(p.as_bytes());
        h.update(b"\n");
    }
    format!("{:x}", h.finalize())
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::path::PathBuf;

    fn tmp(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!(
            "autobackup_scan_{}_{}_{name}",
            std::process::id(),
            std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap()
                .as_nanos()
        ));
        fs::create_dir_all(&d).unwrap();
        d
    }

    fn setup(root: &Path) {
        fs::create_dir_all(root.join("sub")).unwrap();
        fs::write(root.join("a.txt"), b"hello").unwrap();
        fs::write(root.join("sub/b.txt"), b"world!").unwrap();
    }

    /// 既定オプションでの走査（大半のテストは除外の計数に関心が無い）。
    fn scan_here(root: &Path, pats: &Patterns) -> DirScan {
        scan_dir(root, pats, ScanOptions::default()).unwrap()
    }

    #[test]
    fn counts_individually_excluded_files() {
        let d = tmp("exccount");
        setup(&d);
        let p = Patterns::new(&["*.tmp".to_string()]);
        fs::write(d.join("x.tmp"), b"1").unwrap();
        fs::write(d.join("y.tmp"), b"2").unwrap();

        let s = scan_here(&d, &p);
        assert_eq!(s.file_count(), 2);
        assert_eq!(s.excluded_files, 2);
        assert_eq!(s.total_files_before_exclude(), 4);

        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn excluded_directory_contents_counted_only_when_requested() {
        let d = tmp("exccountdir");
        setup(&d);
        let p = Patterns::new(&["node_modules".to_string()]);
        fs::create_dir_all(d.join("node_modules/deep")).unwrap();
        fs::write(d.join("node_modules/a.js"), b"x").unwrap();
        fs::write(d.join("node_modules/deep/b.js"), b"x").unwrap();

        // 既定: 巨大ディレクトリを列挙しないので中身は数えない
        let fast = scan_dir(&d, &p, ScanOptions::default()).unwrap();
        assert_eq!(fast.excluded_dirs, 1);
        assert_eq!(fast.excluded_files, 0);
        assert_eq!(fast.total_files_before_exclude(), 2);

        // 明示指定した場合のみ、中のファイル数まで数える
        let full = scan_dir(
            &d,
            &p,
            ScanOptions {
                count_excluded: true,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(full.excluded_dirs, 1);
        assert_eq!(full.excluded_files, 2);
        assert_eq!(full.total_files_before_exclude(), 4);

        // どちらでもハッシュは同一でなければならない（計数は判定に影響しない）
        assert_eq!(fast.hash, full.hash);

        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn hash_is_stable_across_runs() {
        let d = tmp("stable");
        setup(&d);
        let p = Patterns::default();
        let s1 = scan_here(&d, &p);
        let s2 = scan_here(&d, &p);
        assert_eq!(s1.hash, s2.hash);
        assert_eq!(s1.entries.len(), 2);
        assert_eq!(s1.total_bytes, 11);
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn content_change_changes_hash() {
        let d = tmp("change");
        setup(&d);
        let p = Patterns::default();
        let before = scan_here(&d, &p).hash;
        fs::write(d.join("a.txt"), b"hello there").unwrap(); // サイズが変わる
        let after = scan_here(&d, &p).hash;
        assert_ne!(before, after);
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn excluded_files_do_not_affect_hash() {
        let d = tmp("exclude");
        setup(&d);
        let p = Patterns::new(&["*.tmp".to_string()]);
        let before = scan_here(&d, &p).hash;
        fs::write(d.join("junk.tmp"), b"junk").unwrap();
        let after = scan_here(&d, &p).hash;
        assert_eq!(before, after);
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn excluded_directory_is_skipped_entirely() {
        let d = tmp("excdir");
        setup(&d);
        let p = Patterns::new(&["node_modules".to_string()]);
        let before = scan_here(&d, &p).hash;
        fs::create_dir_all(d.join("node_modules/deep")).unwrap();
        fs::write(d.join("node_modules/deep/x.js"), b"x").unwrap();
        let after = scan_here(&d, &p).hash;
        assert_eq!(before, after);
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn default_excludes_cover_build_artifacts() {
        let d = tmp("defaults");
        setup(&d);
        let p = Patterns::new(&crate::config::default_exclude_patterns());
        let before = scan_here(&d, &p).hash;

        // トップレベル直下の一般的なビルド成果物・中間生成物。
        // いずれもバックアップ元ディレクトリからの相対パスにディレクトリを
        // 挟まないため、これらを追加しただけではハッシュは変化しないはず。
        fs::create_dir_all(d.join("target/debug")).unwrap();
        fs::write(d.join("target/debug/app.exe"), b"x").unwrap();
        fs::create_dir_all(d.join("node_modules/pkg")).unwrap();
        fs::create_dir_all(d.join("dist")).unwrap();
        fs::write(d.join("dist/bundle.js"), b"x").unwrap();
        fs::create_dir_all(d.join("build")).unwrap();
        fs::create_dir_all(d.join("tmp")).unwrap();
        fs::write(d.join("loose.exe"), b"x").unwrap();
        fs::write(d.join("loose.dll"), b"x").unwrap();
        fs::write(d.join("loose.so"), b"x").unwrap();
        fs::write(d.join("loose.pdb"), b"x").unwrap();
        fs::write(d.join(".DS_Store"), b"x").unwrap();

        let after = scan_here(&d, &p);
        assert_eq!(
            before, after.hash,
            "除外対象の追加でハッシュが変わってはいけない"
        );
        assert_eq!(
            after.entries.len(),
            2,
            "setup() の 2 ファイルだけが残るはず"
        );

        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn nested_src_tauri_target_is_excluded_but_project_files_kept() {
        let d = tmp("srctauri");
        setup(&d);
        let p = Patterns::new(&crate::config::default_exclude_patterns());

        // "src-tauri" 自体は除外対象ではない（Cargo.toml 等の正当なプロジェクト
        // ファイルを含みうる）ので、まずそれを含めた状態を基準にする。
        fs::create_dir_all(d.join("src-tauri")).unwrap();
        fs::write(d.join("src-tauri/Cargo.toml"), b"[package]").unwrap();
        let before = scan_here(&d, &p);

        // "src-tauri/target" だけがビルド成果物として除外されるべき。
        fs::create_dir_all(d.join("src-tauri/target/release")).unwrap();
        fs::write(d.join("src-tauri/target/release/app.exe"), b"x").unwrap();
        let after = scan_here(&d, &p);

        assert_eq!(
            before.hash, after.hash,
            "src-tauri/target の追加でハッシュが変わってはいけない"
        );
        assert!(
            after
                .entries
                .iter()
                .any(|e| e.rel == "src-tauri/Cargo.toml"),
            "src-tauri 配下の正当なファイルは除外されてはいけない"
        );
        assert!(
            !after
                .entries
                .iter()
                .any(|e| e.rel.contains("src-tauri/target")),
            "src-tauri/target 配下は除外されるべき"
        );

        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn empty_directory_is_detected() {
        let d = tmp("emptydir");
        setup(&d);
        let p = Patterns::default();
        let before = scan_here(&d, &p).hash;
        fs::create_dir_all(d.join("newempty")).unwrap();
        let after = scan_here(&d, &p).hash;
        assert_ne!(before, after);
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn missing_destination_scans_to_none() {
        let d = tmp("missing");
        let p = Patterns::default();
        assert!(scan_dir_optional(&d.join("nope"), &p).unwrap().is_none());
        let _ = fs::remove_dir_all(&d);
    }
}
