//! ログ出力とローテーション（FR-110〜116）。
//!
//! ログは「実行 1 回につき 1 ファイル」とする（FR-111a）。1 日に何度も実行する
//! 運用では日付単位の追記だと 1 ファイルに複数回分が混ざり、どこからどこまでが
//! 1 回の実行なのか読み取れなくなるため。

use std::fs::{File, OpenOptions};
use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Mutex;

use chrono::{Local, NaiveDate};

pub type Sink = Box<dyn Fn(String) + Send + Sync>;

pub struct Logger {
    file: Mutex<Option<File>>,
    echo_stdout: bool,
    sink: Option<Sink>,
    warns: AtomicU64,
    errors: AtomicU64,
}

impl Logger {
    /// 指定したパスにログを作成する。開けない場合でも処理は継続し、
    /// 標準出力／シンクへの出力だけを行う。
    pub fn new_at(path: &Path, echo_stdout: bool, sink: Option<Sink>) -> Self {
        let file = path
            .parent()
            .map(|d| std::fs::create_dir_all(d))
            .transpose()
            .ok()
            .and_then(|_| OpenOptions::new().create(true).append(true).open(path).ok());
        let open_failed = file.is_none();
        let logger = Self {
            file: Mutex::new(file),
            echo_stdout,
            sink,
            warns: AtomicU64::new(0),
            errors: AtomicU64::new(0),
        };
        if open_failed {
            logger.error(format!("ログファイルを開けません: {}", path.display()));
        }
        logger
    }

    /// ファイルを持たないロガー（`--help` 等、ログ不要な場面用）。
    pub fn stdout_only() -> Self {
        Self {
            file: Mutex::new(None),
            echo_stdout: true,
            sink: None,
            warns: AtomicU64::new(0),
            errors: AtomicU64::new(0),
        }
    }

    pub fn log(&self, level: &str, msg: &str) {
        match level {
            "WARN" => {
                self.warns.fetch_add(1, Ordering::Relaxed);
            }
            "ERROR" => {
                self.errors.fetch_add(1, Ordering::Relaxed);
            }
            _ => {}
        }
        let line = format!(
            "{} [{}] {}",
            Local::now().format("%Y-%m-%d %H:%M:%S"),
            level,
            msg
        );
        if let Ok(mut guard) = self.file.lock() {
            if let Some(f) = guard.as_mut() {
                if let Err(e) = writeln!(f, "{line}").and_then(|_| f.flush()) {
                    self.errors.fetch_add(1, Ordering::Relaxed);
                    if let Some(sink) = &self.sink {
                        sink(format!("ログの保存に失敗しました: {e}"));
                    }
                    *guard = None;
                }
            }
        }
        if self.echo_stdout {
            println!("{line}");
        }
        if let Some(sink) = &self.sink {
            sink(line);
        }
    }

    pub fn info(&self, msg: impl AsRef<str>) {
        self.log("INFO", msg.as_ref());
    }

    pub fn warn(&self, msg: impl AsRef<str>) {
        self.log("WARN", msg.as_ref());
    }

    pub fn error(&self, msg: impl AsRef<str>) {
        self.log("ERROR", msg.as_ref());
    }

    /// サブフォルダ 1 件の処理結果（`[SKIP]` / `[COPIED]` / …）。
    pub fn result(&self, tag: &str, target: &str, sub: &str, detail: &str) {
        let level = if tag == "ERROR" { "ERROR" } else { "INFO" };
        let msg = if detail.is_empty() {
            format!("[{tag}] {target} / {sub}")
        } else {
            format!("[{tag}] {target} / {sub} : {detail}")
        };
        self.log(level, &msg);
    }

    pub fn warn_count(&self) -> u64 {
        self.warns.load(Ordering::Relaxed)
    }

    pub fn error_count(&self) -> u64 {
        self.errors.load(Ordering::Relaxed)
    }
}

