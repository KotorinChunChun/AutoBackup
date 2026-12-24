param([string]$ExePath = 'target/release/autobackup.exe')
$ErrorActionPreference = 'Stop'
$repo = [IO.Path]::GetFullPath((Join-Path $PSScriptRoot '../..'))
$exe = [IO.Path]::GetFullPath((Join-Path $repo $ExePath))
$root = Join-Path $repo ('dev/temp/window-smoke/' + [guid]::NewGuid().ToString('N'))
New-Item -ItemType Directory -Path $root -Force | Out-Null
$broken = Join-Path $root 'broken.json'
[IO.File]::WriteAllText($broken, '{broken')
Add-Type -TypeDefinition @'
using System;
using System.Text;
using System.Runtime.InteropServices;
public static class BackupWindowProbe {
  public delegate bool EnumProc(IntPtr window, IntPtr data);
  [DllImport("user32.dll")] static extern bool EnumWindows(EnumProc proc, IntPtr data);
  [DllImport("user32.dll")] static extern uint GetWindowThreadProcessId(IntPtr window, out uint process);
  [DllImport("user32.dll", CharSet=CharSet.Unicode)] static extern int GetWindowText(IntPtr window, StringBuilder title, int length);
  [DllImport("user32.dll")] public static extern bool PostMessage(IntPtr window, uint msg, IntPtr wparam, IntPtr lparam);
  public static IntPtr Find(int process) {
    IntPtr result = IntPtr.Zero;
    EnumWindows((window, _) => { uint owner; GetWindowThreadProcessId(window, out owner);
      if (owner == process) { var text = new StringBuilder(512); GetWindowText(window, text, 512);
        if (text.ToString().StartsWith("AutoBackup")) { result = window; return false; } }
      return true;
    }, IntPtr.Zero);
    return result;
  }
}
'@
function Test-Window([string[]]$AppArguments, [int]$ExpectedCode) {
    $process = Start-Process -FilePath $exe -ArgumentList $AppArguments -WindowStyle Hidden -PassThru
    try {
        $deadline = [DateTime]::UtcNow.AddSeconds(15)
        do { Start-Sleep -Milliseconds 100; $process.Refresh(); $windowHandle = [BackupWindowProbe]::Find($process.Id) } while (-not $process.HasExited -and $windowHandle -eq [IntPtr]::Zero -and [DateTime]::UtcNow -lt $deadline)
        if ($process.HasExited -or $windowHandle -eq [IntPtr]::Zero) { throw "ウィンドウが起動しません。HasExited=$($process.HasExited)" }
        if ($process.WaitForExit(500)) { throw 'ウィンドウが自動終了しました。' }
        if (-not [BackupWindowProbe]::PostMessage($windowHandle, 0x0010, [IntPtr]::Zero, [IntPtr]::Zero)) { throw 'ウィンドウを閉じられません。' }
        if (-not $process.WaitForExit(10000)) { throw 'ウィンドウを閉じても終了しません。' }
        if ($process.ExitCode -ne $ExpectedCode) { throw "終了コード不一致: $($process.ExitCode)" }
        Write-Output "非表示ウィンドウ生成・待機・終了確認: AutoBackup / code=$ExpectedCode"
    } finally { if (-not $process.HasExited) { Stop-Process -Id $process.Id -Force }; $process.Dispose() }
}
Test-Window @('--config', $broken) 0
Test-Window @('--run', '--hide', '--config', $broken) 2
