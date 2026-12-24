//! 実行ファイル基準のパス解決とパス比較。
//!
//! タスクスケジューラから起動されるとカレントディレクトリは `C:\Windows\System32` に
//! なるため、設定内の相対パスは必ず exe のディレクトリを基準に解決する（FR-10）。

use std::path::{Path, PathBuf};

#[link(name = "kernel32")]
extern "system" {
    fn GetCurrentPackageFullName(length: *mut u32, name: *mut u16) -> i32;
}

pub fn is_packaged() -> bool {
    let mut length = 0;
    unsafe { GetCurrentPackageFullName(&mut length, std::ptr::null_mut()) == 122 }
}

/// MSIXのインストール先は読み取り専用。既存運用と同じユーザーデータを使う。
pub fn data_dir() -> PathBuf {
    data_dir_for(
        is_packaged(),
        &exe_dir(),
        std::env::var_os("LOCALAPPDATA")
            .map(PathBuf::from)
            .as_deref(),
    )
}

fn data_dir_for(packaged: bool, executable_dir: &Path, local: Option<&Path>) -> PathBuf {
    if packaged {
        if let Some(local) = local {
            return local.join("AutoBackup");
        }
    }
    executable_dir.to_path_buf()
}

/// パッケージ更新で変わらないエイリアスをスケジュール実行にも利用する。
pub fn launch_executable() -> PathBuf {
    if is_packaged() {
        if let Some(local) = std::env::var_os("LOCALAPPDATA") {
            return PathBuf::from(local).join("Microsoft/WindowsApps/autobackup.exe");
        }
    }
    std::env::current_exe().unwrap_or_else(|_| exe_dir().join("autobackup.exe"))
}

/// 実行ファイルの置かれているディレクトリ。取得できない場合はカレントを返す。
pub fn exe_dir() -> PathBuf {
    std::env::current_exe()
        .ok()
        .and_then(|p| p.parent().map(Path::to_path_buf))
        .unwrap_or_else(|| PathBuf::from("."))
}

/// `p` が絶対パスならそのまま、相対パスなら `base` からの相対として解決する。
pub fn resolve(base: &Path, p: &str) -> PathBuf {
    let p = Path::new(p);
    if p.is_absolute() {
        p.to_path_buf()
    } else {
        base.join(p)
    }
}

/// パス比較用の正規化。区切りを `/` に統一し、末尾の区切りを落とし、小文字化する。
pub fn norm_key(p: &Path) -> String {
    // 未作成の宛先も比較できるよう、存在する親まで実体を解決する。
    let mut ancestor = p;
    let mut suffix = Vec::new();
    let resolved = loop {
        if let Ok(mut resolved) = std::fs::canonicalize(ancestor) {
            for part in suffix.iter().rev() {
                resolved.push(part);
            }
            break resolved;
        }
        match (ancestor.file_name(), ancestor.parent()) {
            (Some(name), Some(parent)) => {
                suffix.push(name.to_os_string());
                ancestor = parent;
            }
            _ => break p.to_path_buf(),
        }
    };
    let mut normalized = PathBuf::new();
    for component in resolved.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                normalized.pop();
            }
            part => normalized.push(part.as_os_str()),
        }
    }
    let s = normalized.to_string_lossy().replace('\\', "/");
    let s = s
        .strip_prefix("//?/UNC/")
        .map(|s| format!("//{s}"))
        .unwrap_or_else(|| s.strip_prefix("//?/").unwrap_or(&s).to_string());
    let s = s.trim_end_matches('/');
    s.to_lowercase()
}

/// `child` が `parent` と同一、またはその配下にあるか。
///
/// 単純な接頭辞一致だと `C:\a` と `C:\ab` を誤判定するため、区切り境界まで確認する。
pub fn is_within(parent: &Path, child: &Path) -> bool {
    let a = norm_key(parent);
    let b = norm_key(child);
    if a.is_empty() || b.is_empty() {
        return false;
    }
    if a == b {
        return true;
    }
    b.starts_with(&a) && b.as_bytes().get(a.len()) == Some(&b'/')
}

/// ファイル名として使えない文字を `_` に置き換える（一時ファイル名の生成用）。
pub fn sanitize_file_name(s: &str) -> String {
    s.chars()
        .map(|c| match c {
            '<' | '>' | ':' | '"' | '/' | '\\' | '|' | '?' | '*' => '_',
            c if (c as u32) < 0x20 => '_',
            c => c,
        })
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn packaged_data_uses_existing_user_directory() {
        let exe = Path::new(r"C:\Program Files\WindowsApps\AutoBackup\");
        let local = Path::new(r"C:\Users\test\AppData\Local");
        assert_eq!(
            data_dir_for(true, exe, Some(local)),
            local.join("AutoBackup")
        );
        assert_eq!(data_dir_for(false, exe, Some(local)), exe);
    }

    #[test]
    fn within_requires_separator_boundary() {
        assert!(is_within(Path::new(r"C:\a"), Path::new(r"C:\a\b")));
        assert!(is_within(Path::new(r"C:\a"), Path::new(r"C:\A\B\c.txt")));
        assert!(is_within(Path::new(r"C:\a"), Path::new(r"C:\a")));
        assert!(!is_within(Path::new(r"C:\a"), Path::new(r"C:\ab")));
        assert!(!is_within(Path::new(r"C:\a\b"), Path::new(r"C:\a")));
    }

    #[test]
    fn trailing_separator_is_ignored() {
        assert!(is_within(Path::new(r"C:\a\"), Path::new(r"C:\a\b")));
    }

    #[test]
    fn resolve_keeps_absolute() {
        let base = Path::new(r"C:\tool");
        assert_eq!(
            resolve(base, r"C:\other\x.json"),
            PathBuf::from(r"C:\other\x.json")
        );
        assert_eq!(resolve(base, "logs"), PathBuf::from(r"C:\tool\logs"));
    }

    #[test]
    fn sanitize_replaces_invalid() {
        assert_eq!(sanitize_file_name(r"a/b:c*d"), "a_b_c_d");
    }

    #[test]
    fn dot_segments_cannot_hide_overlap() {
        assert!(is_within(
            Path::new(r"C:\data"),
            Path::new(r"C:\data\other\..\backup")
        ));
        assert!(!is_within(
            Path::new(r"C:\data"),
            Path::new(r"C:\data\..\elsewhere")
        ));
    }
}
