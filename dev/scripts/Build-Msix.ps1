#requires -Version 7.0
param([string]$CertificateThumbprint)
$ErrorActionPreference = 'Stop'
$root = (Resolve-Path (Join-Path $PSScriptRoot '../..')).Path
$sdk = Get-ChildItem 'C:/Program Files (x86)/Windows Kits/10/bin' -Directory |
    Where-Object { $_.Name -match '^10\.' -and (Test-Path (Join-Path $_.FullName 'x64/makeappx.exe')) } |
    Sort-Object { [version]$_.Name } -Descending | Select-Object -First 1
if (-not $sdk) { throw 'Windows SDK の MakeAppx.exe が必要です。' }
$cargo = Get-Content (Join-Path $root 'Cargo.toml') -Raw
$version = [regex]::Match($cargo, '(?m)^version = "([0-9.]+)"').Groups[1].Value + '.0'
$stage = Join-Path $root ('dev/temp/msix-' + [guid]::NewGuid())
$assets = Join-Path $stage 'Assets'
$null = New-Item -ItemType Directory -Path $assets -Force
$release = Join-Path $root 'release'
$null = New-Item -ItemType Directory -Path $release -Force
Copy-Item -LiteralPath (Join-Path $root 'target/release/autobackup.exe') -Destination $stage
Copy-Item -LiteralPath (Join-Path $root 'README.md') -Destination $stage
$manifest = (Get-Content (Join-Path $root 'dev/msix/AppxManifest.xml') -Raw).Replace('__VERSION__', $version)
Set-Content -LiteralPath (Join-Path $stage 'AppxManifest.xml') -Value $manifest -Encoding utf8NoBOM

# 図形だけで生成するアプリアイコン。画像生成サービスや外部素材は不要。
Add-Type -AssemblyName System.Drawing
foreach ($item in @(@('StoreLogo',50), @('Square44x44Logo',44), @('Square150x150Logo',150))) {
    $size = [int]$item[1]
    $bitmap = [Drawing.Bitmap]::new($size, $size)
    $graphics = [Drawing.Graphics]::FromImage($bitmap)
    $pen = [Drawing.Pen]::new([Drawing.Color]::White, [single]($size * 0.065))
    try {
        $graphics.SmoothingMode = [Drawing.Drawing2D.SmoothingMode]::AntiAlias
        $graphics.Clear([Drawing.Color]::FromArgb(30,85,135))
        $graphics.DrawRectangle($pen, [single]($size*.22), [single]($size*.48), [single]($size*.56), [single]($size*.30))
        $graphics.DrawLine($pen, [single]($size*.5), [single]($size*.2), [single]($size*.5), [single]($size*.61))
        $graphics.DrawLine($pen, [single]($size*.35), [single]($size*.35), [single]($size*.5), [single]($size*.2))
        $graphics.DrawLine($pen, [single]($size*.65), [single]($size*.35), [single]($size*.5), [single]($size*.2))
        $bitmap.Save((Join-Path $assets ($item[0] + '.png')), [Drawing.Imaging.ImageFormat]::Png)
    } finally { $pen.Dispose(); $graphics.Dispose(); $bitmap.Dispose() }
}
$package = Join-Path $release "AutoBackup_${version}_x64.msix"
& (Join-Path $sdk.FullName 'x64/makeappx.exe') pack /d $stage /p $package /o
if ($LASTEXITCODE -ne 0) { throw 'MSIXの作成に失敗しました。' }
if ($CertificateThumbprint) {
    & (Join-Path $sdk.FullName 'x64/signtool.exe') sign /fd SHA256 /sha1 $CertificateThumbprint /s My $package
    if ($LASTEXITCODE -ne 0) { throw 'MSIXの署名に失敗しました。' }
}
Write-Output $package
