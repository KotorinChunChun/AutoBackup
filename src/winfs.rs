//! Windows 固有のファイルシステム操作。
//!
//! - 作成日時を含むタイムスタンプの設定（FR-23）。`std` にはこの API が無いため FFI を使う。
//! - 共有モード 0 のファイルオープンを利用した多重起動防止（FR-100〜102）。
//! - 一時ファイルからの原子的な置換（FR-53）。

use std::ffi::c_void;
use std::fs::{File, OpenOptions};
use std::io;
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::AsRawHandle;
use std::path::Path;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

/// 中断時に残った成果物を判別するための一時ファイル拡張子（FR-56）。
pub const TEMP_SUFFIX: &str = ".autobackup-tmp";

const FILE_WRITE_ATTRIBUTES: u32 = 0x0000_0100;
const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
const ERROR_SHARING_VIOLATION: i32 = 32;
const ERROR_LOCK_VIOLATION: i32 = 33;

/// 1601-01-01 と 1970-01-01 の差（100ns 単位）。
const EPOCH_DIFF_100NS: i64 = 116_444_736_000_000_000;

#[repr(C)]
#[derive(Clone, Copy, Default)]
struct FileTimeRaw {
    low: u32,
    high: u32,
}

#[link(name = "kernel32")]
extern "system" {
    fn SetFileTime(
        handle: *mut c_void,
        creation: *const FileTimeRaw,
        access: *const FileTimeRaw,
        write: *const FileTimeRaw,
    ) -> i32;
    fn FreeConsole() -> i32;
}

#[derive(Clone, Copy, Debug, Default)]
pub struct FileTimes {
    pub created: Option<SystemTime>,
    pub accessed: Option<SystemTime>,
    pub modified: Option<SystemTime>,
}

impl FileTimes {
    pub fn from_metadata(md: &std::fs::Metadata) -> Self {
        Self {
            created: md.created().ok(),
            accessed: md.accessed().ok(),
            modified: md.modified().ok(),
        }
    }

    pub fn is_empty(&self) -> bool {
        self.created.is_none() && self.accessed.is_none() && self.modified.is_none()
    }
}

fn to_raw(t: SystemTime) -> FileTimeRaw {
    let ticks: i64 = match t.duration_since(UNIX_EPOCH) {
        Ok(d) => EPOCH_DIFF_100NS.saturating_add((d.as_nanos() / 100) as i64),
        Err(e) => EPOCH_DIFF_100NS.saturating_sub((e.duration().as_nanos() / 100) as i64),
    };
    let bits = ticks as u64;
    FileTimeRaw {
        low: bits as u32,
        high: (bits >> 32) as u32,
    }
}

/// UNIX 秒 → `SystemTime`。
pub fn secs_to_systemtime(secs: i64) -> SystemTime {
    if secs >= 0 {
        UNIX_EPOCH + Duration::from_secs(secs as u64)
    } else {
        UNIX_EPOCH - Duration::from_secs(secs.unsigned_abs())
    }
}

/// `SystemTime` → UNIX 秒（切り捨て）。
pub fn systemtime_to_secs(t: SystemTime) -> i64 {
    match t.duration_since(UNIX_EPOCH) {
        Ok(d) => d.as_secs() as i64,
        Err(e) => -(e.duration().as_secs() as i64),
    }
}

/// ファイルまたはディレクトリのタイムスタンプを設定する。
///
/// ディレクトリを開くには `FILE_FLAG_BACKUP_SEMANTICS` が必須。
pub fn set_times(path: &Path, times: &FileTimes) -> io::Result<()> {
    if times.is_empty() {
        return Ok(());
    }
    let file = OpenOptions::new()
        .access_mode(FILE_WRITE_ATTRIBUTES)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(path)?;

    let created = times.created.map(to_raw);
    let accessed = times.accessed.map(to_raw);
    let modified = times.modified.map(to_raw);

    let as_ptr = |v: &Option<FileTimeRaw>| -> *const FileTimeRaw {
        v.as_ref()
            .map_or(std::ptr::null(), |x| x as *const FileTimeRaw)
    };

    let ok = unsafe {
        SetFileTime(
            file.as_raw_handle() as *mut c_void,
            as_ptr(&created),
            as_ptr(&accessed),
            as_ptr(&modified),
        )
    };
    if ok == 0 {
        Err(io::Error::last_os_error())
    } else {
        Ok(())
    }
}

