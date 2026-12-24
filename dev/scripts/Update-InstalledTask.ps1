param([string]$Binary = (Join-Path $PSScriptRoot '../../target/release/autobackup.exe'))
$ErrorActionPreference = 'Stop'
$task = Get-ScheduledTask -TaskName AutoBackup -TaskPath '\'
if ($task.Actions.Count -ne 1 -or [IO.Path]::GetFileName($task.Actions[0].Execute) -ne 'autobackup.exe') {
    throw '既存タスクが想定した AutoBackup 単独実行ではありません。'
}
if ([string]$task.Principal.LogonType -ne 'Interactive') { throw '結果画面の表示には対話ログオンが必要です。' }
if (Get-Process autobackup -ErrorAction SilentlyContinue) { throw 'AutoBackup が起動中です。終了後に更新してください。' }
$source = (Resolve-Path -LiteralPath $Binary).Path
$destination = $task.Actions[0].Execute
if ($destination -match '\\Microsoft\\WindowsApps\\') { throw 'MSIX版は Install-Msix.ps1 で更新してください。' }
if (-not (Test-Path -LiteralPath $destination -PathType Leaf)) { throw '既存 exe がありません。' }
Copy-Item -LiteralPath $destination -Destination ($destination + '.previous')
Copy-Item -LiteralPath $source -Destination $destination
if ((Get-FileHash -LiteralPath $source).Hash -ne (Get-FileHash -LiteralPath $destination).Hash) { throw '配置後のハッシュが一致しません。' }
if ($task.Actions[0].Arguments -notmatch '(^|\s)--hide(\s|$)') { $task.Actions[0].Arguments += ' --hide' }
$task.Settings.ExecutionTimeLimit = 'PT0S'
Set-ScheduledTask -InputObject $task | Out-Null
$verified = Get-ScheduledTask -TaskName AutoBackup -TaskPath '\'
[pscustomobject]@{Executable=$destination;Arguments=$verified.Actions[0].Arguments;ExecutionTimeLimit=$verified.Settings.ExecutionTimeLimit;SHA256=(Get-FileHash -LiteralPath $destination).Hash}
