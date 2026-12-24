//! 復元処理。既存のデータへ上書きせず、検査済みの空ディレクトリだけへ書き出す。

use std::fs;
use std::io::Read;
use std::path::{Component, Path};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use sha2::{Digest, Sha256};
use std::os::windows::process::CommandExt;

use crate::paths;

const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// `source` を空の `destination` へ復元し、結果の説明を返す。
pub fn restore(
    source: &Path,
    destination: &Path,
    seven: Option<&Path>,
    password: Option<&str>,
    cancel: &AtomicBool,
) -> Result<String, String> {
    validate_destination(source, destination)?;
    reject_reparse_tree(source)?;
    let parent = destination
        .parent()
        .ok_or_else(|| "復元先の親ディレクトリを取得できません。".to_string())?;
    let temp = parent.join(format!(".autobackup-restore-{}", std::process::id()));
    if temp.exists() {
        return Err(format!("復元用一時領域が既にあります: {}", temp.display()));
    }
    fs::create_dir(&temp).map_err(|e| format!("復元用一時領域を作成できません: {e}"))?;
    if source.is_dir() {
        let result = copy_contents(source, &temp, cancel)
            .and_then(|_| verify_tree_cancellable(source, &temp, cancel))
            .and_then(|_| publish_temp(&temp, destination));
        if result.is_err() {
            let _ = fs::remove_dir_all(&temp);
        }
        result?;
        return Ok(format!("フォルダを復元しました: {}", destination.display()));
    }
    if !source.is_file()
        || !source
            .extension()
            .is_some_and(|e| e.eq_ignore_ascii_case("7z"))
    {
        let _ = fs::remove_dir(&temp);
        return Err("復元元はディレクトリまたは .7z ファイルである必要があります。".to_string());
    }
    let seven = match seven {
        Some(value) => value,
        None => {
            let _ = fs::remove_dir(&temp);
            return Err("7z 形式の復元には 7z.exe が必要です。".to_string());
        }
    };
    let entries = match list_entries(seven, source, password, cancel) {
        Ok(value) => value,
        Err(e) => {
            let _ = fs::remove_dir(&temp);
            return Err(e);
        }
    };
    for entry in &entries {
        if let Err(e) = validate_archive_entry(entry) {
            let _ = fs::remove_dir(&temp);
            return Err(e);
        }
    }
    let extract = extract(seven, source, &temp, password, cancel);
    if let Err(e) = extract {
        let _ = fs::remove_dir_all(&temp);
        return Err(e);
    }
    if let Err(e) = reject_reparse_tree(&temp) {
        let _ = fs::remove_dir_all(&temp);
        return Err(e);
    }
    let move_result = publish_temp(&temp, destination);
    if move_result.is_err() {
        let _ = fs::remove_dir_all(&temp);
    }
    move_result?;
    Ok(format!(
        "アーカイブを復元しました: {}",
        destination.display()
    ))
}

fn validate_destination(source: &Path, destination: &Path) -> Result<(), String> {
    if !destination.is_dir() {
        return Err("復元先は事前に作成した空のディレクトリである必要があります。".to_string());
    }
    reject_reparse(destination)?;
    if fs::read_dir(destination)
        .map_err(|e| e.to_string())?
        .next()
        .is_some()
    {
        return Err("復元先ディレクトリは空である必要があります。".to_string());
    }
    let src = source
        .canonicalize()
        .map_err(|e| format!("復元元を確認できません: {e}"))?;
    let dst = destination
        .canonicalize()
        .map_err(|e| format!("復元先を確認できません: {e}"))?;
    if paths::is_within(&src, &dst) || paths::is_within(&dst, &src) {
        return Err("復元元と復元先は同一または包含関係にできません。".to_string());
    }
    Ok(())
}