/// 今回の実行に使うログファイルのパスを決める。
///
/// `backup_YYYYMMDD_HHMMSS.log`。同一秒に複数回起動された場合は `_2`, `_3` … を付けて
/// 既存ファイルへの追記を避ける。
pub fn new_run_log_path(log_dir: &Path) -> PathBuf {
    let stamp = Local::now().format("%Y%m%d_%H%M%S").to_string();
    let first = log_dir.join(format!("backup_{stamp}.log"));
    if !first.exists() {
        return first;
    }
    for n in 2..1000 {
        let p = log_dir.join(format!("backup_{stamp}_{n}.log"));
        if !p.exists() {
            return p;
        }
    }
    first
}

/// 保持日数を過ぎたログファイルを削除する（FR-115）。0 なら削除しない。
///
/// ログ本体 (`.log`) と、同名の構造化記録 (`.json`) の両方が対象。
pub fn rotate(log_dir: &Path, retention_days: u32, logger: &Logger) {
    if retention_days == 0 {
        return;
    }
    let today = Local::now().date_naive();
    let entries = match std::fs::read_dir(log_dir) {
        Ok(e) => e,
        Err(_) => return,
    };
    for entry in entries.flatten() {
        let name = entry.file_name().to_string_lossy().to_string();
        let Some(date) = parse_log_date(&name) else {
            continue;
        };
        let age = (today - date).num_days();
        if age > retention_days as i64 {
            match std::fs::remove_file(entry.path()) {
                Ok(()) => logger.info(format!("古いログを削除しました: {name}")),
                Err(e) => logger.warn(format!("古いログを削除できません ({name}): {e}")),
            }
        }
    }
}

/// ログ関連ファイル名から日付を取り出す。形式が違えば `None`。
///
/// 受け付ける形式:
/// - `backup_YYYYMMDD.log` … 旧形式（日付単位で追記していた頃のもの）
/// - `backup_YYYYMMDD_HHMMSS.log` / `_2` 付き … 現行形式
/// - 上記の `.json`（構造化記録）
fn parse_log_date(name: &str) -> Option<NaiveDate> {
    let stem = name
        .strip_prefix("backup_")
        .and_then(|s| s.strip_suffix(".log").or_else(|| s.strip_suffix(".json")))?;
    let date_part = stem.split('_').next()?;
    if date_part.len() != 8 || !date_part.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    // 日付以降の部分は「無い」か「時刻(+連番)」のみを許す
    for part in stem.split('_').skip(1) {
        if part.is_empty() || !part.bytes().all(|b| b.is_ascii_digit()) {
            return None;
        }
    }
    NaiveDate::parse_from_str(date_part, "%Y%m%d").ok()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_legacy_and_current_log_names() {
        let want = NaiveDate::from_ymd_opt(2026, 7, 31);
        assert_eq!(parse_log_date("backup_20260731.log"), want);
        assert_eq!(parse_log_date("backup_20260731_030012.log"), want);
        assert_eq!(parse_log_date("backup_20260731_030012_2.log"), want);
        assert_eq!(parse_log_date("backup_20260731_030012.json"), want);
    }

    #[test]
    fn rejects_unrelated_names() {
        assert!(parse_log_date("backup_2026073.log").is_none());
        assert!(parse_log_date("other_20260731.log").is_none());
        assert!(parse_log_date("backup_20261332.log").is_none());
        assert!(parse_log_date("backup_20260731.log.bak").is_none());
        assert!(parse_log_date("backup_20260731_abc.log").is_none());
    }

    #[test]
    fn run_log_path_avoids_collision_within_same_second() {
        let d = std::env::temp_dir().join(format!("autobackup_logname_{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();

        let a = new_run_log_path(&d);
        std::fs::write(&a, b"").unwrap();
        let b = new_run_log_path(&d);
        assert_ne!(a, b);
        assert!(b.file_name().unwrap().to_string_lossy().contains("_2."));

        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn counts_warnings_and_errors() {
        let log = Logger::stdout_only();
        log.info("i");
        log.warn("w");
        log.error("e");
        log.error("e2");
        assert_eq!(log.warn_count(), 1);
        assert_eq!(log.error_count(), 2);
    }
}
