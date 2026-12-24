//! 成果物の世代保存。履歴領域内の manifest を持つ世代以外には触れない。

use std::fs;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use chrono::Utc;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::config::Target;
use crate::paths;

const HISTORY_DIR: &str = ".autobackup-history";
const MANIFEST: &str = "manifest.json";

#[derive(Serialize, Deserialize)]
struct Manifest {
    format: u32,
    target: String,
    created_nanos: i128,
    artifact: String,
}

struct Generation {
    dir: PathBuf,
    created_nanos: i128,
    bytes: u64,
}

/// 更新前の成果物を、同じ親ディレクトリ内の専用履歴領域へコピーする。
pub fn preserve(current: &Path, target: &Target) -> Result<(), String> {
    if target.history_count == 0 && target.history_days == 0 && target.history_max_bytes == 0 {
        return Ok(());
    }
    if !current.exists() {
        return Ok(());
    }
    reject_reparse_tree(current)?;
    let parent = current
        .parent()
        .ok_or_else(|| "成果物の親ディレクトリを取得できません。".to_string())?;
    let root = history_root(current, target)?;
    ensure_history_root(parent, &root)?;
    let stamp = Utc::now().format("%Y%m%dT%H%M%S%.9fZ");
    let generation = root.join(format!("{stamp}-{}", std::process::id()));
    fs::create_dir(&generation).map_err(|e| format!("世代用ディレクトリを作成できません: {e}"))?;

    let artifact = current
        .file_name()
        .ok_or_else(|| "成果物名を取得できません。".to_string())?;
    let copied = generation.join(artifact);
    let result = if current.is_dir() {
        copy_dir(current, &copied)
    } else {
        fs::copy(current, &copied)
            .map(|_| ())
            .map_err(|e| format!("履歴成果物をコピーできません: {e}"))
    };
    if let Err(e) = result {
        let _ = fs::remove_dir_all(&generation);
        return Err(e);
    }
    let times =
        crate::winfs::FileTimes::from_metadata(&fs::metadata(current).map_err(|e| e.to_string())?);
    crate::winfs::set_times(&copied, &times).map_err(|e| e.to_string())?;
    let manifest = Manifest {
        format: 1,
        target: target.name.clone(),
        created_nanos: now_nanos(),
        artifact: artifact.to_string_lossy().to_string(),
    };
    let text = serde_json::to_vec_pretty(&manifest)
        .map_err(|e| format!("履歴情報を作成できません: {e}"))?;
    fs::write(generation.join(MANIFEST), text).map_err(|e| format!("履歴情報を保存できません: {e}"))
}

/// 保持条件を満たさない、所有確認済みの古い世代だけを削除する。
///
/// 各上限は有効なものだけを適用し、最新の一世代は常に残す。0 が全てなら無効。
pub fn prune(current: &Path, target: &Target) -> Result<(), String> {
    if target.history_count == 0 && target.history_days == 0 && target.history_max_bytes == 0 {
        return Ok(());
    }
    let root = history_root(current, target)?;
    let mut entries = owned_generations(&root, target)?;
    entries.sort_by_key(|g| std::cmp::Reverse((g.created_nanos, g.dir.clone())));
    if entries.len() < 2 {
        return Ok(());
    }
    let now = now_nanos();
    let mut total: u64 = entries.iter().map(|g| g.bytes).sum();
    for (index, generation) in entries.iter().enumerate().rev() {
        // 最新世代は、設定値が厳しくても復元可能な最低一点として必ず残す。
        if index == 0 {
            continue;
        }
        let too_many = target.history_count > 0 && (index as u32) >= target.history_count;
        let too_old = target.history_days > 0
            && now.saturating_sub(generation.created_nanos)
                > i128::from(target.history_days) * 86_400_000_000_000;
        let too_large = target.history_max_bytes > 0 && total > target.history_max_bytes;
        if too_many || too_old || too_large {
            remove_owned_generation(generation)?;
            total = total.saturating_sub(generation.bytes);
        }
    }
    Ok(())
}

fn history_root(current: &Path, target: &Target) -> Result<PathBuf, String> {
    let parent = current
        .parent()
        .ok_or_else(|| "成果物の親ディレクトリを取得できません。".to_string())?;
    let artifact = current
        .file_name()
        .ok_or_else(|| "成果物名を取得できません。".to_string())?;
    let mut hash = Sha256::new();
    hash.update(artifact.as_encoded_bytes());
    Ok(parent
        .join(HISTORY_DIR)
        .join(paths::sanitize_file_name(&target.name))
        .join(format!(
            "{}-{:x}",
            paths::sanitize_file_name(&artifact.to_string_lossy()),
            hash.finalize()
        )))
}