fn list_entries(
    seven: &Path,
    archive: &Path,
    password: Option<&str>,
    cancel: &AtomicBool,
) -> Result<Vec<String>, String> {
    let mut cmd = Command::new(seven);
    // 一覧は stdout が必要なので `-bso0`（標準出力の無効化）を指定しない。
    cmd.arg("l")
        .arg("-slt")
        .arg("-sccUTF-8")
        .arg("-y")
        .arg("-bsp0");
    if let Some(pw) = password {
        cmd.arg(format!("-p{pw}"));
    }
    cmd.arg("--").arg(archive).creation_flags(CREATE_NO_WINDOW);
    let output = run(cmd, "アーカイブ一覧の検査", password, cancel)?;
    let listing = String::from_utf8_lossy(&output);
    if listing.lines().any(|line| {
        let value = line.trim_start().to_ascii_lowercase();
        value.starts_with("symbolic link =")
            || value.starts_with("hard link =")
            || value.starts_with("reparse")
            || (value.starts_with("attributes =") && value.contains("reparse"))
    }) {
        return Err("リンクまたはリパースポイントを含むアーカイブは復元できません。".to_string());
    }
    let mut after_separator = false;
    let mut entries = Vec::new();
    for line in listing.lines() {
        if line.starts_with("----------") {
            after_separator = true;
            continue;
        }
        if after_separator {
            if let Some(path) = line.strip_prefix("Path = ") {
                entries.push(path.to_string());
            }
        }
    }
    if entries.is_empty() {
        return Err("アーカイブに復元可能な項目がありません。".to_string());
    }
    Ok(entries)
}

fn validate_archive_entry(name: &str) -> Result<(), String> {
    let path = Path::new(name);
    if name.is_empty()
        || path.is_absolute()
        || name.starts_with('/')
        || name.starts_with('\\')
        || name.contains(':')
    {
        return Err(format!("危険なアーカイブ内パスを拒否しました: {name}"));
    }
    for component in path.components() {
        if !matches!(component, Component::Normal(_)) {
            return Err(format!("危険なアーカイブ内パスを拒否しました: {name}"));
        }
    }
    for component in name.replace('\\', "/").split('/') {
        let stem = component
            .split('.')
            .next()
            .unwrap_or_default()
            .to_ascii_uppercase();
        if component.is_empty()
            || component.ends_with([' ', '.'])
            || component.chars().any(|c| c.is_control())
            || matches!(
                stem.as_str(),
                "CON"
                    | "PRN"
                    | "AUX"
                    | "NUL"
                    | "COM1"
                    | "COM2"
                    | "COM3"
                    | "COM4"
                    | "COM5"
                    | "COM6"
                    | "COM7"
                    | "COM8"
                    | "COM9"
                    | "LPT1"
                    | "LPT2"
                    | "LPT3"
                    | "LPT4"
                    | "LPT5"
                    | "LPT6"
                    | "LPT7"
                    | "LPT8"
                    | "LPT9"
            )
        {
            return Err(format!(
                "Windows で危険なアーカイブ内名を拒否しました: {name}"
            ));
        }
    }
    Ok(())
}

fn extract(
    seven: &Path,
    archive: &Path,
    temp: &Path,
    password: Option<&str>,
    cancel: &AtomicBool,
) -> Result<(), String> {
    let mut cmd = Command::new(seven);
    cmd.arg("x")
        .arg("-sccUTF-8")
        .arg("-y")
        .arg("-bso0")
        .arg("-bsp0");
    if let Some(pw) = password {
        cmd.arg(format!("-p{pw}"));
    }
    cmd.arg(format!("-o{}", temp.display()))
        .arg("--")
        .arg(archive)
        .creation_flags(CREATE_NO_WINDOW);
    run(cmd, "アーカイブの展開", password, cancel).map(|_| ())
}

