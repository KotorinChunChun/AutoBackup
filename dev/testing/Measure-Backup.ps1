[CmdletBinding()]
param(
    [string]$ExePath = 'target/release/autobackup.exe',
    [ValidateRange(1, 1000000)]
    [int]$FileCount = 2000,
    [ValidateRange(1, 1073741824)]
    [int]$BytesPerFile = 1024,
    [ValidateSet('Copy', '7z_Archive')]
    [string]$Mode = 'Copy',
    [ValidateRange(1, 3600)]
    [int]$TimeoutSeconds = 600
)

$ErrorActionPreference = 'Stop'

$repoRoot = [IO.Path]::GetFullPath((Join-Path $PSScriptRoot '../..'))
$performanceRoot = [IO.Path]::GetFullPath((Join-Path $repoRoot 'dev/temp/performance'))
$runName = '{0}_{1}' -f (Get-Date -Format 'yyyyMMdd_HHmmss'), ([guid]::NewGuid().ToString('N').Substring(0, 8))
$runRoot = [IO.Path]::GetFullPath((Join-Path $performanceRoot $runName))
$separator = [IO.Path]::DirectorySeparatorChar
$safePrefix = $performanceRoot.TrimEnd($separator) + $separator
if (-not $runRoot.StartsWith($safePrefix, [StringComparison]::OrdinalIgnoreCase) -or $runRoot -eq $performanceRoot) {
    throw "計測領域が安全な範囲外です: $runRoot"
}

$exe = if ([IO.Path]::IsPathRooted($ExePath)) { [IO.Path]::GetFullPath($ExePath) } else { [IO.Path]::GetFullPath((Join-Path $repoRoot $ExePath)) }
if (-not (Test-Path -LiteralPath $exe -PathType Leaf)) { throw "実行ファイルがありません: $exe" }

$source = Join-Path $runRoot 'source/group'
$destination = Join-Path $runRoot 'destination'
$staging = Join-Path $runRoot 'staging'
$logs = Join-Path $runRoot 'logs'
$configPath = Join-Path $runRoot 'config/config.json'
foreach ($path in @($source, $destination, $staging, $logs, (Split-Path -Parent $configPath))) {
    $full = [IO.Path]::GetFullPath($path)
    if (-not $full.StartsWith($safePrefix, [StringComparison]::OrdinalIgnoreCase)) { throw "生成先が安全な範囲外です: $full" }
    New-Item -ItemType Directory -Force -Path $full | Out-Null
}

$buffer = New-Object byte[] $BytesPerFile
for ($i = 0; $i -lt $FileCount; $i++) {
    $indexBytes = [BitConverter]::GetBytes([int]$i)
    [Array]::Copy($indexBytes, $buffer, [Math]::Min($indexBytes.Length, $buffer.Length))
    [IO.File]::WriteAllBytes((Join-Path $source ('file_{0:D6}.bin' -f $i)), $buffer)
}

$config = [ordered]@{
    version = 1
    staging_dir = $staging
    log_dir = $logs
    cache_file = (Join-Path $runRoot 'cache.json')
    status_file = (Join-Path $runRoot 'status.json')
    deep_verify = $false
    targets = @(@{
        name = 'Performance'
        enabled = $true
        source_dir = (Split-Path -Parent $source)
        destination_dir = $destination
        mode = $Mode
        exclude = @()
    })
}
$json = $config | ConvertTo-Json -Depth 8
[IO.File]::WriteAllText($configPath, $json, (New-Object Text.UTF8Encoding($false)))

function Invoke-MeasureRun([string]$Label, [string[]]$Arguments) {
    $watch = [Diagnostics.Stopwatch]::StartNew()
    $process = Start-Process -FilePath $exe -ArgumentList $Arguments -WindowStyle Hidden -PassThru
    try {
        if (-not $process.WaitForExit($TimeoutSeconds * 1000)) {
            Stop-Process -Id $process.Id -Force
            throw "計測 '$Label' がタイムアウトしました ($TimeoutSeconds 秒)"
        }
        $watch.Stop()
        $code = $process.ExitCode
    } finally {
        if (-not $process.HasExited) { Stop-Process -Id $process.Id -Force }
        $process.Dispose()
    }
    if ($code -ne 0) { throw "計測 '$Label' が失敗しました (終了コード $code)" }
    $destFiles = @(Get-ChildItem -LiteralPath $destination -File -Recurse -ErrorAction SilentlyContinue)
    $destBytes = ($destFiles | Measure-Object -Property Length -Sum).Sum
    if ($null -eq $destBytes) { $destBytes = 0 }
    [pscustomobject]@{
        name = $Label
        seconds = [math]::Round($watch.Elapsed.TotalSeconds, 3)
        exit_code = $code
        source_files = $FileCount
        source_bytes = [int64]$FileCount * $BytesPerFile
        destination_files = $destFiles.Count
        destination_bytes = [int64]$destBytes
        throughput_bytes_per_second = if ($watch.Elapsed.TotalSeconds -gt 0) { [math]::Round(([int64]$FileCount * $BytesPerFile) / $watch.Elapsed.TotalSeconds, 2) } else { 0 }
    }
}

$results = @()
$quotedConfigPath = '"{0}"' -f $configPath
$results += Invoke-MeasureRun 'dry-run' @('--run', '--dry-run', '--config', $quotedConfigPath)
$results += Invoke-MeasureRun 'initial' @('--run', '--config', $quotedConfigPath)
$results += Invoke-MeasureRun 'unchanged' @('--run', '--config', $quotedConfigPath)
$results += Invoke-MeasureRun 'deep-verify' @('--run', '--deep-verify', '--config', $quotedConfigPath)

$resultPath = Join-Path $runRoot 'performance.json'
$reportPath = Join-Path $runRoot 'performance.md'
$summary = [ordered]@{ generated_at = (Get-Date).ToString('o'); mode = $Mode; file_count = $FileCount; bytes_per_file = $BytesPerFile; results = $results }
[IO.File]::WriteAllText($resultPath, ($summary | ConvertTo-Json -Depth 8), (New-Object Text.UTF8Encoding($false)))
$lines = @('# AutoBackup R15 性能計測', '', "- モード: $Mode", "- ファイル数: $FileCount", "- 1ファイル: $BytesPerFile バイト", '', '| 区分 | 秒 | 宛先件数 | スループット (B/s) |', '|---|---:|---:|---:|')
foreach ($r in $results) { $lines += "| $($r.name) | $($r.seconds) | $($r.destination_files) | $($r.throughput_bytes_per_second) |" }
[IO.File]::WriteAllLines($reportPath, $lines, (New-Object Text.UTF8Encoding($false)))
Write-Output "計測結果(JSON): $resultPath"
Write-Output "計測結果(Markdown): $reportPath"
