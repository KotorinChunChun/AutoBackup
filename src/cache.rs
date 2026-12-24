//! 差分判定用キャッシュ（FR-35〜38）。
//!
//! キーにはモード・バックアップ元・バックアップ先を含める。サブフォルダ名だけを
//! キーにすると、設定を変更したときに前回の別条件のハッシュにヒットして誤スキップする。

use std::collections::BTreeMap;
use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::config::save_json_atomically;
use crate::paths;

#[derive(Serialize, Deserialize, Clone, Debug, Default)]
pub struct Entry {
    pub target_name: String,
    pub sub_folder: String,
    pub mode: String,
    pub source_dir: String,
    pub destination_dir: String,
    /// バックアップ元のメタデータハッシュ
    pub source_hash: String,
    /// deep_verify が有効な実行で記録する内容ハッシュ。
    #[serde(default)]
    pub source_content_hash: String,
    /// バックアップ先の状態を表す値。これが一致しない限りスキップしない（FR-41）。
    pub dest_fingerprint: String,
    #[serde(default)]
    pub destination_content_hash: String,
    pub dest_path: String,
    pub file_count: u64,
    pub total_bytes: u64,
    pub last_success_utc: String,
    /// 保存形式・除外等を含む設定指紋。秘密そのものは格納しない。
    #[serde(default)]
    pub config_fingerprint: String,
}

#[derive(Serialize, Deserialize, Clone, Debug)]
pub struct Cache {
    pub version: u32,
    pub entries: BTreeMap<String, Entry>,
}

impl Default for Cache {
    fn default() -> Self {
        Self {
            version: 1,
            entries: BTreeMap::new(),
        }
    }
}

impl Cache {
    /// 読み込みに失敗しても処理を止めない。破損時は空として扱い、警告だけ返す（FR-38）。
    pub fn load(path: &Path) -> (Cache, Option<String>) {
        if !path.exists() {
            return (Cache::default(), None);
        }
        match std::fs::read_to_string(path) {
            Err(e) => (
                Cache::default(),
                Some(format!(
                    "キャッシュを読み込めません ({}): {e}。全サブフォルダを処理対象とします。",
                    path.display()
                )),
            ),
            Ok(text) => match serde_json::from_str::<Cache>(&text) {
                Ok(c) => (c, None),
                Err(e) => (
                    Cache::default(),
                    Some(format!(
                        "キャッシュが破損しています ({}): {e}。全サブフォルダを処理対象とします。",
                        path.display()
                    )),
                ),
            },
        }
    }

    pub fn save(&self, path: &Path) -> Result<(), String> {
        save_json_atomically(path, self)
    }

    pub fn get(&self, key: &str) -> Option<&Entry> {
        self.entries.get(key)
    }

    pub fn put(&mut self, key: String, entry: Entry) {
        self.entries.insert(key, entry);
    }
}

/// キャッシュキー。モード・元・先・サブフォルダ名の組で一意にする。
pub fn make_key(mode: &str, source_dir: &Path, dest_dir: &Path, sub: &str) -> String {
    format!(
        "{}|{}|{}|{}",
        mode,
        paths::norm_key(source_dir),
        paths::norm_key(dest_dir),
        sub.to_lowercase()
    )
}

pub fn make_key_with_config(
    mode: &str,
    source_dir: &Path,
    dest_dir: &Path,
    sub: &str,
    config_fingerprint: &str,
) -> String {
    format!(
        "{}|{}",
        make_key(mode, source_dir, dest_dir, sub),
        config_fingerprint
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::path::PathBuf;

    #[test]
    fn key_changes_with_every_component() {
        let src = PathBuf::from(r"C:\data");
        let dst = PathBuf::from(r"C:\backup");
        let base = make_key("Copy", &src, &dst, "ProjectA");

        assert_ne!(base, make_key("7z_Archive", &src, &dst, "ProjectA"));
        assert_ne!(
            base,
            make_key("Copy", &PathBuf::from(r"C:\data2"), &dst, "ProjectA")
        );
        assert_ne!(
            base,
            make_key("Copy", &src, &PathBuf::from(r"C:\backup2"), "ProjectA")
        );
        assert_ne!(base, make_key("Copy", &src, &dst, "ProjectB"));
    }

    #[test]
    fn key_is_case_and_separator_insensitive_for_paths() {
        let a = make_key(
            "Copy",
            &PathBuf::from(r"C:\Data\"),
            &PathBuf::from(r"C:\Backup"),
            "P",
        );
        let b = make_key(
            "Copy",
            &PathBuf::from(r"c:/data"),
            &PathBuf::from(r"c:\backup"),
            "p",
        );
        assert_eq!(a, b);
    }

    #[test]
    fn broken_cache_falls_back_to_empty() {
        let d = std::env::temp_dir().join(format!("autobackup_cache_{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let p = d.join("cache.json");
        std::fs::write(&p, b"{ not json").unwrap();
        let (c, warn) = Cache::load(&p);
        assert!(c.entries.is_empty());
        assert!(warn.is_some());
        let _ = std::fs::remove_dir_all(&d);
    }

    #[test]
    fn save_and_load_roundtrip() {
        let d = std::env::temp_dir().join(format!("autobackup_cache2_{}", std::process::id()));
        std::fs::create_dir_all(&d).unwrap();
        let p = d.join("cache.json");
        let mut c = Cache::default();
        c.put(
            "k".to_string(),
            Entry {
                source_hash: "abc".into(),
                dest_fingerprint: "def".into(),
                ..Default::default()
            },
        );
        c.save(&p).unwrap();
        let (back, warn) = Cache::load(&p);
        assert!(warn.is_none());
        assert_eq!(back.get("k").unwrap().source_hash, "abc");
        let _ = std::fs::remove_dir_all(&d);
    }
}