fn ensure_history_root(parent: &Path, root: &Path) -> Result<(), String> {
    let mut ancestor = Some(parent);
    while let Some(path) = ancestor {
        if path.exists() {
            reject_reparse(path)?;
        }
        ancestor = path.parent();
    }
    let mut relative = PathBuf::new();
    for part in root
        .strip_prefix(parent)
        .map_err(|_| "履歴領域の親が不正です。".to_string())?
        .components()
    {
        relative.push(part.as_os_str());
        let path = parent.join(&relative);
        if !path.exists() {
            fs::create_dir(&path).map_err(|e| format!("履歴領域を作成できません: {e}"))?;
        }
        reject_reparse(&path)?;
    }
    Ok(())
}

fn owned_generations(root: &Path, target: &Target) -> Result<Vec<Generation>, String> {
    if !root.exists() {
        return Ok(Vec::new());
    }
    reject_reparse(root)?;
    let mut result = Vec::new();
    for item in fs::read_dir(root).map_err(|e| format!("履歴領域を読めません: {e}"))? {
        let item = item.map_err(|e| format!("履歴項目を読めません: {e}"))?;
        if !item.file_type().map_err(|e| e.to_string())?.is_dir()
            || reject_reparse(&item.path()).is_err()
        {
            continue;
        }
        let manifest_path = item.path().join(MANIFEST);
        let Ok(text) = fs::read(&manifest_path) else {
            continue;
        };
        let Ok(manifest) = serde_json::from_slice::<Manifest>(&text) else {
            continue;
        };
        if manifest.format != 1 || manifest.target != target.name || manifest.artifact.is_empty() {
            continue;
        }
        let artifact = item.path().join(&manifest.artifact);
        if artifact.parent() != Some(item.path().as_path())
            || !artifact.exists()
            || reject_reparse_tree(&artifact).is_err()
        {
            continue;
        }
        let names = fs::read_dir(item.path())
            .map_err(|e| e.to_string())?
            .filter_map(Result::ok)
            .map(|e| e.file_name())
            .collect::<Vec<_>>();
        if names.len() != 2
            || !names.iter().any(|n| n == MANIFEST)
            || !names
                .iter()
                .any(|n| n.to_string_lossy() == manifest.artifact)
        {
            continue;
        }
        result.push(Generation {
            bytes: tree_bytes(&item.path())?,
            dir: item.path(),
            created_nanos: manifest.created_nanos,
        });
    }
    Ok(result)
}

fn remove_owned_generation(generation: &Generation) -> Result<(), String> {
    reject_reparse_tree(&generation.dir)?;
    fs::remove_dir_all(&generation.dir).map_err(|e| {
        format!(
            "古い世代を削除できません ({}): {e}",
            generation.dir.display()
        )
    })
}

fn copy_dir(source: &Path, destination: &Path) -> Result<(), String> {
    fs::create_dir(destination).map_err(|e| format!("履歴ディレクトリを作成できません: {e}"))?;
    for item in fs::read_dir(source)
        .map_err(|e| format!("ディレクトリを読めません ({}): {e}", source.display()))?
    {
        let item = item.map_err(|e| format!("ディレクトリ項目を読めません: {e}"))?;
        let from = item.path();
        reject_reparse(&from)?;
        let to = destination.join(item.file_name());
        if item.file_type().map_err(|e| e.to_string())?.is_dir() {
            copy_dir(&from, &to)?;
        } else {
            fs::copy(&from, &to)
                .map_err(|e| format!("履歴ファイルをコピーできません ({}): {e}", from.display()))?;
            let times = crate::winfs::FileTimes::from_metadata(
                &fs::metadata(&from).map_err(|e| e.to_string())?,
            );
            crate::winfs::set_times(&to, &times).map_err(|e| e.to_string())?;
        }
    }
    let times =
        crate::winfs::FileTimes::from_metadata(&fs::metadata(source).map_err(|e| e.to_string())?);
    crate::winfs::set_times(destination, &times).map_err(|e| e.to_string())
}

fn tree_bytes(path: &Path) -> Result<u64, String> {
    reject_reparse(path)?;
    if path.is_file() {
        return fs::metadata(path)
            .map(|m| m.len())
            .map_err(|e| e.to_string());
    }
    let mut total: u64 = 0;
    for item in fs::read_dir(path).map_err(|e| e.to_string())? {
        total = total.saturating_add(tree_bytes(&item.map_err(|e| e.to_string())?.path())?);
    }
    Ok(total)
}

