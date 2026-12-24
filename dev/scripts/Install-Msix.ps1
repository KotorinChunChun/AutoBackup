#requires -Version 7.0
param(
    [Parameter(Mandatory)][string]$PackagePath,
    [Parameter(Mandatory)][string]$CertificatePath
)
$ErrorActionPreference = 'Stop'
$root = (Resolve-Path (Join-Path $PSScriptRoot '../..')).Path
$PackagePath = (Resolve-Path -LiteralPath $PackagePath).Path
$CertificatePath = (Resolve-Path -LiteralPath $CertificatePath).Path
if (Get-Process autobackup -ErrorAction SilentlyContinue) { throw 'AutoBackupを終了してからインストールしてください。' }
$task = Get-ScheduledTask -TaskName AutoBackup -TaskPath '\' -ErrorAction SilentlyContinue
if ($task -and (@($task.Actions).Count -ne 1 -or [IO.Path]::GetFileName($task.Actions[0].Execute) -ne 'autobackup.exe')) {
    throw 'AutoBackupタスクが単独実行ではないため、自動変更を中止しました。'
}
$certificate = Get-PfxCertificate -FilePath $CertificatePath
if ($certificate.Subject -ne 'CN=AutoBackup.Local') { throw 'AutoBackup専用署名証明書ではありません。' }
if (-not (Test-Path ('Cert:/LocalMachine/TrustedPeople/' + $certificate.Thumbprint))) {
    Write-Host 'AutoBackup署名証明書の信頼登録のため、Windowsの管理者承認画面を表示します。'
    $pwsh = (Get-Command pwsh -CommandType Application | Select-Object -First 1).Source
    $trustScript = Join-Path $PSScriptRoot 'Trust-MsixCertificate.ps1'
    $trustArgs = @('-NoProfile', '-File', ('"{0}"' -f $trustScript), '-CertificatePath', ('"{0}"' -f $CertificatePath), '-Thumbprint', $certificate.Thumbprint)
    $process = Start-Process -FilePath $pwsh -Verb RunAs -WindowStyle Hidden -ArgumentList $trustArgs -PassThru -Wait
    if ($process.ExitCode -ne 0 -or -not (Test-Path ('Cert:/LocalMachine/TrustedPeople/' + $certificate.Thumbprint))) {
        throw '署名証明書を信頼登録できませんでした。MSIXインストールは未実行です。'
    }
}
$signature = Get-AuthenticodeSignature -LiteralPath $PackagePath
if ($signature.Status -ne 'Valid' -or $signature.SignerCertificate.Thumbprint -ne $certificate.Thumbprint) {
    throw 'MSIXの署名検証に失敗しました。'
}
$private = Join-Path $root 'dev/private'
$null = New-Item -ItemType Directory -Path $private -Force
$data = Join-Path $env:LOCALAPPDATA 'AutoBackup'
$config = Join-Path $data 'config.json'
$beforeHash = if (Test-Path -LiteralPath $config) { (Get-FileHash -LiteralPath $config).Hash } else { $null }
if ($task) {
    $backup = Join-Path $private ('task-before-msix-' + (Get-Date -Format 'yyyyMMdd-HHmmss') + '.xml')
    Export-ScheduledTask -TaskName AutoBackup -TaskPath '\' | Set-Content -LiteralPath $backup -Encoding utf8
}
Add-AppxPackage -Path $PackagePath -ErrorAction Stop
$package = Get-AppxPackage -Name AutoBackup.Desktop
if (-not $package) { throw 'インストール済みパッケージが見つかりません。' }
$alias = Join-Path $env:LOCALAPPDATA 'Microsoft/WindowsApps/autobackup.exe'
if (-not (Test-Path -LiteralPath $alias)) { throw '起動エイリアスがありません。Windowsのアプリ実行エイリアス設定を確認してください。' }
if ($task) {
    $action = New-ScheduledTaskAction -Execute $alias -Argument $task.Actions[0].Arguments -WorkingDirectory $task.Actions[0].WorkingDirectory
    Set-ScheduledTask -TaskName AutoBackup -TaskPath '\' -Action $action | Out-Null
    $verified = Get-ScheduledTask -TaskName AutoBackup -TaskPath '\'
    if ($verified.Actions[0].Execute -ne $alias) { throw 'タスクの起動先更新を確認できません。' }
}
if ($beforeHash -and (Get-FileHash -LiteralPath $config).Hash -ne $beforeHash) { throw '既存設定のハッシュが変化しました。' }
[pscustomobject]@{Version=$package.Version;InstallLocation=$package.InstallLocation;Launcher=$alias;DataDirectory=$data;TaskUpdated=[bool]$task;ConfigUnchanged=$true}
