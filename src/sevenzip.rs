//! `7z.exe` の探索と実行（FR-80〜83）。
//!
//! 自動ダウンロードは意図的に行わない。深夜バッチが外部通信に依存すると、
//! プロキシ・URL 変更・署名検証の欠如といった問題をまとめて抱え込むため。

use std::io::Read;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::Arc;
use std::time::Duration;

use std::os::windows::process::CommandExt;

/// 子プロセスのコンソールウィンドウを出さない（GUI から実行したときのちらつき防止）。
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

pub struct NotFound {
    pub searched: Vec<PathBuf>,
}

impl NotFound {
    pub fn message(&self) -> String {
        let list = self
            .searched
            .iter()
            .map(|p| format!("  - {}", p.display()))
            .collect::<Vec<_>>()
            .join("\n");
        format!(
            "7z.exe が見つかりません。以下を探索しました:\n{list}\n\
             対処: 7-Zip をインストールするか、7z.exe / 7za.exe を本ツールと同じ\
             ディレクトリに配置するか、config.json の seven_zip_path にパスを指定してください。"
        )
    }
}

/// 探索順: 設定 → exe と同じディレクトリ → Program Files → PATH。
pub fn find(configured: &str, exe_dir: &Path) -> Result<PathBuf, NotFound> {
    let mut searched = Vec::new();

    if !configured.trim().is_empty() {
        let p = crate::paths::resolve(exe_dir, configured.trim());
        if p.is_file() {
            return Ok(p);
        }
        searched.push(p);
    }

    for name in ["7z.exe", "7za.exe"] {
        let p = exe_dir.join(name);
        if p.is_file() {
            return Ok(p);
        }
        searched.push(p);
    }

    for base in [r"C:\Program Files\7-Zip", r"C:\Program Files (x86)\7-Zip"] {
        let p = Path::new(base).join("7z.exe");
        if p.is_file() {
            return Ok(p);
        }
        searched.push(p);
    }

    if let Some(path_var) = std::env::var_os("PATH") {
        for dir in std::env::split_paths(&path_var) {
            let p = dir.join("7z.exe");
            if p.is_file() {
                return Ok(p);
            }
        }
    }
    searched.push(PathBuf::from("PATH 上の 7z.exe"));

    Err(NotFound { searched })
}

/// 検出したバージョン文字列（GUI 表示用）。取得できなければ `None`。
pub fn version(seven: &Path) -> Option<String> {
    let out = Command::new(seven)
        .arg("i")
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .ok()?;
    let text = String::from_utf8_lossy(&out.stdout);
    text.lines()
        .find(|l| l.contains("7-Zip"))
        .map(|l| l.trim().to_string())
}

fn base_args(level: u8, password: Option<&str>) -> Vec<String> {
    let mut args = vec![
        "-t7z".to_string(),
        format!("-mx={}", level.min(9)),
        // アーカイブ内エントリの作成日時・アクセス日時も保存する（FR-24）
        "-mtc=on".to_string(),
        "-mta=on".to_string(),
        "-mmt=on".to_string(),
        // 書き込み中に開かれているファイルも共有読み取りで取り込む
        "-ssw".to_string(),
        "-y".to_string(),
        "-bso0".to_string(),
        "-bsp0".to_string(),
    ];
    if let Some(pw) = password {
        args.push(format!("-p{pw}"));
        // ファイル名まで暗号化する
        args.push("-mhe=on".to_string());
    }
    args
}

/// 除外パターンを 7z のスイッチへ変換する。
///
/// 名前だけのパターンは再帰的な `-xr!`、パス形式のパターンはサブフォルダ起点の `-x!` にする。
fn exclude_args(sub: &str, excludes: &[String]) -> Vec<String> {
    excludes
        .iter()
        .map(|p| p.trim())
        .filter(|p| !p.is_empty())
        .map(|p| {
            let win = p.replace('/', "\\");
            if win.contains('\\') {
                format!("-x!{sub}\\{win}")
            } else {
                format!("-xr!{win}")
            }
        })
        .collect()
}

/// `source_dir` を作業ディレクトリとして `sub` を丸ごと圧縮する。
/// これによりアーカイブ内のトップレベルが `sub` になり、展開すれば元の構造に戻る。
#[allow(dead_code)] // 既存の呼出し互換用。実行経路は中断可能版を使用する。
pub fn create_archive(
    seven: &Path,
    source_dir: &Path,
    sub: &str,
    out: &Path,
    level: u8,
    password: Option<&str>,
    excludes: &[String],
) -> Result<(), String> {
    let cancel = AtomicBool::new(false);
    create_archive_cancellable(
        seven, source_dir, sub, out, level, password, excludes, &cancel,
    )
}