fn run(
    mut cmd: Command,
    what: &str,
    password: Option<&str>,
    cancel: &AtomicBool,
) -> Result<Vec<u8>, String> {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("{what}のため 7z.exe を起動できません: {e}"))?;
    let stdout = child.stdout.take().unwrap();
    let stderr = child.stderr.take().unwrap();
    let out = std::thread::spawn(move || read_all(stdout));
    let err = std::thread::spawn(move || read_all(stderr));
    let mut interrupted = false;
    let status = loop {
        if cancel.load(Ordering::Relaxed) {
            interrupted = true;
            let _ = child.kill();
            break child.wait().map_err(|e| e.to_string())?;
        }
        if let Some(status) = child.try_wait().map_err(|e| e.to_string())? {
            break status;
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    let stdout = out.join().unwrap_or_default();
    let stderr = err.join().unwrap_or_default();
    if interrupted {
        return Err(format!("{what}を中断しました。"));
    }
    if status.success() {
        return Ok(stdout);
    }
    let detail = String::from_utf8_lossy(&stderr)
        .lines()
        .filter(|l| !l.trim().is_empty())
        .take(10)
        .map(|l| redact(l, password))
        .collect::<Vec<_>>()
        .join("\n    ");
    Err(format!(
        "{what}に失敗しました (7z 終了コード {}){}",
        status.code().unwrap_or(-1),
        if detail.is_empty() {
            String::new()
        } else {
            format!("\n    {detail}")
        }
    ))
}

fn read_all(mut reader: impl Read) -> Vec<u8> {
    let mut bytes = Vec::new();
    let _ = reader.read_to_end(&mut bytes);
    bytes
}
fn redact(line: &str, password: Option<&str>) -> String {
    password
        .filter(|p| !p.is_empty())
        .map_or_else(|| line.to_string(), |p| line.replace(p, "[非表示]"))
}

fn copy_contents(source: &Path, dest: &Path, cancel: &AtomicBool) -> Result<(), String> {
    for item in fs::read_dir(source).map_err(|e| e.to_string())? {
        if cancel.load(Ordering::Relaxed) {
            return Err("復元を中断しました。".to_string());
        }
        let item = item.map_err(|e| e.to_string())?;
        let from = item.path();
        reject_reparse(&from)?;
        let to = dest.join(item.file_name());
        if item.file_type().map_err(|e| e.to_string())?.is_dir() {
            fs::create_dir(&to).map_err(|e| e.to_string())?;
            copy_contents(&from, &to, cancel)?;
        } else {
            crate::copymode::copy_file_chunked(&from, &to, Some(cancel), None)?;
            let times = crate::winfs::FileTimes::from_metadata(
                &fs::metadata(&from).map_err(|e| e.to_string())?,
            );
            crate::winfs::set_times(&to, &times).map_err(|e| e.to_string())?;
        }
    }
    let times =
        crate::winfs::FileTimes::from_metadata(&fs::metadata(source).map_err(|e| e.to_string())?);
    crate::winfs::set_times(dest, &times).map_err(|e| e.to_string())?;
    Ok(())
}

fn verify_tree_cancellable(
    source: &Path,
    copied: &Path,
    cancel: &AtomicBool,
) -> Result<(), String> {
    if tree_hash_cancellable(source, Some(cancel))? != tree_hash_cancellable(copied, Some(cancel))?
    {
        return Err("復元後の内容検証に失敗しました。".to_string());
    }
    Ok(())
}

#[cfg(test)]
fn tree_hash(path: &Path) -> Result<Vec<u8>, String> {
    tree_hash_cancellable(path, None)
}

fn tree_hash_cancellable(path: &Path, cancel: Option<&AtomicBool>) -> Result<Vec<u8>, String> {
    let mut digest = Sha256::new();
    hash_path(path, Path::new(""), &mut digest, cancel)?;
    Ok(digest.finalize().to_vec())
}

fn hash_path(
    path: &Path,
    relative: &Path,
    digest: &mut Sha256,
    cancel: Option<&AtomicBool>,
) -> Result<(), String> {
    if cancel.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
        return Err("復元検証を中断しました。".into());
    }
    reject_reparse(path)?;
    if path.is_file() {
        digest.update(b"F");
        digest.update((relative.as_os_str().as_encoded_bytes().len() as u64).to_le_bytes());
        digest.update(relative.as_os_str().as_encoded_bytes());
        digest.update(
            fs::metadata(path)
                .map_err(|e| e.to_string())?
                .len()
                .to_le_bytes(),
        );
        let mut file = fs::File::open(path).map_err(|e| e.to_string())?;
        let mut buffer = [0u8; 65536];
        loop {
            if cancel.is_some_and(|flag| flag.load(Ordering::Relaxed)) {
                return Err("復元検証を中断しました。".into());
            }
            let read = file.read(&mut buffer).map_err(|e| e.to_string())?;
            if read == 0 {
                break;
            }
            digest.update(&buffer[..read]);
        }
    } else {
        digest.update(b"D");
        digest.update((relative.as_os_str().as_encoded_bytes().len() as u64).to_le_bytes());
        digest.update(relative.as_os_str().as_encoded_bytes());
        let mut children = fs::read_dir(path)
            .map_err(|e| e.to_string())?
            .collect::<Result<Vec<_>, _>>()
            .map_err(|e| e.to_string())?;
        children.sort_by_key(|entry| entry.file_name());
        for entry in children {
            let name = entry.file_name();
            hash_path(&entry.path(), &relative.join(name), digest, cancel)?;
        }
    }
    Ok(())
}

