//! Git境界を検出する。Gitコマンドやコミット履歴には依存しない。
use std::path::Path;
use std::sync::atomic::{AtomicBool, Ordering};

use crate::globmatch::Patterns;

fn has_git(path: &Path) -> Result<bool, String> {
    match std::fs::symlink_metadata(path.join(".git")) {
        Ok(_) => Ok(true),
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(false),
        Err(e) => Err(format!("{} のGit境界を確認できません: {e}", path.display())),
    }
}

pub fn discover(
    source: &Path,
    tops: &[String],
    excludes: &[String],
    owner_exclude: bool,
    cancel: &AtomicBool,
    progress: &dyn Fn(&str),
) -> Result<Vec<String>, String> {
    let mut units = if has_git(source)? {
        vec![".".to_string()]
    } else {
        tops.to_vec()
    };
    for top in tops {
        if top.eq_ignore_ascii_case(".git") {
            continue;
        }
        progress(&format!("Git管理単位を探索中: {top}"));
        let mut last_progress = std::time::Instant::now();
        let pats = Patterns::new(excludes);
        let mut walk = walkdir::WalkDir::new(source.join(top))
            .follow_links(false)
            .sort_by_file_name()
            .into_iter();
        while let Some(entry) = walk.next() {
            if cancel.load(Ordering::Relaxed) {
                return Err("Git管理単位の探索を中断しました。".into());
            }
            let entry = entry.map_err(|e| format!("Git管理単位を探索できません: {e}"))?;
            if last_progress.elapsed().as_millis() >= 1000 {
                progress(&format!(
                    "Git管理単位を探索中: {top} / {} 単位",
                    units.len()
                ));
                last_progress = std::time::Instant::now();
            }
            // 一覧で見つかったマーカーを使い、ディレクトリごとのネットワーク照会を避ける。
            if entry
                .file_name()
                .to_string_lossy()
                .eq_ignore_ascii_case(".git")
            {
                if let Some(parent) = entry.path().parent() {
                    let rel = parent
                        .strip_prefix(source)
                        .unwrap()
                        .to_string_lossy()
                        .replace('\\', "/");
                    if !units.contains(&rel) {
                        units.push(rel);
                    }
                }
                if entry.file_type().is_dir() {
                    walk.skip_current_dir();
                }
                continue;
            }
            if !entry.file_type().is_dir() || entry.file_type().is_symlink() {
                continue;
            }
            let relative = entry
                .path()
                .strip_prefix(source.join(top))
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/");
            let name = entry.file_name().to_string_lossy();
            if (!relative.is_empty() && pats.matches(&relative, &name))
                || name == ".git"
                || crate::owner::excluded(entry.path(), owner_exclude)?
            {
                walk.skip_current_dir();
                continue;
            }
        }
    }
    units.sort();
    units.dedup();
    Ok(units)
}

pub fn children(unit: &str, units: &[String]) -> Vec<String> {
    let prefix = format!("{unit}/");
    units
        .iter()
        .filter_map(|other| {
            if unit == "." {
                (other != ".").then(|| other.clone())
            } else {
                other.strip_prefix(&prefix).map(str::to_string)
            }
        })
        .collect()
}

pub fn name(unit: &str) -> String {
    // 全単位に同じ形式を使い、階層・同名・予約名の衝突を避ける。
    let leaf = unit.rsplit('/').next().unwrap_or(unit);
    format!(
        "{}--{}",
        if unit == "." {
            "source".into()
        } else {
            crate::paths::sanitize_file_name(leaf)
        },
        crate::scan::hash_hex(&[unit])
    )
}
