[CmdletBinding()]
param([string]$ExePath = 'target/release/autobackup.exe')

$ErrorActionPreference = 'Stop'
$sevenZip = 'C:\Program Files\7-Zip\7z.exe'
if (!(Test-Path $sevenZip)) { $sevenZip = (Get-Command 7z.exe -CommandType Application -ErrorAction Stop).Source }
$repo = [IO.Path]::GetFullPath((Join-Path $PSScriptRoot '../..'))
$exe = if ([IO.Path]::IsPathRooted($ExePath)) { [IO.Path]::GetFullPath($ExePath) } else { [IO.Path]::GetFullPath((Join-Path $repo $ExePath)) }
if (-not (Test-Path -LiteralPath $exe -PathType Leaf)) { throw "release exe がありません: $exe" }

$root = [IO.Path]::GetFullPath((Join-Path $repo ('dev/temp/features/' + [guid]::NewGuid().ToString('N'))))
$perfRoot = [IO.Path]::GetFullPath((Join-Path $repo 'dev/temp/features'))
$prefix = $perfRoot.TrimEnd([IO.Path]::DirectorySeparatorChar) + [IO.Path]::DirectorySeparatorChar
if (-not $root.StartsWith($prefix, [StringComparison]::OrdinalIgnoreCase)) { throw "テスト領域が安全範囲外です: $root" }
$source = Join-Path $root 'source'; $destination = Join-Path $root 'destination'; $staging = Join-Path $root 'staging'; $logs = Join-Path $root 'logs'; $configPath = Join-Path $root 'config.json'
New-Item -ItemType Directory -Force -Path $source,$destination,$staging,$logs | Out-Null
New-Item -ItemType Directory -Force -Path (Join-Path $source 'group'),(Join-Path $source 'group2') | Out-Null
[IO.File]::WriteAllText((Join-Path $source 'group/data.txt'), 'feature-test', (New-Object Text.UTF8Encoding($false)))
[IO.File]::WriteAllText((Join-Path $source 'group2/data.txt'), 'feature-test-2', (New-Object Text.UTF8Encoding($false)))
[IO.File]::WriteAllText((Join-Path $source 'root.txt'), 'root-file', (New-Object Text.UTF8Encoding($false)))

$config = [ordered]@{ version=1; staging_dir=$staging; log_dir=$logs; cache_file=(Join-Path $root 'cache.json'); status_file=(Join-Path $root 'status.json'); seven_zip_path=$sevenZip; verify_destination=$true; verify_archive=$true; deep_verify=$false; targets=@(@{name='Feature';enabled=$true;source_dir=$source;destination_dir=$destination;mode='Copy';exclude=@();include_root_files=$false;history_count=0;password_env='AUTOBACKUP_TEST_PASSWORD'}) }
function Save-Config { [IO.File]::WriteAllText($configPath, ($config | ConvertTo-Json -Depth 8), (New-Object Text.UTF8Encoding($false))) }
function Run-App([string[]]$AppArguments) {
    $quoted = @(); foreach ($a in $AppArguments) { $quoted += if ($a -match '[\s"]') { '"' + $a.Replace('"','\"') + '"' } else { $a } }
    $p = Start-Process -FilePath $exe -ArgumentList $quoted -WindowStyle Hidden -PassThru
    try { if (-not $p.WaitForExit(120000)) { Stop-Process -Id $p.Id -Force; throw "実行がタイムアウトしました: $($AppArguments -join ' ')" }; if ($p.ExitCode -ne 0) { throw "実行失敗 code=$($p.ExitCode): $($AppArguments -join ' ')" } } finally { if (-not $p.HasExited) { Stop-Process -Id $p.Id -Force }; $p.Dispose() }
}
function Hash-Tree([string]$Path) {
    if (-not (Test-Path -LiteralPath $Path)) { return '<absent>' }
    $item = Get-Item -LiteralPath $Path
    if ($item -is [IO.FileInfo]) { return "$($item.Length)|$($item.LastWriteTimeUtc.Ticks)|$((Get-FileHash -LiteralPath $Path -Algorithm SHA256).Hash)" }
    $items = @(Get-ChildItem -LiteralPath $Path -Force -Recurse | Sort-Object FullName)
    $text = "$($item.LastWriteTimeUtc.Ticks)`n" + (($items | ForEach-Object { if ($_ -is [IO.FileInfo]) { "$($_.FullName)|F|$($_.Length)|$($_.LastWriteTimeUtc.Ticks)|$((Get-FileHash -LiteralPath $_.FullName -Algorithm SHA256).Hash)" } else { "$($_.FullName)|D|$($_.LastWriteTimeUtc.Ticks)" } }) -join "`n")
    return [Convert]::ToBase64String([Text.Encoding]::UTF8.GetBytes($text))
}
function Assert([bool]$Condition,[string]$Message) { if (-not $Condition) { throw $Message } }
function Config-Run([bool]$Dry=$false,[bool]$Deep=$false) { Save-Config; $runArguments=@('--run','--config',$configPath); if ($Dry) { $runArguments += '--dry-run' }; if ($Deep) { $runArguments += '--deep-verify' }; Run-App $runArguments }

