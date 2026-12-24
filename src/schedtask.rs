//! Windows タスクスケジューラ連携（FR-140〜144）。
//!
//! `schtasks /Create /TR` の簡易形式では作業ディレクトリや「実行できなかった場合に
//! すぐ実行する」を指定できないため、XML 定義を渡して登録する。

use std::path::{Path, PathBuf};
use std::process::Command;

use std::os::windows::process::CommandExt;

const CREATE_NO_WINDOW: u32 = 0x0800_0000;
pub const TASK_NAME: &str = "AutoBackup";

/// 登録済みタスクの実体を読み取り、運用時の診断情報を日本語で返す。
///
/// PowerShell に渡すタスク名は固定値だけで構成している。登録・更新・削除は行わない。
pub fn diagnostics() -> Result<String, String> {
    let script = r#"
$ErrorActionPreference = 'Stop'
$utf8 = New-Object System.Text.UTF8Encoding($false)
$OutputEncoding = $utf8
[Console]::OutputEncoding = $utf8
$task = Get-ScheduledTask -TaskName 'AutoBackup' -TaskPath '\' -ErrorAction Stop
$info = Get-ScheduledTaskInfo -TaskName 'AutoBackup' -TaskPath '\' -ErrorAction Stop
$action = @($task.Actions)[0]
$restart = $task.Settings
$triggers = @($task.Triggers) | ForEach-Object {
    [pscustomobject]@{
        Type = $_.CimClass.CimClassName
        StartBoundary = $_.StartBoundary
        Enabled = $_.Enabled
        Repetition = if ($_.Repetition) { $_.Repetition.Interval } else { $null }
    }
}
[pscustomobject]@{
    TaskName = $task.TaskName
    State = [string]$task.State
    Command = $action.Execute
    Arguments = $action.Arguments
    WorkingDirectory = $action.WorkingDirectory
    NextRunTime = $info.NextRunTime
    LastRunTime = $info.LastRunTime
    LastTaskResult = $info.LastTaskResult
    RestartCount = if ($restart.RestartCount -ne $null) { $restart.RestartCount } else { 0 }
    RestartInterval = $restart.RestartInterval
    Triggers = @($triggers)
} | ConvertTo-Json -Depth 8 -Compress
"#;

    let output = Command::new("pwsh.exe")
        .args(["-NoProfile", "-NonInteractive", "-Command", script])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map_err(|e| format!("診断コマンドを起動できません: {e}"))?;
    if !output.status.success() {
        let detail = format!(
            "{}{}",
            String::from_utf8_lossy(&output.stdout),
            String::from_utf8_lossy(&output.stderr)
        );
        return Err(if is_not_registered_error(&detail) {
            format!("タスク「{}」は未登録です。", TASK_NAME)
        } else if is_access_denied_error(&detail) {
            "タスク診断へのアクセスが拒否されました。".to_string()
        } else {
            format!("タスク診断に失敗しました: {}", detail.trim())
        });
    }
    format_diagnostics_json(&String::from_utf8_lossy(&output.stdout))
}

fn is_not_registered_error(detail: &str) -> bool {
    let text = detail.to_ascii_lowercase();
    text.contains("cannot find the task")
        || text.contains("does not exist")
        || text.contains("0x80070002")
        || detail.contains("見つかりません")
        || detail.contains("存在しません")
}

fn is_access_denied_error(detail: &str) -> bool {
    let text = detail.to_ascii_lowercase();
    text.contains("access is denied")
        || text.contains("access denied")
        || text.contains("0x80070005")
        || (detail.contains("アクセス") && detail.contains("拒否"))
}

/// PowerShell の JSON を表示用に整形する純粋関数。GUI なしでもテストできる。
pub(crate) fn format_diagnostics_json(json: &str) -> Result<String, String> {
    let value: serde_json::Value = serde_json::from_str(json.trim())
        .map_err(|e| format!("タスク診断の出力を解析できません: {e}"))?;
    let field = |name: &str| -> String {
        value
            .get(name)
            .map(display_value)
            .unwrap_or_else(|| "未取得".to_string())
    };
    let triggers = value
        .get("Triggers")
        .map(format_triggers)
        .unwrap_or_else(|| "未取得".to_string());
    Ok(format!(
        "タスク「{}」\n状態: {}\n起動先: {}\n引数: {}\n作業ディレクトリ: {}\n次回実行: {}\n最終実行: {}\n最終結果: {}\n再試行: {} 回 / 間隔 {}\nトリガー: {}",
        field("TaskName"),
        field("State"),
        field("Command"),
        field("Arguments"),
        field("WorkingDirectory"),
        field("NextRunTime"),
        field("LastRunTime"),
        field("LastTaskResult"),
        field("RestartCount"),
        field("RestartInterval"),
        triggers
    ))
}