fn reject_reparse_tree(path: &Path) -> Result<(), String> {
    reject_reparse(path)?;
    if path.is_dir() {
        for item in fs::read_dir(path).map_err(|e| e.to_string())? {
            reject_reparse_tree(&item.map_err(|e| e.to_string())?.path())?;
        }
    }
    Ok(())
}

fn reject_reparse(path: &Path) -> Result<(), String> {
    use std::os::windows::fs::MetadataExt;
    let md = fs::symlink_metadata(path)
        .map_err(|e| format!("項目を確認できません ({}): {e}", path.display()))?;
    if md.file_type().is_symlink() || md.file_attributes() & 0x400 != 0 {
        Err(format!("リパースポイントは扱えません: {}", path.display()))
    } else {
        Ok(())
    }
}

fn now_nanos() -> i128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_nanos() as i128
}

#[cfg(test)]
mod tests {
    use super::*;
    fn target() -> Target {
        Target {
            name: "履歴テスト".into(),
            history_count: 2,
            ..Default::default()
        }
    }
    #[test]
    fn preserves_and_prunes_old_generations() {
        let base =
            std::env::temp_dir().join(format!("autobackup_generations_{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        let current = base.join("data.7z");
        for value in [&b"one"[..], &b"two"[..], &b"three"[..]] {
            fs::write(&current, value).unwrap();
            preserve(&current, &target()).unwrap();
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        prune(&current, &target()).unwrap();
        assert_eq!(
            owned_generations(&history_root(&current, &target()).unwrap(), &target())
                .unwrap()
                .len(),
            2
        );
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn disabled_history_does_not_create_a_directory() {
        let base = std::env::temp_dir().join(format!(
            "autobackup_history_disabled_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        let current = base.join("data.7z");
        fs::write(&current, b"x").unwrap();
        preserve(
            &current,
            &Target {
                name: "無効".into(),
                ..Default::default()
            },
        )
        .unwrap();
        assert!(!base.join(HISTORY_DIR).exists());
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn artifacts_have_independent_history_roots() {
        let base = std::env::temp_dir().join(format!(
            "autobackup_history_artifacts_{}",
            std::process::id()
        ));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        let a = base.join("a.7z");
        let b = base.join("b.7z");
        fs::write(&a, b"a").unwrap();
        fs::write(&b, b"b").unwrap();
        preserve(&a, &target()).unwrap();
        preserve(&b, &target()).unwrap();
        assert_ne!(
            history_root(&a, &target()).unwrap(),
            history_root(&b, &target()).unwrap()
        );
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn prune_keeps_latest_and_unknown_generation_contents() {
        let base =
            std::env::temp_dir().join(format!("autobackup_history_guard_{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        let current = base.join("data.7z");
        let mut setting = target();
        setting.history_count = 1;
        for value in [&b"one"[..], &b"two"[..]] {
            fs::write(&current, value).unwrap();
            preserve(&current, &setting).unwrap();
            std::thread::sleep(std::time::Duration::from_millis(2));
        }
        let root = history_root(&current, &setting).unwrap();
        let old = fs::read_dir(&root)
            .unwrap()
            .filter_map(Result::ok)
            .min_by_key(|e| e.file_name())
            .unwrap()
            .path();
        fs::write(old.join("user-note.txt"), b"keep").unwrap();
        prune(&current, &setting).unwrap();
        assert!(old.exists(), "不明項目を持つ世代は削除しない");
        assert!(
            fs::read_dir(&root).unwrap().count() >= 2,
            "最新世代を必ず残す"
        );
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn prune_applies_days_and_size_limits_without_deleting_latest() {
        let base =
            std::env::temp_dir().join(format!("autobackup_history_limits_{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(&base).unwrap();
        let current = base.join("data.7z");
        let mut setting = target();
        setting.history_count = 0;
        setting.history_days = 1;
        setting.history_max_bytes = 1;
        fs::write(&current, b"older data").unwrap();
        preserve(&current, &setting).unwrap();
        let root = history_root(&current, &setting).unwrap();
        let old = fs::read_dir(&root).unwrap().next().unwrap().unwrap().path();
        let mut manifest: Manifest =
            serde_json::from_slice(&fs::read(old.join(MANIFEST)).unwrap()).unwrap();
        manifest.created_nanos = now_nanos() - 2 * 86_400_000_000_000i128;
        fs::write(old.join(MANIFEST), serde_json::to_vec(&manifest).unwrap()).unwrap();
        fs::write(&current, b"newer data").unwrap();
        preserve(&current, &setting).unwrap();
        prune(&current, &setting).unwrap();
        assert_eq!(owned_generations(&root, &setting).unwrap().len(), 1);
        let _ = fs::remove_dir_all(&base);
    }
}