Save-Config
New-Item -ItemType Directory -Path (Join-Path $destination 'group') -Force | Out-Null
[IO.File]::WriteAllText((Join-Path $destination 'group/orphan.txt'), 'orphan', (New-Object Text.UTF8Encoding($false)))
$config.targets[0].password_env=''
$config.targets[0].delete_extraneous=$true; Save-Config
# 作成直後のNTFSディレクトリ時刻の遅延反映を測定前に確定させる。
@($source,$destination,$staging) | ForEach-Object { Hash-Tree $_ | Out-Null }
Get-ChildItem $source,$destination,$staging -Directory -Recurse | ForEach-Object { [IO.Directory]::SetLastWriteTimeUtc($_.FullName, [datetime]'2026-01-01T00:00:00Z') }
$before = @($source,$destination,$staging,$config.cache_file,$config.status_file | ForEach-Object { Hash-Tree $_ })
$logBefore = @(Get-ChildItem -LiteralPath $logs -File -ErrorAction SilentlyContinue).Count
Config-Run $true
$after = @($source,$destination,$staging,$config.cache_file,$config.status_file | ForEach-Object { Hash-Tree $_ })
Assert (($before -join '|') -eq ($after -join '|')) 'dry-run がデータを変更しました。'
Assert (@(Get-ChildItem -LiteralPath $logs -File -ErrorAction SilentlyContinue).Count -ge $logBefore) 'dry-run のログがありません。'
Assert (((Get-ChildItem -LiteralPath $logs -Filter '*.log' -File | ForEach-Object { Get-Content -Raw $_.FullName }) -join "`n") -match 'DRYRUN DELETE.*orphan.txt') 'dry-run の削除予定ログがありません。'

Config-Run; Assert (Test-Path (Join-Path $destination 'group/data.txt')) 'Copy 成果物がありません。'
Config-Run; $same = Get-Item (Join-Path $destination 'group/data.txt'); Assert ($null -ne $same) '変更なし再実行に失敗しました。'; $latestLog=Get-ChildItem $logs -Filter '*.json' -File | Sort-Object LastWriteTime -Descending | Select-Object -First 1; Assert (((Get-Content -Raw $latestLog.FullName | ConvertFrom-Json).counts.skipped) -eq 2) '変更なしが skipped になっていません。'
$stamp = $same.LastWriteTimeUtc; [IO.File]::WriteAllText($same.FullName, 'corrupted!!!', (New-Object Text.UTF8Encoding($false))); [IO.File]::SetLastWriteTimeUtc($same.FullName,$stamp); Config-Run $false $true; Assert ((Get-Content -Raw $same.FullName) -eq 'feature-test') '同サイズ・同時刻の破損を修復できません。'

