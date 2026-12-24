$ErrorActionPreference = 'Stop'
$root = Join-Path $PSScriptRoot ('output/hide-smoke/' + [guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Force "$root/source/sample", "$root/destination", "$root/logs" | Out-Null
Set-Content "$root/source/sample/example.txt" 'バックアップ試験'
$config = @{log_dir="$root/logs";cache_file="$root/cache.json";status_file="$root/status.json";targets=@(@{name='Smoke';enabled=$true;source_dir="$root/source";destination_dir="$root/destination";mode='Copy'})}
$config | ConvertTo-Json -Depth 4 | Set-Content "$root/config.json"
$exe = (Resolve-Path "$PSScriptRoot/../../target/release/autobackup.exe").Path
$bytes = [IO.File]::ReadAllBytes($exe)
$pe = [BitConverter]::ToInt32($bytes, 0x3c)
if ([BitConverter]::ToUInt16($bytes, $pe + 24 + 68) -ne 2) { throw 'GUI サブシステムではありません。' }
$normal = Start-Process $exe -ArgumentList @('--run','--hide','--config',"`"$root/config.json`"") -WindowStyle Hidden -PassThru
if (-not $normal.WaitForExit(30000)) { $normal.CloseMainWindow() | Out-Null; throw '正常実行が終了しません。' }
if ($normal.ExitCode -ne 0) { throw "正常実行の終了コード: $($normal.ExitCode)" }
if (-not (Get-ChildItem "$root/destination" -Recurse -Filter example.txt)) { throw 'コピー結果がありません。' }
'正常実行: 画面待機なし、終了コード0、コピー成功'
Set-Content "$root/broken.json" '{broken'
$broken = Start-Process $exe -ArgumentList @('--run','--hide','--config',"`"$root/broken.json`"") -WindowStyle Hidden -PassThru
try {
    $deadline = [DateTime]::UtcNow.AddSeconds(20)
    do {
        Start-Sleep -Milliseconds 200
        $broken.Refresh()
    } while (-not $broken.HasExited -and [string]::IsNullOrEmpty($broken.MainWindowTitle) -and [DateTime]::UtcNow -lt $deadline)
    if ($broken.HasExited -or [string]::IsNullOrEmpty($broken.MainWindowTitle)) { throw '設定エラーの結果画面がありません。' }
    "設定エラー: 結果画面を検出 ($($broken.MainWindowTitle))"
    if ($broken.WaitForExit(1500)) { throw '結果画面が自動終了しました。' }
    if (-not $broken.CloseMainWindow()) { throw '結果画面を閉じられません。' }
    if (-not $broken.WaitForExit(10000)) { throw '閉じた後に終了しません。' }
    if ($broken.ExitCode -ne 2) { throw "設定エラーの終了コード: $($broken.ExitCode)" }
    '設定エラー: 待機確認、閉じた後は終了コード2'
} finally {
    if (-not $broken.HasExited) { Stop-Process -Id $broken.Id }
}

foreach ($scenario in @('warning','invalid-time','failure')) {
    # 破損キャッシュは再構築可能な警告、不正時刻は処理を中止する設定エラー。
    if ($scenario -eq 'warning') { Set-Content -LiteralPath $config.cache_file -Value '{broken' }
    $config.schedule_time = if ($scenario -eq 'invalid-time') { '99:99' } else { '03:00' }
    if ($scenario -eq 'failure') { $config.targets[0].source_dir = "$root/missing-source" }
    $config | ConvertTo-Json -Depth 4 | Set-Content "$root/$scenario.json"
    $result = Start-Process $exe -ArgumentList @('--run','--hide','--config',"`"$root/$scenario.json`"") -WindowStyle Hidden -PassThru
    try {
        $deadline = [DateTime]::UtcNow.AddSeconds(20)
        do {
            Start-Sleep -Milliseconds 200
            $result.Refresh()
        } while (-not $result.HasExited -and [string]::IsNullOrEmpty($result.MainWindowTitle) -and [DateTime]::UtcNow -lt $deadline)
        if ($result.HasExited -or [string]::IsNullOrEmpty($result.MainWindowTitle)) { throw "$scenario : 結果画面がありません。" }
        if ($result.WaitForExit(1000)) { throw "$scenario : 自動終了しました。" }
        $result.CloseMainWindow() | Out-Null
        if (-not $result.WaitForExit(10000)) { throw "$scenario : 閉じても終了しません。" }
        if ($scenario -eq 'warning' -and $result.ExitCode -ne 0) { throw '警告時の終了コードが変わりました。' }
        if ($scenario -in @('invalid-time','failure') -and $result.ExitCode -eq 0) { throw '失敗時が成功コードです。' }
        "$scenario : 結果画面で待機、閉じた後に終了 (code=$($result.ExitCode))"
    } finally { if (-not $result.HasExited) { Stop-Process -Id $result.Id } }
}
