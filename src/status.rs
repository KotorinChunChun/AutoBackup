//! 実行結果の機械可読な記録（FR-120〜122）。
//!
//! 深夜バッチが静かに失敗して長期間気づかない、という運用事故を防ぐための仕組み。
//! ログと違い「最後にいつ成功したか」を一意に取り出せる。

use std::collections::BTreeMap;
use std::path::Path;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};

use crate::config::save_json_atomically;

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
#[serde(default)]
pub struct Status {
    pub last_run_utc: String,
    /// 失敗が 1 件も無かった最後の実行時刻。失敗した実行では更新しない。
    pub last_success_utc: String,
    pub exit_code: i32,
    pub duration_secs: u64,
    pub total: u64,
    pub skipped: u64,
    pub succeeded: u64,
    pub failed: u64,
    pub failures: Vec<String>,
    pub targets: BTreeMap<String, TargetHealth>,
}

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
#[serde(default)]
pub struct TargetHealth {
    pub identity: String,
    pub last_attempt_utc: String,
    pub last_verified_utc: String,
    pub last_written_utc: String,
    pub consecutive_failures: u32,
    pub last_result: String,
}

pub fn target_identity(source: &str, destination: &str, mode: &str) -> String {
    format!(
        "{}|{}|{}",
        crate::paths::norm_key(Path::new(source)),
        crate::paths::norm_key(Path::new(destination)),
        mode
    )
}

pub fn update_targets(
    previous: &mut BTreeMap<String, TargetHealth>,
    record: &crate::runlog::RunRecord,
    cancelled: bool,
    now: &str,
) {
    for target in &record.targets {
        let identity = target_identity(&target.source_dir, &target.destination_dir, &target.mode);
        let health = previous.entry(target.name.to_lowercase()).or_default();
        if health.identity != identity {
            *health = TargetHealth {
                identity,
                ..Default::default()
            };
        }
        health.last_attempt_utc = now.into();
        if cancelled {
            health.last_result = "中断（全体未完了）".into();
        } else if target.counts.failed > 0 || !target.error.is_empty() {
            health.last_result = "失敗".into();
            health.consecutive_failures = health.consecutive_failures.saturating_add(1);
        } else if target.counts.folders == 0 {
            health.last_result = "対象なし".into();
        } else {
            health.last_result = if target.written_bytes > 0 {
                "書込完了"
            } else {
                "変更なし・確認済み"
            }
            .into();
            health.last_verified_utc = now.into();
            health.consecutive_failures = 0;
            if target.written_bytes > 0 {
                health.last_written_utc = now.into();
            }
        }
    }
}

impl Status {
    pub fn load(path: &Path) -> Option<Status> {
        let text = std::fs::read_to_string(path).ok()?;
        serde_json::from_str(&text).ok()
    }

    pub fn save(&self, path: &Path) -> Result<(), String> {
        save_json_atomically(path, self)
    }

    /// 最終成功からの経過日数。成功記録が無い場合は `None`。
    pub fn days_since_success(&self) -> Option<i64> {
        let t = DateTime::parse_from_rfc3339(&self.last_success_utc).ok()?;
        Some((Utc::now() - t.with_timezone(&Utc)).num_days())
    }
}

pub fn now_rfc3339() -> String {
    Utc::now().format("%Y-%m-%dT%H:%M:%SZ").to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip() {
        let d = std::env::temp_dir().join(format!("autobackup_status_{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let p = d.join("status.json");
        let s = Status {
            last_run_utc: now_rfc3339(),
            last_success_utc: now_rfc3339(),
            exit_code: 0,
            duration_secs: 12,
            total: 3,
            skipped: 2,
            succeeded: 1,
            failed: 0,
            failures: vec![],
            ..Default::default()
        };
        s.save(&p).unwrap();
        let back = Status::load(&p).unwrap();
        assert_eq!(back.total, 3);
        assert_eq!(back.days_since_success(), Some(0));
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn missing_success_time_returns_none() {
        let s = Status::default();
        assert!(s.days_since_success().is_none());
    }

    #[test]
    fn health_separates_skip_write_failure_and_cancel() {
        let mut targets = BTreeMap::new();
        let mut record = crate::runlog::RunRecord::default();
        record.targets.push(crate::runlog::TargetRecord {
            name: "A".into(),
            written_bytes: 1,
            counts: crate::runlog::Counts {
                folders: 1,
                succeeded: 1,
                ..Default::default()
            },
            ..Default::default()
        });
        update_targets(&mut targets, &record, false, "t1");
        record.targets[0].counts.succeeded = 0;
        record.targets[0].written_bytes = 0;
        record.targets[0].counts.skipped = 1;
        update_targets(&mut targets, &record, false, "t2");
        assert_eq!(targets["a"].last_written_utc, "t1");
        assert_eq!(targets["a"].last_verified_utc, "t2");
        record.targets[0].counts.failed = 1;
        update_targets(&mut targets, &record, false, "t3");
        assert_eq!(targets["a"].consecutive_failures, 1);
        update_targets(&mut targets, &record, true, "t4");
        assert_eq!(targets["a"].last_verified_utc, "t2");
    }
}
