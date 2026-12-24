//! 実行 1 回分の構造化記録。
//!
//! ログ本体（`.log`）は人が読むための原文であり、GUI のリストビューが必要とする
//! 「所要時間」「ファイル数」「容量」などを日本語の本文から読み戻すのは脆い。
//! そこでログと同名の `.json` を併置し、一覧表示はこちらを読む。
//! ログの保持日数によるローテーションは両方を対象にする（`logging::rotate`）。

use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use crate::config::save_json_atomically;

/// 処理結果の内訳。実行全体・ターゲット単位の双方で使う。
#[derive(Serialize, Deserialize, Clone, Debug, Default, PartialEq, Eq)]
pub struct Counts {
    /// 判定対象になったサブフォルダ数
    pub folders: u64,
    pub skipped: u64,
    pub succeeded: u64,
    pub failed: u64,
    /// バックアップ元から消えたが宛先に残っている成果物の数
    pub orphan: u64,
}

impl Counts {
    pub fn add(&mut self, other: &Counts) {
        self.folders += other.folders;
        self.skipped += other.skipped;
        self.succeeded += other.succeeded;
        self.failed += other.failed;
        self.orphan += other.orphan;
    }

    /// 「成功 2 / スキップ 10 / 失敗 0」のような表示用文字列。
    pub fn summary(&self) -> String {
        let mut s = format!(
            "成功 {} / スキップ {} / 失敗 {}",
            self.succeeded, self.skipped, self.failed
        );
        if self.orphan > 0 {
            s.push_str(&format!(" / 孤立 {}", self.orphan));
        }
        s
    }
}

/// サブフォルダ 1 件の処理記録。
#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct FolderRecord {
    pub target: String,
    pub sub_folder: String,
    pub started_utc: String,
    pub duration_secs: f64,
    /// `SKIP` / `COPIED` / `COMPRESSED` / `ERROR` / `DRYRUN` / `ORPHAN`
    pub outcome: String,
    pub detail: String,

    /// 除外を適用する前に見つかったファイル数
    pub files_total: u64,
    /// 除外パターンで除かれたファイル数
    pub files_excluded: u64,
    /// 除外パターンで丸ごと除かれたディレクトリ数
    pub dirs_excluded: u64,
    /// 実際にバックアップ対象となったファイル数
    pub files_included: u64,
    pub dirs_included: u64,
    /// 対象ファイルの合計容量
    pub bytes_included: u64,
    /// 走査に掛かった時間。大規模フォルダの運用判断に使う。
    #[serde(default)]
    pub scan_duration_secs: f64,

    /// 今回実際に書き込んだ容量（据え置いた分は含まない）
    pub written_bytes: u64,
    /// 宛先の成果物サイズ（7z ならアーカイブのバイト数）
    pub dest_bytes: u64,

    pub copied_files: u64,
    pub reused_files: u64,
    pub deleted_files: u64,
}

impl FolderRecord {
    /// 圧縮率（成果物 / 対象容量）。算出できない場合は `None`。
    pub fn compression_ratio(&self) -> Option<f64> {
        if self.bytes_included == 0 || self.dest_bytes == 0 {
            return None;
        }
        Some(self.dest_bytes as f64 / self.bytes_included as f64)
    }
}

/// ターゲット 1 件の処理記録。
#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct TargetRecord {
    pub name: String,
    pub mode: String,
    pub source_dir: String,
    pub destination_dir: String,
    pub started_utc: String,
    pub duration_secs: f64,
    pub counts: Counts,
    pub files_included: u64,
    pub bytes_included: u64,
    pub written_bytes: u64,
    /// ターゲット全体を中止させたエラー（無ければ空文字列）
    pub error: String,
}

/// 実行 1 回分の記録。
#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct RunRecord {
    pub version: u32,
    pub tool_version: String,
    pub started_utc: String,
    pub finished_utc: String,
    pub duration_secs: f64,
    pub exit_code: i32,
    pub dry_run: bool,
    pub forced: bool,
    pub cancelled: bool,
    pub config_path: String,
    pub log_file: String,
    pub counts: Counts,
    pub warnings: u64,
    pub errors: u64,
    pub targets: Vec<TargetRecord>,
    pub folders: Vec<FolderRecord>,
}

impl RunRecord {
    pub fn new(tool_version: &str) -> Self {
        Self {
            version: 1,
            tool_version: tool_version.to_string(),
            ..Default::default()
        }
    }

    pub fn files_included(&self) -> u64 {
        self.folders.iter().map(|f| f.files_included).sum()
    }

    pub fn bytes_included(&self) -> u64 {
        self.folders.iter().map(|f| f.bytes_included).sum()
    }