/// 読み取り専用属性を落とす。読み取り専用ファイルは削除も上書きリネームもできないため。
pub fn clear_readonly(path: &Path) -> io::Result<()> {
    let md = std::fs::metadata(path)?;
    let mut perm = md.permissions();
    if perm.readonly() {
        #[allow(clippy::permissions_set_readonly_false)]
        perm.set_readonly(false);
        std::fs::set_permissions(path, perm)?;
    }
    Ok(())
}

/// 一時ファイルを最終名へ置換する。同一ディレクトリ内のリネームなので原子的に行われる。
pub fn replace_atomically(tmp: &Path, dest: &Path) -> io::Result<()> {
    match std::fs::rename(tmp, dest) {
        Ok(()) => Ok(()),
        Err(e) => {
            // 既存ファイルが読み取り専用だとリネームが拒否されるので、属性を落として再試行する。
            if dest.exists() && clear_readonly(dest).is_ok() {
                std::fs::rename(tmp, dest)
            } else {
                Err(e)
            }
        }
    }
}

/// 読み取り専用でも削除する。
pub fn remove_file_force(path: &Path) -> io::Result<()> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) => {
            if clear_readonly(path).is_ok() {
                std::fs::remove_file(path)
            } else {
                Err(e)
            }
        }
    }
}

/// 多重起動防止用のロック。ハンドルが生きている間だけロックが保持される。
///
/// プロセスが異常終了しても OS がハンドルを閉じるため、ロックが残留しない。
#[derive(Debug)]
pub struct LockFile {
    _file: File,
}

pub fn acquire_lock(path: &Path) -> io::Result<LockFile> {
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let file = OpenOptions::new()
        .create(true)
        .write(true)
        .share_mode(0) // 他プロセスからの一切の共有を拒否する
        .open(path)?;
    Ok(LockFile { _file: file })
}

/// ロック取得の失敗が「他プロセスが実行中」によるものか判定する。
pub fn is_locked_by_other(e: &io::Error) -> bool {
    matches!(
        e.raw_os_error(),
        Some(ERROR_SHARING_VIOLATION) | Some(ERROR_LOCK_VIOLATION)
    )
}

/// GUI 起動時にコンソールウィンドウを閉じる。
pub fn free_console() {
    unsafe {
        FreeConsole();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secs_roundtrip() {
        for s in [0i64, 1, 1_700_000_000, -1] {
            assert_eq!(systemtime_to_secs(secs_to_systemtime(s)), s);
        }
    }

    #[test]
    fn epoch_maps_to_expected_filetime() {
        let ft = to_raw(UNIX_EPOCH);
        let bits = ((ft.high as u64) << 32) | ft.low as u64;
        assert_eq!(bits as i64, EPOCH_DIFF_100NS);
    }

    #[test]
    fn set_and_read_back_times() {
        let dir = std::env::temp_dir().join(format!("autobackup_test_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let f = dir.join("t.txt");
        std::fs::write(&f, b"x").unwrap();

        let want = secs_to_systemtime(1_600_000_000);
        set_times(
            &f,
            &FileTimes {
                created: Some(want),
                accessed: Some(want),
                modified: Some(want),
            },
        )
        .unwrap();

        let md = std::fs::metadata(&f).unwrap();
        assert_eq!(systemtime_to_secs(md.modified().unwrap()), 1_600_000_000);
        assert_eq!(systemtime_to_secs(md.created().unwrap()), 1_600_000_000);

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn lock_is_exclusive() {
        let dir = std::env::temp_dir().join(format!("autobackup_lock_{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let p = dir.join("lock");
        let held = acquire_lock(&p).unwrap();
        let second = acquire_lock(&p);
        assert!(second.is_err());
        assert!(is_locked_by_other(&second.unwrap_err()));
        drop(held);
        assert!(acquire_lock(&p).is_ok());
        let _ = std::fs::remove_dir_all(&dir);
    }
}

/// GUI サブシステムでも通常 CLI は親コンソールへ接続する。
pub fn attach_console() {
    #[link(name = "kernel32")]
    extern "system" {
        fn AttachConsole(process_id: u32) -> i32;
        fn AllocConsole() -> i32;
    }
    unsafe {
        if AttachConsole(u32::MAX) == 0 {
            AllocConsole();
        }
    }
}