fn display_value(value: &serde_json::Value) -> String {
    match value {
        serde_json::Value::Null => "なし".to_string(),
        serde_json::Value::String(s) if s.is_empty() => "なし".to_string(),
        serde_json::Value::String(s) => s.clone(),
        _ => value.to_string(),
    }
}

fn format_triggers(value: &serde_json::Value) -> String {
    let Some(items) = value.as_array() else {
        return display_value(value);
    };
    if items.is_empty() {
        return "なし".to_string();
    }
    items
        .iter()
        .map(|item| {
            let kind = item
                .get("Type")
                .map(display_value)
                .unwrap_or_else(|| "不明".to_string());
            let start = item
                .get("StartBoundary")
                .map(display_value)
                .unwrap_or_else(|| "未指定".to_string());
            let enabled = item
                .get("Enabled")
                .map(display_value)
                .unwrap_or_else(|| "未取得".to_string());
            let repetition = item
                .get("Repetition")
                .map(display_value)
                .unwrap_or_else(|| "なし".to_string());
            format!("{kind} ({start}, 有効: {enabled}, 繰返し: {repetition})")
        })
        .collect::<Vec<_>>()
        .join(", ")
}

pub fn is_registered() -> bool {
    Command::new("schtasks")
        .args(["/Query", "/TN", TASK_NAME])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map(|o| o.status.success())
        .unwrap_or(false)
}

pub fn install(exe: &Path, time_hhmm: &str) -> Result<(), String> {
    if !crate::config::is_valid_hhmm(time_hhmm) {
        return Err(format!("実行時刻の形式が不正です: {time_hhmm}"));
    }
    let work_dir = if crate::paths::is_packaged() {
        crate::paths::data_dir()
    } else {
        exe.parent()
            .map(Path::to_path_buf)
            .unwrap_or_else(|| PathBuf::from("."))
    };

    let xml = build_xml(exe, &work_dir, &normalize_hhmm(time_hhmm));
    let xml_path = std::env::temp_dir().join(format!("autobackup_task_{}.xml", std::process::id()));
    std::fs::write(&xml_path, to_utf16le_with_bom(&xml))
        .map_err(|e| format!("タスク定義を書き出せません ({}): {e}", xml_path.display()))?;

    let out = Command::new("schtasks")
        .args(["/Create", "/TN", TASK_NAME, "/XML"])
        .arg(&xml_path)
        .arg("/F")
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map_err(|e| format!("schtasks を実行できません: {e}"));

    let _ = std::fs::remove_file(&xml_path);
    let out = out?;

    if out.status.success() {
        Ok(())
    } else {
        Err(format!(
            "タスク登録に失敗しました (終了コード {}): {}{}",
            out.status.code().unwrap_or(-1),
            String::from_utf8_lossy(&out.stdout).trim(),
            String::from_utf8_lossy(&out.stderr).trim()
        ))
    }
}

pub fn uninstall() -> Result<(), String> {
    let out = Command::new("schtasks")
        .args(["/Delete", "/TN", TASK_NAME, "/F"])
        .creation_flags(CREATE_NO_WINDOW)
        .output()
        .map_err(|e| format!("schtasks を実行できません: {e}"))?;
    if out.status.success() {
        Ok(())
    } else {
        Err(format!(
            "タスク削除に失敗しました: {}{}",
            String::from_utf8_lossy(&out.stdout).trim(),
            String::from_utf8_lossy(&out.stderr).trim()
        ))
    }
}

fn build_xml(exe: &Path, work_dir: &Path, time_hhmm: &str) -> String {
    format!(
        r#"<?xml version="1.0" encoding="UTF-16"?>
<Task version="1.2" xmlns="http://schemas.microsoft.com/windows/2004/02/mit/task">
  <RegistrationInfo>
    <Description>サブフォルダ単位の自動バックアップ (AutoBackup)</Description>
  </RegistrationInfo>
  <Triggers>
    <CalendarTrigger>
      <StartBoundary>2020-01-01T{time}:00</StartBoundary>
      <Enabled>true</Enabled>
      <ScheduleByDay>
        <DaysInterval>1</DaysInterval>
      </ScheduleByDay>
    </CalendarTrigger>
  </Triggers>
  <Principals>
    <Principal id="Author">
      <LogonType>InteractiveToken</LogonType>
      <RunLevel>LeastPrivilege</RunLevel>
    </Principal>
  </Principals>
  <Settings>
    <MultipleInstancesPolicy>IgnoreNew</MultipleInstancesPolicy>
    <DisallowStartIfOnBatteries>false</DisallowStartIfOnBatteries>
    <StopIfGoingOnBatteries>false</StopIfGoingOnBatteries>
    <AllowHardTerminate>true</AllowHardTerminate>
    <StartWhenAvailable>true</StartWhenAvailable>
    <RunOnlyIfNetworkAvailable>false</RunOnlyIfNetworkAvailable>
    <AllowStartOnDemand>true</AllowStartOnDemand>
    <Enabled>true</Enabled>
    <Hidden>false</Hidden>
    <WakeToRun>false</WakeToRun>
    <ExecutionTimeLimit>PT0S</ExecutionTimeLimit>
    <Priority>7</Priority>
    <RestartOnFailure>
      <Interval>PT10M</Interval>
      <Count>2</Count>
    </RestartOnFailure>
  </Settings>
  <Actions Context="Author">
    <Exec>
      <Command>{cmd}</Command>
      <Arguments>--run --hide</Arguments>
      <WorkingDirectory>{wd}</WorkingDirectory>
    </Exec>
  </Actions>
</Task>"#,
        time = time_hhmm,
        cmd = xml_escape(&exe.display().to_string()),
        wd = xml_escape(&work_dir.display().to_string()),
    )
}