    pub fn written_bytes(&self) -> u64 {
        self.folders.iter().map(|f| f.written_bytes).sum()
    }

    /// 実行種別の短い表示（通常 / ドライラン / 強制）。
    pub fn kind_label(&self) -> String {
        let mut parts = Vec::new();
        if self.dry_run {
            parts.push("ドライラン");
        }
        if self.forced {
            parts.push("強制");
        }
        if self.cancelled {
            parts.push("中断");
        }
        if parts.is_empty() {
            "通常".to_string()
        } else {
            parts.join("+")
        }
    }

    pub fn save(&self, path: &Path) -> Result<(), String> {
        save_json_atomically(path, self)
    }

    pub fn load(path: &Path) -> Option<RunRecord> {
        let text = std::fs::read_to_string(path).ok()?;
        serde_json::from_str(&text).ok()
    }
}

/// ログ本体のパスから、対応する構造化記録のパスを求める。
pub fn record_path_for(log_path: &Path) -> PathBuf {
    log_path.with_extension("json")
}

/// 一覧表示用のエントリ。記録が読めない古いログでも行としては出す。
#[derive(Clone, Debug)]
pub struct RunEntry {
    pub log_path: PathBuf,
    pub file_name: String,
    pub log_bytes: u64,
    pub record: Option<RunRecord>,
}

/// ログディレクトリを走査して実行履歴を新しい順に返す。
pub fn list_runs(log_dir: &Path) -> Vec<RunEntry> {
    let Ok(rd) = std::fs::read_dir(log_dir) else {
        return Vec::new();
    };
    let mut out: Vec<RunEntry> = rd
        .flatten()
        .filter(|e| {
            let n = e.file_name().to_string_lossy().to_lowercase();
            n.starts_with("backup_") && n.ends_with(".log")
        })
        .map(|e| {
            let log_path = e.path();
            RunEntry {
                file_name: e.file_name().to_string_lossy().to_string(),
                log_bytes: e.metadata().map(|m| m.len()).unwrap_or(0),
                record: RunRecord::load(&record_path_for(&log_path)),
                log_path,
            }
        })
        .collect();

    // ファイル名は backup_YYYYMMDD_HHMMSS 形式なので辞書順 = 時系列順になる。
    out.sort_by(|a, b| b.file_name.cmp(&a.file_name));
    out
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tmpdir(tag: &str) -> PathBuf {
        let d =
            std::env::temp_dir().join(format!("autobackup_runlog_{}_{tag}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    #[test]
    fn counts_aggregate_and_summarize() {
        let mut a = Counts {
            folders: 2,
            skipped: 1,
            succeeded: 1,
            failed: 0,
            orphan: 0,
        };
        a.add(&Counts {
            folders: 1,
            skipped: 0,
            succeeded: 0,
            failed: 1,
            orphan: 2,
        });
        assert_eq!(a.folders, 3);
        assert_eq!(a.failed, 1);
        assert!(a.summary().contains("孤立 2"));
    }

    #[test]
    fn record_path_swaps_extension() {
        assert_eq!(
            record_path_for(Path::new(r"C:\logs\backup_20260801_120000.log")),
            PathBuf::from(r"C:\logs\backup_20260801_120000.json")
        );
    }

    #[test]
    fn save_and_list_runs_newest_first() {
        let d = tmpdir("list");
        for name in ["backup_20260801_090000", "backup_20260801_100000"] {
            std::fs::write(d.join(format!("{name}.log")), b"line").unwrap();
            let mut r = RunRecord::new("1.0.0");
            r.started_utc = format!("{name}Z");
            r.save(&d.join(format!("{name}.json"))).unwrap();
        }
        // 記録の無い古いログも一覧には出す
        std::fs::write(d.join("backup_20260731.log"), b"old").unwrap();

        let runs = list_runs(&d);
        assert_eq!(runs.len(), 3);
        assert!(runs[0].file_name.contains("100000"));
        assert!(runs[0].record.is_some());
        assert!(runs[2].record.is_none());

        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn compression_ratio_needs_both_sides() {
        let mut f = FolderRecord {
            bytes_included: 1000,
            dest_bytes: 250,
            ..Default::default()
        };
        assert_eq!(f.compression_ratio(), Some(0.25));
        f.dest_bytes = 0;
        assert!(f.compression_ratio().is_none());
    }

    #[test]
    fn kind_label_reflects_flags() {
        let mut r = RunRecord::new("1.0.0");
        assert_eq!(r.kind_label(), "通常");
        r.dry_run = true;
        r.forced = true;
        assert_eq!(r.kind_label(), "ドライラン+強制");
    }
}
