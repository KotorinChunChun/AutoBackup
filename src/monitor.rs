//! 実行中バックアップの監視。旧版はログから進捗を読み取る。
use std::collections::HashMap;
use std::io::{BufRead, BufReader, Seek, SeekFrom};
use std::os::windows::process::CommandExt;
use std::path::{Path, PathBuf};
use std::process::Command;

use serde::Deserialize;

const NO_WINDOW: u32 = 0x0800_0000;
const UNIX_OFFSET: u64 = 116444736000000000;

#[repr(C)]
#[derive(Default)]
struct FileTime {
    low: u32,
    high: u32,
}
impl FileTime {
    fn value(&self) -> u64 {
        (self.high as u64) << 32 | self.low as u64
    }
}

#[link(name = "kernel32")]
extern "system" {
    fn OpenProcess(access: u32, inherit: i32, pid: u32) -> *mut std::ffi::c_void;
    fn CloseHandle(handle: *mut std::ffi::c_void) -> i32;
    fn GetProcessTimes(
        handle: *mut std::ffi::c_void,
        start: *mut FileTime,
        end: *mut FileTime,
        kernel: *mut FileTime,
        user: *mut FileTime,
    ) -> i32;
    fn QueryFullProcessImageNameW(
        handle: *mut std::ffi::c_void,
        flags: u32,
        name: *mut u16,
        size: *mut u32,
    ) -> i32;
    fn WaitForSingleObject(handle: *mut std::ffi::c_void, timeout: u32) -> u32;
}
#[link(name = "shell32")]
extern "system" {
    fn CommandLineToArgvW(command: *const u16, count: *mut i32) -> *mut *mut u16;
}
#[link(name = "kernel32")]
extern "system" {
    fn LocalFree(memory: *mut std::ffi::c_void) -> *mut std::ffi::c_void;
}

struct Handle(*mut std::ffi::c_void);

/// 問い合わせに失敗して生死が分からない場合は、実行中として扱う。
pub fn process_has_ended(pid: u32) -> bool {
    const SYNCHRONIZE: u32 = 0x0010_0000;
    const ERROR_INVALID_PARAMETER: i32 = 87;
    const WAIT_OBJECT_0: u32 = 0;
    let raw = unsafe { OpenProcess(SYNCHRONIZE, 0, pid) };
    if raw.is_null() {
        return std::io::Error::last_os_error().raw_os_error() == Some(ERROR_INVALID_PARAMETER);
    }
    let handle = Handle(raw);
    unsafe { WaitForSingleObject(handle.0, 0) == WAIT_OBJECT_0 }
}

/// 親が異常終了しても、圧縮・検証を続ける子プロセスが残る場合がある。
pub fn live_parent_ids() -> Result<std::collections::HashSet<u32>, String> {
    let output = Command::new("pwsh")
        .args([
            "-NoProfile",
            "-NonInteractive",
            "-Command",
            "$ErrorActionPreference='Stop'; Get-CimInstance Win32_Process | ForEach-Object ParentProcessId",
        ])
        .creation_flags(NO_WINDOW)
        .output()
        .map_err(|e| e.to_string())?;
    if !output.status.success() || output.stdout.is_empty() {
        return Err("プロセス一覧を取得できません。".into());
    }
    String::from_utf8_lossy(&output.stdout)
        .lines()
        .map(|line| line.trim().parse::<u32>().map_err(|e| e.to_string()))
        .collect()
}