/// `3:00` のような入力を XML の dateTime が受け付ける `03:00` に揃える。
fn normalize_hhmm(s: &str) -> String {
    let mut it = s.split(':');
    match (
        it.next().and_then(|h| h.parse::<u32>().ok()),
        it.next().and_then(|m| m.parse::<u32>().ok()),
    ) {
        (Some(h), Some(m)) => format!("{h:02}:{m:02}"),
        _ => s.to_string(),
    }
}

fn xml_escape(s: &str) -> String {
    s.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

/// `schtasks /XML` は Unicode (UTF-16) のファイルを要求する。
fn to_utf16le_with_bom(s: &str) -> Vec<u8> {
    let mut bytes = vec![0xFF, 0xFE];
    for unit in s.encode_utf16() {
        bytes.extend_from_slice(&unit.to_le_bytes());
    }
    bytes
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn xml_contains_command_and_working_directory() {
        let xml = build_xml(
            Path::new(r"C:\tool\autobackup.exe"),
            Path::new(r"C:\tool"),
            "03:00",
        );
        assert!(xml.contains(r"<Command>C:\tool\autobackup.exe</Command>"));
        assert!(xml.contains(r"<WorkingDirectory>C:\tool</WorkingDirectory>"));
        assert!(xml.contains("<StartBoundary>2020-01-01T03:00:00</StartBoundary>"));
        assert!(xml.contains("<Arguments>--run --hide</Arguments>"));
    }

    #[test]
    fn escapes_special_characters() {
        let xml = build_xml(Path::new(r"C:\a&b\x.exe"), Path::new(r"C:\a&b"), "03:00");
        assert!(xml.contains("C:\\a&amp;b\\x.exe"));
    }

    #[test]
    fn utf16_has_bom_and_little_endian_units() {
        let b = to_utf16le_with_bom("AB");
        assert_eq!(&b[..2], &[0xFF, 0xFE]);
        assert_eq!(&b[2..6], &[0x41, 0x00, 0x42, 0x00]);
    }

    #[test]
    fn install_rejects_bad_time() {
        assert!(install(Path::new(r"C:\x.exe"), "25:00").is_err());
    }

    #[test]
    fn hhmm_is_zero_padded_for_xml() {
        assert_eq!(normalize_hhmm("3:05"), "03:05");
        assert_eq!(normalize_hhmm("03:00"), "03:00");
        assert_eq!(normalize_hhmm("23:59"), "23:59");
    }

    #[test]
    fn diagnostics_json_is_formatted_in_japanese() {
        let json = r#"{"TaskName":"AutoBackup","State":"Ready","Command":"C:\\tool\\autobackup.exe","Arguments":"--run --hide","WorkingDirectory":"C:\\tool","NextRunTime":"2026-09-13T03:00:00+09:00","LastRunTime":null,"LastTaskResult":0,"RestartCount":2,"RestartInterval":"PT10M","Triggers":[{"Type":"MSFT_TaskDailyTrigger","StartBoundary":"2020-01-01T03:00:00","Enabled":true}]}"#;
        let text = format_diagnostics_json(json).expect("valid diagnostics JSON");
        assert!(text.contains("起動先: C:\\tool\\autobackup.exe"));
        assert!(text.contains("最終実行: なし"));
        assert!(text.contains("再試行: 2 回 / 間隔 PT10M"));
        assert!(
            text.contains("MSFT_TaskDailyTrigger (2020-01-01T03:00:00, 有効: true, 繰返し: なし)")
        );
    }

    #[test]
    fn diagnostics_json_rejects_invalid_output() {
        assert!(format_diagnostics_json("not-json").is_err());
    }
}