/// `7z a` を実行する。中断要求を受けたら子プロセスを終了させ、終了を回収する。
pub fn create_archive_cancellable(
    seven: &Path,
    source_dir: &Path,
    sub: &str,
    out: &Path,
    level: u8,
    password: Option<&str>,
    excludes: &[String],
    cancel: &AtomicBool,
) -> Result<(), String> {
    create_archive_observed(
        seven, source_dir, sub, out, level, password, excludes, cancel, None,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn create_archive_observed(
    seven: &Path,
    source_dir: &Path,
    sub: &str,
    out: &Path,
    level: u8,
    password: Option<&str>,
    excludes: &[String],
    cancel: &AtomicBool,
    progress: Option<&dyn Fn(u8)>,
) -> Result<(), String> {
    let mut cmd = Command::new(seven);
    cmd.current_dir(source_dir)
        .arg("a")
        .args(
            base_args(level, password)
                .into_iter()
                .filter(|arg| !arg.starts_with("-bsp")),
        )
        .args(exclude_args(sub, excludes))
        .arg(if progress.is_some() { "-bsp1" } else { "-bsp0" })
        .arg("--")
        .arg(out)
        .arg(sub)
        .creation_flags(CREATE_NO_WINDOW);

    run_cancellable(cmd, "圧縮", password, cancel, progress)
}

#[allow(dead_code)] // 既存の呼出し互換用。
pub fn test_archive(seven: &Path, archive: &Path, password: Option<&str>) -> Result<(), String> {
    let cancel = AtomicBool::new(false);
    test_archive_cancellable(seven, archive, password, &cancel)
}

/// `7z t` を実行する。既存 API と異なり、実行中の中断要求に応答する。
pub fn test_archive_cancellable(
    seven: &Path,
    archive: &Path,
    password: Option<&str>,
    cancel: &AtomicBool,
) -> Result<(), String> {
    let mut cmd = Command::new(seven);
    cmd.arg("t").arg("-y").arg("-bso0").arg("-bsp0");
    if let Some(pw) = password {
        cmd.arg(format!("-p{pw}"));
    }
    cmd.arg("--").arg(archive).creation_flags(CREATE_NO_WINDOW);

    run_cancellable(cmd, "アーカイブ検証", password, cancel, None)
}

fn run_cancellable(
    mut cmd: Command,
    what: &str,
    password: Option<&str>,
    cancel: &AtomicBool,
    progress: Option<&dyn Fn(u8)>,
) -> Result<(), String> {
    cmd.stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = cmd
        .spawn()
        .map_err(|e| format!("{what}のため 7z.exe を起動できません: {e}"))?;
    // 出力を並行して回収する。7z が大量のエラーを出してもパイプが満杯にならない。
    let stdout = child.stdout.take().expect("stdout をパイプへ設定済み");
    let stderr = child.stderr.take().expect("stderr をパイプへ設定済み");
    let percentage = Arc::new(AtomicU8::new(255));
    let reader_percentage = percentage.clone();
    let out_reader = std::thread::spawn(move || read_progress(stdout, &reader_percentage));
    let err_reader = std::thread::spawn(move || read_all(stderr));

    let mut interrupted = false;
    let mut last_percent = 255;
    let mut last_report = std::time::Instant::now() - Duration::from_secs(1);
    let status = loop {
        let value = percentage.load(Ordering::Relaxed);
        if value <= 100 && value != last_percent && last_report.elapsed() >= Duration::from_secs(1)
        {
            if let Some(report) = progress {
                report(value);
            }
            last_percent = value;
            last_report = std::time::Instant::now();
        }
        if cancel.load(Ordering::Relaxed) {
            interrupted = true;
            let _ = child.kill();
            break child
                .wait()
                .map_err(|e| format!("中断した 7z.exe の終了待機に失敗しました: {e}"))?;
        }
        if let Some(status) = child
            .try_wait()
            .map_err(|e| format!("{what}中の 7z.exe 状態確認に失敗しました: {e}"))?
        {
            break status;
        }
        std::thread::sleep(Duration::from_millis(50));
    };
    let stdout = out_reader.join().unwrap_or_default();
    let stderr = err_reader.join().unwrap_or_default();

    if interrupted {
        return Err(format!("{what}を中断しました。"));
    }
    if status.success() {
        if let Some(report) = progress {
            report(100);
        }
        return Ok(());
    }

    // 終了コード 1 は「警告」だが、読めなかったファイルがある状態を意味するため
    // 成功として扱わない（FR-60）。
    let code = status.code().unwrap_or(-1);
    let mut detail = String::new();
    for stream in [&stdout, &stderr] {
        let text = String::from_utf8_lossy(stream);
        for line in text.lines().filter(|l| !l.trim().is_empty()).take(20) {
            detail.push_str("\n    ");
            detail.push_str(&redact(line.trim_end(), password));
        }
    }
    Err(format!(
        "{what}に失敗しました (7z 終了コード {code}{}){detail}",
        describe_code(code)
    ))
}

fn read_all(mut stream: impl Read) -> Vec<u8> {
    let mut bytes = Vec::new();
    let _ = stream.read_to_end(&mut bytes);
    bytes
}

fn progress_percent(bytes: &[u8]) -> Option<u8> {
    let text = std::str::from_utf8(bytes).ok()?.trim();
    if text.is_empty() || !text.bytes().all(|b| b.is_ascii_digit()) {
        return None;
    }
    text.parse::<u8>().ok().filter(|v| *v <= 100)
}

fn read_progress(mut stream: impl Read, percentage: &AtomicU8) -> Vec<u8> {
    let mut output = Vec::new();
    let mut segment = Vec::new();
    let mut chunk = [0u8; 4096];
    loop {
        let n = match stream.read(&mut chunk) {
            Ok(0) | Err(_) => break,
            Ok(n) => n,
        };
        let remaining = 65536usize.saturating_sub(output.len());
        output.extend_from_slice(&chunk[..n.min(remaining)]);
        for b in &chunk[..n] {
            if [b'\r', b'\n', 8].contains(b) {
                segment.clear();
            } else if *b == b'%' {
                if let Some(value) = progress_percent(&segment) {
                    percentage.store(value, Ordering::Relaxed);
                }
                segment.push(*b);
            } else if segment.len() < 128 {
                segment.push(*b);
            }
        }
    }
    output
}

fn redact(text: &str, password: Option<&str>) -> String {
    match password.filter(|p| !p.is_empty()) {
        Some(pw) => text.replace(pw, "[非表示]"),
        None => text.to_string(),
    }
}

fn describe_code(code: i32) -> String {
    let s = match code {
        1 => ": 警告。読み取れなかったファイルがあります",
        2 => ": 致命的エラー",
        7 => ": コマンドライン誤り",
        8 => ": メモリ不足",
        255 => ": 中断",
        _ => "",
    };
    s.to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn progress_percent_ignores_names_and_reads_console_updates() {
        assert_eq!(progress_percent(b" 53"), Some(53));
        assert_eq!(progress_percent(b"file53"), None);
        assert_eq!(progress_percent(b"101"), None);
        let value = AtomicU8::new(255);
        let data = b" 0%\r 53% 12 - file51%\x08 100%\n";
        let output = read_progress(std::io::Cursor::new(data), &value);
        assert_eq!(output, data);
        assert_eq!(value.load(Ordering::Relaxed), 100);
    }

    #[test]
    fn exclude_switches() {
        let ex = vec![
            "node_modules".to_string(),
            "*.tmp".to_string(),
            "build/out".to_string(),
        ];
        let args = exclude_args("ProjectA", &ex);
        assert_eq!(args[0], "-xr!node_modules");
        assert_eq!(args[1], "-xr!*.tmp");
        assert_eq!(args[2], r"-x!ProjectA\build\out");
    }

    #[test]
    fn password_adds_header_encryption() {
        let args = base_args(5, Some("secret"));
        assert!(args.contains(&"-p secret".replace(' ', "")));
        assert!(args.contains(&"-mhe=on".to_string()));
    }

    #[test]
    fn level_is_clamped() {
        let args = base_args(99, None);
        assert!(args.contains(&"-mx=9".to_string()));
    }

    #[test]
    fn not_found_lists_searched_paths() {
        let nf = NotFound {
            searched: vec![PathBuf::from(r"C:\a\7z.exe")],
        };
        assert!(nf.message().contains(r"C:\a\7z.exe"));
    }
}