impl Drop for Handle {
    fn drop(&mut self) {
        unsafe {
            CloseHandle(self.0);
        }
    }
}
impl Handle {
    fn open(pid: u32, stop: bool) -> Result<Self, String> {
        let raw = unsafe { OpenProcess(0x1000 | 0x00100000 | if stop { 1 } else { 0 }, 0, pid) };
        if raw.is_null() {
            Err(format!(
                "PID {pid} を参照できません: {}",
                std::io::Error::last_os_error()
            ))
        } else {
            Ok(Self(raw))
        }
    }
    fn identity(&self, pid: u32) -> Result<Identity, String> {
        let (mut start, mut end, mut kernel, mut user) = (
            FileTime::default(),
            FileTime::default(),
            FileTime::default(),
            FileTime::default(),
        );
        let mut buf = vec![0u16; 32768];
        let mut size = buf.len() as u32;
        unsafe {
            if GetProcessTimes(self.0, &mut start, &mut end, &mut kernel, &mut user) == 0
                || QueryFullProcessImageNameW(self.0, 0, buf.as_mut_ptr(), &mut size) == 0
            {
                return Err(format!(
                    "PID {pid} の識別情報を取得できません: {}",
                    std::io::Error::last_os_error()
                ));
            }
        }
        Ok(Identity {
            pid,
            executable: String::from_utf16_lossy(&buf[..size as usize]),
            started: start.value(),
        })
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Identity {
    pub pid: u32,
    pub executable: String,
    pub started: u64,
}
impl Identity {
    pub fn current() -> Result<Self, String> {
        let pid = std::process::id();
        Handle::open(pid, false)?.identity(pid)
    }
    pub fn elapsed(&self) -> u64 {
        let start = self.started.saturating_sub(UNIX_OFFSET) / 10_000_000;
        (chrono::Utc::now().timestamp().max(0) as u64).saturating_sub(start)
    }
}

pub fn force_stop(expected: &Identity) -> Result<(), String> {
    if !Path::new(&expected.executable)
        .file_name()
        .is_some_and(|name| {
            name.to_string_lossy()
                .eq_ignore_ascii_case("autobackup.exe")
        })
    {
        return Err("AutoBackup以外のプロセスは停止できません。".into());
    }
    let handle = Handle::open(expected.pid, true)?;
    if handle.identity(expected.pid)? != *expected {
        return Err(
            "プロセスの開始時刻または実行ファイルが変わりました。再取得してください。".into(),
        );
    }
    if unsafe { WaitForSingleObject(handle.0, 0) } == 0 {
        return Err("対象プロセスは終了済みです。".into());
    }
    // ハンドルを保持したまま停止する。終了済みPIDが別プロセスに再利用されるのを防ぐ。
    let output = Command::new("taskkill.exe")
        .args(["/PID", &expected.pid.to_string(), "/T", "/F"])
        .creation_flags(NO_WINDOW)
        .output()
        .map_err(|e| format!("強制中断を実行できません: {e}"))?;
    if !output.status.success() {
        return Err(format!(
            "プロセスツリーの終了に失敗しました（taskkill: {:?}）。再取得してください。",
            output.status.code()
        ));
    }
    if unsafe { WaitForSingleObject(handle.0, 10_000) } != 0 {
        return Err(format!(
            "PID {} の終了を確認できません（taskkill: {:?}）。",
            expected.pid,
            output.status.code()
        ));
    }
    Ok(())
}

fn arguments(command: &str) -> Vec<String> {
    let wide: Vec<u16> = command.encode_utf16().chain(Some(0)).collect();
    let mut count = 0;
    let ptr = unsafe { CommandLineToArgvW(wide.as_ptr(), &mut count) };
    if ptr.is_null() {
        return Vec::new();
    }
    let mut args = Vec::new();
    for i in 0..count {
        let arg = unsafe { *ptr.offset(i as isize) };
        let mut len = 0;
        unsafe {
            while *arg.add(len) != 0 {
                len += 1;
            }
        }
        args.push(String::from_utf16_lossy(unsafe {
            std::slice::from_raw_parts(arg, len)
        }));
    }
    unsafe {
        LocalFree(ptr.cast());
    }
    args
}

fn matches_backup(command: &str, executable: &str, config: &Path) -> bool {
    let args = arguments(command);
    if !args
        .iter()
        .skip(1)
        .any(|a| ["--run", "--hide", "--dry-run", "--force", "--deep-verify"].contains(&a.as_str()))
    {
        return false;
    }
    if let Some(index) = args.iter().position(|a| a == "--config") {
        let Some(value) = args.get(index + 1) else {
            return false;
        };
        if Path::new(value).is_absolute() {
            return crate::paths::norm_key(Path::new(value)) == crate::paths::norm_key(config);
        }
        // 相対設定はexeを基準とする。MSIXではユーザーデータが基準。
        let base = default_base(executable);
        return crate::paths::norm_key(&base.join(value)) == crate::paths::norm_key(config);
    }
    crate::paths::norm_key(&default_base(executable).join("config.json"))
        == crate::paths::norm_key(config)
}

fn default_base(executable: &str) -> PathBuf {
    if executable.to_lowercase().contains("\\windowsapps\\") {
        std::env::var_os("LOCALAPPDATA")
            .map(PathBuf::from)
            .unwrap_or_default()
            .join("AutoBackup")
    } else {
        Path::new(executable)
            .parent()
            .unwrap_or(Path::new("."))
            .to_path_buf()
    }
}

#[derive(Deserialize)]
struct ProcessRow {
    #[serde(rename = "ProcessId")]
    pid: u32,
    #[serde(rename = "ExecutablePath")]
    executable: Option<String>,
    #[serde(rename = "CommandLine")]
    command: Option<String>,
}

fn discover(config: &Path) -> Result<Vec<Identity>, String> {
    let output = Command::new("pwsh").args(["-NoProfile", "-NonInteractive", "-Command",
        "$ErrorActionPreference='Stop'; [Console]::OutputEncoding=[Text.UTF8Encoding]::new($false); ConvertTo-Json -InputObject @(Get-CimInstance Win32_Process -Filter \"Name = 'autobackup.exe'\" | Select-Object ProcessId,ExecutablePath,CommandLine) -Compress"])
        .creation_flags(NO_WINDOW).output().map_err(|e| format!("プロセス一覧を取得できません: {e}"))?;
    if !output.status.success() {
        return Err("バックアッププロセスの照会に失敗しました。".into());
    }
    let rows: Vec<ProcessRow> = serde_json::from_slice(&output.stdout)
        .map_err(|e| format!("プロセス一覧を読み取れません: {e}"))?;
    let mut found = Vec::new();
    for row in rows {
        let (Some(exe), Some(cmd)) = (row.executable, row.command) else {
            continue;
        };
        if row.pid == std::process::id() || !matches_backup(&cmd, &exe, config) {
            continue;
        }
        if let Ok(handle) = Handle::open(row.pid, false) {
            if let Ok(identity) = handle.identity(row.pid) {
                if identity.executable.eq_ignore_ascii_case(&exe) {
                    found.push(identity);
                }
            }
        }
    }
    Ok(found)
}

#[derive(Clone, Debug, Default)]
pub struct Progress {
    pub target: String,
    pub unit: String,
    pub phase: String,
    pub detail: String,
    pub completed: u64,
    pub failed: u64,
    pub skipped: u64,
    pub target_total: u64,
    pub target_done: u64,
    pub fraction: Option<f32>,
    pub finished: bool,
    pub updated: String,
}
impl Progress {
    pub fn line(&mut self, line: &str) {
        let Some((stamp, rest)) = line.split_once(" [") else {
            return;
        };
        let Some((_, message)) = rest.split_once("] ") else {
            return;
        };
        if message.starts_with("--- ターゲット「") {
            self.target = message
                .strip_prefix("--- ターゲット「")
                .unwrap()
                .split('」')
                .next()
                .unwrap_or("")
                .into();
            self.unit.clear();
            self.target_total = 0;
            self.target_done = 0;
            self.fraction = None;
        }
        if message.starts_with("処理単位: ") {
            self.target_total = message
                .split_whitespace()
                .nth(1)
                .and_then(|s| s.parse().ok())
                .unwrap_or(0);
        }
        let phase = if message.contains("圧縮・検証中") {
            Some("圧縮・検証")
        } else if message.contains("アーカイブ検証中") {
            Some("アーカイブ検証")
        } else if message.contains("OneDriveへアップロード中") {
            Some("アップロード")
        } else if message.contains("Git管理単位を探索中") {
            Some("Git探索")
        } else if message.contains("走査中") {
            Some("走査")
        } else if message.contains("コピー中") || message.starts_with("コピー ") {
            Some("コピー")
        } else if message.starts_with("[PROGRESS]") {
            Some("圧縮")
        } else {
            None
        };
        if let Some(phase) = phase {
            if self.phase != phase {
                self.fraction = None;
            }
            self.phase = phase.into();
            self.detail = message.into();
            self.updated = stamp.into();
            if let Some((_, rest)) = message.split_once(" / ") {
                if let Some((unit, _)) = rest.split_once(": ") {
                    self.unit = unit.into();
                }
            }
            if let Some(number) = message
                .strip_prefix("[PROGRESS] ")
                .and_then(|s| s.split('%').next())
                .and_then(|s| s.trim().parse::<f32>().ok())
            {
                self.fraction = Some((number / 100.0).clamp(0.0, 1.0));
            }
            if let Some(ratio) = message
                .strip_prefix("コピー ")
                .and_then(|s| s.split(':').next())
            {
                if let Some((done, total)) = ratio.split_once('/') {
                    if let (Ok(done), Ok(total)) =
                        (done.trim().parse::<f32>(), total.trim().parse::<f32>())
                    {
                        if total > 0.0 {
                            self.fraction = Some((done / total).clamp(0.0, 1.0));
                        }
                    }
                }
            }
        }
        for tag in [
            "[SKIP]",
            "[COMPRESSED]",
            "[COPIED]",
            "[DRYRUN]",
            "[UPLOAD]",
            "[ERROR]",
        ] {
            if message.starts_with(tag) && message.contains(" / ") && message.contains(" : ") {
                self.completed += 1;
                self.target_done += 1;
                self.failed += u64::from(tag == "[ERROR]");
                self.skipped += u64::from(tag == "[SKIP]");
                self.fraction = None;
                self.updated = stamp.into();
            }
        }
        if message.starts_with("=== 終了:") || message.contains("別のインスタンスが実行中")
        {
            self.finished = true;
            self.phase = "終了".into();
            self.detail = message.into();
            self.updated = stamp.into();
        }
    }
}

struct Tail {
    path: Option<PathBuf>,
    offset: u64,
    progress: Progress,
    lines: Vec<String>,
}
impl Tail {
    fn update(&mut self) -> Result<(), String> {
        let Some(path) = &self.path else {
            return Ok(());
        };
        let mut file =
            std::fs::File::open(path).map_err(|e| format!("ログを参照できません: {e}"))?;
        if file.metadata().map_err(|e| e.to_string())?.len() < self.offset {
            self.offset = 0;
            self.progress = Progress::default();
            self.lines.clear();
        }
        file.seek(SeekFrom::Start(self.offset))
            .map_err(|e| e.to_string())?;
        let mut reader = BufReader::new(file);
        let mut bytes = Vec::new();
        loop {
            bytes.clear();
            let n = reader
                .read_until(b'\n', &mut bytes)
                .map_err(|e| e.to_string())?;
            if n == 0 || bytes.last() != Some(&b'\n') {
                break;
            }
            self.offset += n as u64;
            let line = String::from_utf8_lossy(&bytes).trim_end().to_string();
            self.progress.line(&line);
            self.lines.push(line);
            if self.lines.len() > 300 {
                self.lines.drain(..100);
            }
        }
        Ok(())
    }
}

#[derive(Clone, Debug)]
pub struct LiveRun {
    pub identity: Identity,
    pub progress: Progress,
    pub log: Option<PathBuf>,
    pub lines: Vec<String>,
}

pub struct Watcher {
    config: PathBuf,
    log_dir: PathBuf,
    tails: HashMap<u32, (u64, Tail)>,
}
impl Watcher {
    pub fn new(config: PathBuf, log_dir: PathBuf) -> Self {
        Self {
            config,
            log_dir,
            tails: HashMap::new(),
        }
    }
    pub fn poll(&mut self) -> Result<Vec<LiveRun>, String> {
        let processes = discover(&self.config)?;
        self.tails.retain(|pid, (start, _)| {
            processes
                .iter()
                .any(|p| p.pid == *pid && p.started == *start)
        });
        let mut runs = Vec::new();
        for identity in processes {
            if !self.tails.contains_key(&identity.pid) {
                let path = associate_log(&self.log_dir, &identity);
                self.tails.insert(
                    identity.pid,
                    (
                        identity.started,
                        Tail {
                            path,
                            offset: 0,
                            progress: Progress::default(),
                            lines: Vec::new(),
                        },
                    ),
                );
            }
            let (_, tail) = self.tails.get_mut(&identity.pid).unwrap();
            if tail.path.is_none() {
                tail.path = associate_log(&self.log_dir, &identity);
            }
            tail.update()?;
            runs.push(LiveRun {
                identity,
                progress: tail.progress.clone(),
                log: tail.path.clone(),
                lines: tail.lines.clone(),
            });
        }
        Ok(runs)
    }
}

fn associate_log(dir: &Path, identity: &Identity) -> Option<PathBuf> {
    let started = identity.started.saturating_sub(UNIX_OFFSET) / 10_000_000;
    std::fs::read_dir(dir)
        .ok()?
        .filter_map(Result::ok)
        .filter_map(|entry| {
            let path = entry.path();
            if path.extension()?.to_str()? != "log"
                || !entry.file_name().to_string_lossy().starts_with("backup_")
            {
                return None;
            }
            let created = entry
                .metadata()
                .ok()?
                .created()
                .ok()?
                .duration_since(std::time::UNIX_EPOCH)
                .ok()?
                .as_secs();
            let delta = created.abs_diff(started);
            (delta <= 30).then_some((delta, path))
        })
        .min_by_key(|(delta, _)| *delta)
        .map(|(_, path)| path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    #[ignore = "合成したAutoBackupプロセスツリーを起動・強制終了する実機試験"]
    fn force_stop_checks_identity_and_terminates_only_its_process_tree() {
        let base = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("dev/temp/force-stop-test")
            .join(
                chrono::Utc::now()
                    .timestamp_nanos_opt()
                    .unwrap()
                    .to_string(),
            );
        std::fs::create_dir_all(&base).unwrap();
        let source = base.join("fixture.rs");
        std::fs::write(&source,r#"
use std::os::windows::process::CommandExt;
fn main() {
 let child=std::process::Command::new("pwsh").args(["-NoProfile","-NonInteractive","-Command","Start-Sleep -Seconds 120"])
  .creation_flags(0x08000000).spawn().unwrap();
 std::fs::write(std::env::args().nth(2).unwrap(),child.id().to_string()).unwrap();
 std::thread::sleep(std::time::Duration::from_secs(120));
}
"#).unwrap();
        let exe = base.join("autobackup.exe");
        assert!(Command::new("rustc")
            .arg(&source)
            .arg("-o")
            .arg(&exe)
            .creation_flags(NO_WINDOW)
            .status()
            .unwrap()
            .success());
        let pidfile = base.join("child.pid");
        let mut parent = Command::new(&exe)
            .arg("--run")
            .arg(&pidfile)
            .creation_flags(NO_WINDOW)
            .spawn()
            .unwrap();
        let expected = Handle::open(parent.id(), false)
            .unwrap()
            .identity(parent.id())
            .unwrap();
        struct Cleanup(Identity);
        impl Drop for Cleanup {
            fn drop(&mut self) {
                let _ = force_stop(&self.0);
            }
        }
        let _cleanup = Cleanup(expected.clone());
        for _ in 0..100 {
            if pidfile.exists() {
                break;
            }
            std::thread::sleep(std::time::Duration::from_millis(50));
        }
        let child_pid = std::fs::read_to_string(&pidfile)
            .unwrap()
            .parse::<u32>()
            .unwrap();
        let child = Handle::open(child_pid, false).unwrap();
        let mut stale = expected.clone();
        stale.started += 1;
        assert!(force_stop(&stale).is_err());
        assert!(parent.try_wait().unwrap().is_none());
        let current = Handle::open(std::process::id(), false).unwrap();
        force_stop(&expected).unwrap();
        assert!(parent.wait().is_ok());
        assert_eq!(unsafe { WaitForSingleObject(child.0, 5000) }, 0);
        assert_eq!(unsafe { WaitForSingleObject(current.0, 0) }, 258);
    }
    #[test]
    fn log_progress_counts_results_and_never_includes_dry_run_file_lines() {
        let mut p = Progress::default();
        for message in [
            "--- ターゲット「A」 モード=Copy",
            "処理単位: 3 件",
            "A / repo: 走査中",
            "コピー 2/4: file",
            "[COPIED] A / repo : 完了",
            "[DRYRUN INCLUDE] A / file",
            "[SKIP] A / repo2 : 変更なし",
            "[ERROR] A / repo3 : 失敗",
        ] {
            p.line(&format!("2026-10-07 12:00:00 [INFO] {message}"));
        }
        assert_eq!(p.target, "A");
        assert_eq!(p.unit, "repo");
        assert_eq!(p.completed, 3);
        assert_eq!(p.target_total, 3);
        assert_eq!(p.failed, 1);
        assert_eq!(p.skipped, 1);
        p.line("2026-10-07 12:00:00 [INFO] [PROGRESS] 53%");
        assert_eq!(p.fraction, Some(0.53));
        p.line("2026-10-07 12:00:00 [INFO] === 終了: 対象 3");
        assert!(p.finished);
    }
    #[test]
    fn gui_and_other_configs_are_not_stop_targets() {
        let cfg = Path::new(r"C:\data\config.json");
        assert!(matches_backup(
            r#""C:\app\autobackup.exe" --run --config "C:\data\config.json""#,
            r"C:\app\autobackup.exe",
            cfg
        ));
        assert!(!matches_backup(
            r#""C:\app\autobackup.exe" --monitor --config "C:\data\config.json""#,
            r"C:\app\autobackup.exe",
            cfg
        ));
        assert!(!matches_backup(
            r#""C:\app\autobackup.exe" --run --config "C:\other\config.json""#,
            r"C:\app\autobackup.exe",
            cfg
        ));
    }
    #[test]
    fn tail_handles_partial_utf8_line_without_double_counting() {
        let path = PathBuf::from(env!("CARGO_MANIFEST_DIR"))
            .join("dev/temp/monitor-tests")
            .join(format!(
                "{}.log",
                chrono::Utc::now().timestamp_nanos_opt().unwrap()
            ));
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, "2026-10-07 12:00:00 [INFO] [COPIED] A / repo : 完了").unwrap();
        let mut tail = Tail {
            path: Some(path.clone()),
            offset: 0,
            progress: Progress::default(),
            lines: Vec::new(),
        };
        tail.update().unwrap();
        assert_eq!(tail.progress.completed, 0);
        use std::io::Write;
        std::fs::OpenOptions::new()
            .append(true)
            .open(&path)
            .unwrap()
            .write_all(b"\n")
            .unwrap();
        tail.update().unwrap();
        tail.update().unwrap();
        assert_eq!(tail.progress.completed, 1);
    }
    #[test]
    fn force_stop_refuses_non_backup_and_stale_identity() {
        let current = Identity::current().unwrap();
        let mut stale = current.clone();
        stale.started += 1;
        assert!(force_stop(&stale).is_err());
        assert!(force_stop(&Identity {
            executable: "pwsh.exe".into(),
            ..current
        })
        .is_err());
    }
}
