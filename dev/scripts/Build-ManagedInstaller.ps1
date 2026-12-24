#Requires -Version 7
param([Parameter(Mandatory)][string]$KotorinToysRoot)
$ErrorActionPreference = 'Stop'
$root = Split-Path (Split-Path $PSScriptRoot)
$parent = (Resolve-Path $KotorinToysRoot).Path
. "$parent/dev/scripts/distribution-products.ps1"
$def = Get-Content "$root/tool.json" -Raw | ConvertFrom-Json
$v = $def.version
if (!(Test-ToolReleaseVersion $v) -or $def.id -cne 'auto-backup' -or $def.name -cne 'AutoBackup' -or
    $def.appId -cne 'KotorinToys.AutoBackup' -or $def.installedExecutable -cne 'AutoBackup.exe' -or
    $def.distributionStatus -cne 'published' -or $def.repositoryUrl -cne 'https://github.com/KotorinChunChun/AutoBackup') {
    throw 'AutoBackup の配布定義が一致しません。'
}
$compiler = "$parent/artifacts/dependencies/inno-7.1.0/ISCC.exe"
if (!(Test-Path $compiler)) { & "$parent/dev/scripts/prepare-inno.ps1" }
if ((Get-FileHash $compiler).Hash -ne 'D06EBD38F38E3CEE60A3C50CC45BD449D77E0BC6A5CABC607EA9886808E4DE1A') {
    throw 'Inno Setup の照合失敗'
}
$previousFlags = $env:RUSTFLAGS
try {
    $env:RUSTFLAGS = "--remap-path-prefix=$HOME=USER --remap-path-prefix=$parent=PROJECT"
    cargo build --manifest-path "$root/Cargo.toml" --release --locked
    if ($LASTEXITCODE) { throw 'AutoBackupのビルド失敗' }
} finally { $env:RUSTFLAGS = $previousFlags }
$id = 'managed-' + [guid]::NewGuid().ToString('N').Substring(0,10)
$work = "$root/dev/history/v$v/logs/$id"
$payload = "$work/files"
$output = "$work/assets"
$parentVersion = (Get-Content "$parent/catalog/host.json" -Raw | ConvertFrom-Json).version
$reports = "$parent/dev/history/v$parentVersion/logs/$id"
New-Item -ItemType Directory -Path $output | Out-Null
dotnet publish "$parent/src/KotorinToys.Maintenance" -c Release -r win-x64 --self-contained true -p:DebugType=None -p:DebugSymbols=false -o "$payload/maintenance" -v q
if ($LASTEXITCODE) { throw '保守補助のビルド失敗' }
Copy-Item "$root/target/release/autobackup.exe" "$payload/AutoBackup.exe"
Copy-Item "$root/README.md","$root/tool.json" -Destination $payload
Copy-Item "$parent/LICENSE" -Destination "$payload/maintenance/LICENSE"
$nuget = if ($env:NUGET_PACKAGES) { $env:NUGET_PACKAGES } else { "$HOME/.nuget/packages" }
foreach ($framework in (Get-Content "$payload/maintenance/KotorinToys.Maintenance.runtimeconfig.json" -Raw | ConvertFrom-Json).runtimeOptions.includedFrameworks) {
    $pack = "$nuget/$($framework.name).runtime.win-x64/$($framework.version)"
    $license = Get-ChildItem $pack -File | Where-Object BaseName -eq 'LICENSE'
    Copy-Item $license.FullName "$payload/maintenance/$($framework.name)-LICENSE.txt"
    if (Test-Path "$pack/THIRD-PARTY-NOTICES.TXT") { Copy-Item "$pack/THIRD-PARTY-NOTICES.TXT" "$payload/maintenance/$($framework.name)-THIRD-PARTY-NOTICES.txt" }
}
Copy-Item "$root/dev/RELEASE_RULE.md" -Destination (New-Item -ItemType Directory "$payload/dev")
Copy-Item "$root/docs/ONEDRIVE.md","$root/docs/DEVELOPERS_GUIDE.md" -Destination (New-Item -ItemType Directory "$payload/docs")
$metadata = cargo metadata --manifest-path "$root/Cargo.toml" --format-version 1 --filter-platform x86_64-pc-windows-msvc --locked --offline | ConvertFrom-Json
if ($LASTEXITCODE) { throw '依存ライブラリの一覧を取得できません。' }
$notices = foreach ($crate in $metadata.packages | Where-Object source | Sort-Object name,version) {
    "=== $($crate.name) $($crate.version) / $($crate.license) ==="
    "https://crates.io/crates/$($crate.name)/$($crate.version)"
    foreach ($file in Get-ChildItem -LiteralPath (Split-Path $crate.manifest_path) -File | Where-Object Name -Match '^(LICENSE|LICENCE|COPYING|NOTICE)([-.].*)?$') {
        Get-Content -LiteralPath $file.FullName -Raw -Encoding utf8
    }
}
$notices | Set-Content "$payload/THIRD-PARTY-NOTICES.txt" -Encoding utf8
$info = (Get-Item "$payload/AutoBackup.exe").VersionInfo
if ($info.ProductName -cne $def.name -or (Get-ToolFileVersionText $info) -cne $v) { throw '製品または版が不一致' }
& "$parent/dev/scripts/test-public-payload-security.ps1" -Payload $payload -ReportDirectory $reports
$iss = "$work/managed.iss"
@"
#include "$parent\installers\product.iss"
[Setup]
VersionInfoVersion={#ProductVersion}
VersionInfoProductVersion={#ProductVersion}
"@ | Set-Content $iss -Encoding utf8BOM
& $compiler '--quiet-progress' '--define=RestoreStoppedApp=1' '--define=ProductName=AutoBackup' "--define=ProductAppId=$($def.appId)" "--define=ProductVersion=$v" "--define=Payload=$payload" "--define=OutputDirectory=$output" $iss
if ($LASTEXITCODE) { throw '管理用セットアップの生成失敗' }
$file = "AutoBackup-$v-setup.exe"

& "$parent/dev/scripts/test-installer-names.ps1" -Product AutoBackup -Version $v -Managed "$output/$file"
if ((Get-ToolFileVersionText (Get-Item "$output/$file").VersionInfo) -cne $v -or
    (Get-AuthenticodeSignature "$output/$file").Status -ne 'NotSigned') { throw 'セットアップの版または署名状態が不一致' }
$package = [ordered]@{id=$def.id;name=$def.name;version=$v;appId=$def.appId;file=$file
    sha256=(Get-FileHash "$output/$file").Hash.ToLowerInvariant();signature='unsigned-public-build'}
[ordered]@{schemaVersion=1;distributionStatus='published';packages=@($package)} |
    ConvertTo-Json -Depth 5 | Set-Content "$output/AutoBackup-packages.json" -Encoding utf8NoBOM
Get-ChildItem $output -File | Sort-Object Name | ForEach-Object {
    (Get-FileHash $_.FullName).Hash.ToLowerInvariant() + '  ' + $_.Name
} | Set-Content "$output/SHA256SUMS" -Encoding ascii
Write-Output $output