fn publish_temp(temp: &Path, dest: &Path) -> Result<(), String> {
    reject_reparse(dest)?;
    if fs::read_dir(dest)
        .map_err(|e| e.to_string())?
        .next()
        .is_some()
    {
        return Err("復元先へ項目が作成されたため中止しました。".to_string());
    }
    fs::remove_dir(dest).map_err(|e| format!("空の復元先を置換できません: {e}"))?;
    fs::rename(temp, dest).map_err(|e| format!("検査済みの復元結果を公開できません: {e}"))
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
    let md = fs::symlink_metadata(path).map_err(|e| e.to_string())?;
    if md.file_type().is_symlink() || md.file_attributes() & 0x400 != 0 {
        Err(format!(
            "リパースポイントは復元で扱えません: {}",
            path.display()
        ))
    } else {
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn rejects_archive_traversal() {
        assert!(validate_archive_entry("../x").is_err());
        assert!(validate_archive_entry(r"C:\\x").is_err());
        assert!(validate_archive_entry("safe/a.txt").is_ok());
    }
    #[test]
    fn refuses_nonempty_destination() {
        let d = std::env::temp_dir().join(format!("autobackup_restore_{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(d.join("source")).unwrap();
        fs::create_dir_all(d.join("dest")).unwrap();
        fs::write(d.join("dest/x"), b"x").unwrap();
        assert!(restore(
            &d.join("source"),
            &d.join("dest"),
            None,
            None,
            &AtomicBool::new(false)
        )
        .is_err());
        let _ = fs::remove_dir_all(&d);
    }

    #[test]
    fn folder_restore_matches_content_and_mtime() {
        let base =
            std::env::temp_dir().join(format!("autobackup_restore_ok_{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        let source = base.join("source");
        let dest = base.join("dest");
        fs::create_dir_all(source.join("nested")).unwrap();
        fs::create_dir_all(&dest).unwrap();
        let file = source.join("nested/data.txt");
        fs::write(&file, b"verified").unwrap();
        let when = crate::winfs::secs_to_systemtime(1_600_000_000);
        crate::winfs::set_times(
            &file,
            &crate::winfs::FileTimes {
                modified: Some(when),
                ..Default::default()
            },
        )
        .unwrap();
        restore(&source, &dest, None, None, &AtomicBool::new(false)).unwrap();
        assert_eq!(tree_hash(&source).unwrap(), tree_hash(&dest).unwrap());
        assert_eq!(
            crate::winfs::systemtime_to_secs(
                fs::metadata(dest.join("nested/data.txt"))
                    .unwrap()
                    .modified()
                    .unwrap()
            ),
            1_600_000_000
        );
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn cancelled_folder_restore_keeps_destination_empty() {
        let base =
            std::env::temp_dir().join(format!("autobackup_restore_cancel_{}", std::process::id()));
        let _ = fs::remove_dir_all(&base);
        fs::create_dir_all(base.join("source")).unwrap();
        fs::create_dir_all(base.join("dest")).unwrap();
        fs::write(base.join("source/data"), b"x").unwrap();
        assert!(restore(
            &base.join("source"),
            &base.join("dest"),
            None,
            None,
            &AtomicBool::new(true)
        )
        .is_err());
        assert!(fs::read_dir(base.join("dest")).unwrap().next().is_none());
        let _ = fs::remove_dir_all(&base);
    }

    #[test]
    fn rejects_windows_unsafe_names() {
        for name in ["x.", "x ", "CON.txt", "LPT1", "safe/ok"] {
            assert_eq!(
                validate_archive_entry(name).is_ok(),
                name == "safe/ok",
                "{name}"
            );
        }
    }
}