$config.targets[0].include_root_files=$true; Save-Config; Config-Run $false $true; Assert (Test-Path (Join-Path $destination '__root_files__/root.txt')) '直下ファイルの Copy がありません。'
Assert (Test-Path -LiteralPath $sevenZip -PathType Leaf) '7z.exe がありません。'
$env:AUTOBACKUP_TEST_PASSWORD = 'synthetic-test-password'; $config.targets[0].password_env='AUTOBACKUP_TEST_PASSWORD'; $config.targets[0].mode='7z_Archive'; Save-Config; Config-Run; $archive = @(Get-ChildItem -LiteralPath $destination -Filter '*.7z' -File -Recurse); Assert ($archive.Count -gt 0) '7z 成果物がありません。'
$encryptedCopy = Join-Path $root 'encrypted.7z'
Copy-Item -LiteralPath (Join-Path $destination 'group.7z') -Destination $encryptedCopy
$config.targets[0].password_env=''
Config-Run $false $true
Config-Run $false $true
$latestRecord = Get-ChildItem $logs -Filter '*.json' -File | Sort-Object LastWriteTime -Descending | Select-Object -First 1
Assert ((Get-Content -Raw $latestRecord.FullName | ConvertFrom-Json).counts.skipped -eq 3) '7zの内容検査後に変更なしをスキップしません。'
$plainArchive = Join-Path $destination 'group.7z'
$archiveStamp = [IO.File]::GetLastWriteTimeUtc($plainArchive)
$archiveBytes = [IO.File]::ReadAllBytes($plainArchive)
$archiveBytes[0] = $archiveBytes[0] -bxor 255
[IO.File]::WriteAllBytes($plainArchive, $archiveBytes)
[IO.File]::SetLastWriteTimeUtc($plainArchive, $archiveStamp)
Config-Run $false $true
& $sevenZip t -bso0 $plainArchive
Assert ($LASTEXITCODE -eq 0) '同サイズ・同時刻の7z破損を修復できません。'

$config.targets[0].mode='Copy'; $config.targets[0].password_env=''; $config.targets[0].include_root_files=$false; $config.targets[0].history_count=2
for ($i=1; $i -le 4; $i++) { foreach ($group in @('group','group2')) { [IO.File]::WriteAllText((Join-Path $source "$group/data.txt"), "history-$i", (New-Object Text.UTF8Encoding($false))) }; Save-Config; Config-Run $false $true }
$history = Join-Path $destination '.autobackup-history'; Assert (Test-Path $history) '世代履歴がありません。'
$manifests = @(Get-ChildItem -LiteralPath $history -Filter manifest.json -Recurse -File | ForEach-Object { Get-Content -Raw $_.FullName | ConvertFrom-Json })
foreach ($group in @('group','group2')) { Assert (@($manifests | Where-Object artifact -eq $group).Count -eq 2) "成果物 $group の履歴数が2ではありません。" }

$restore = Join-Path $root 'restore'; New-Item -ItemType Directory -Force -Path $restore,(Join-Path $restore 'group') | Out-Null; Run-App @('--restore',(Join-Path $destination 'group'), '--restore-to',(Join-Path $restore 'group')); Assert (Test-Path (Join-Path $restore 'group/data.txt')) 'Copy 復元に失敗しました。'; $nonempty=Join-Path $root 'nonempty'; New-Item -ItemType Directory -Force -Path $nonempty | Out-Null; [IO.File]::WriteAllText((Join-Path $nonempty 'x'), 'x'); $p=Start-Process -FilePath $exe -ArgumentList @('--restore',(Join-Path $destination 'group'),'--restore-to',$nonempty) -WindowStyle Hidden -PassThru; $p.WaitForExit(30000); Assert ($p.ExitCode -ne 0) '非空復元先を拒否しません。'
$restore7=Join-Path $root 'restore7'; New-Item -ItemType Directory -Force -Path $restore7 | Out-Null; Run-App @('--restore',$encryptedCopy,'--restore-to',$restore7,'--password-env','AUTOBACKUP_TEST_PASSWORD'); Assert ((Get-Content -Raw (Join-Path $restore7 'group/data.txt')) -eq 'feature-test') '暗号化7z復元の内容が一致しません。'
Write-Output "検証完了。テスト領域: $root"
