[CmdletBinding()]
param(
  [Parameter(Mandatory)][string]$Name,
  [Parameter(Mandatory)][string]$WorkDir,
  [Parameter(Mandatory)][string]$PromptFile,
  [string]$Model,
  [string]$Effort = 'high',
  [ValidateSet('workspace-write', 'read-only', 'bypass')][string]$Sandbox = 'read-only',
  [string[]]$AddDir = @(),
  [int]$TimeoutMinutes = 360
)

# Windows counterpart of scripts/codex-task.sh. Runs one Codex CLI task hidden at BelowNormal and writes receipts
# next to the prompt: <Name>.report.md (last message), <Name>.out.log, <Name>.err.log, <Name>.exit.txt (numeric code,
# "timeout", or "no-report" / "quota" when no report was written; <Name>.stopped.txt when the run was stopped after its report).
# Omit -Model to use the model configured in Codex.
# The sandbox is read-only, workspace-write or bypass. workspace-write writes only -WorkDir and -AddDir
# (neither the temp folder nor $env:TEMP: the caller points TEMP at a writable -AddDir) and gets loopback/network access.
# Time spent only reconnecting during a network outage extends the timeout (at most 6 h).
# After a writable run, paths listed in <Name>.cleanup.txt (inside C:\her-orch or C:\her-targets only) are deleted.
$ErrorActionPreference = 'Stop'
# Start-Process cannot launch the npm shims (codex, codex.cmd), so use the native binary shipped inside the package.
$codex = Join-Path $env:APPDATA 'npm\node_modules\@openai\codex\node_modules\@openai\codex-win32-x64\vendor\x86_64-pc-windows-msvc\bin\codex.exe'
if (-not (Test-Path -LiteralPath $codex -PathType Leaf)) { throw "Native codex.exe not found: $codex" }
$promptPath = (Resolve-Path -LiteralPath $PromptFile).Path
$outDir = Split-Path -Parent $promptPath
$report = Join-Path $outDir "$Name.report.md"
$outLog = Join-Path $outDir "$Name.out.log"
$errLog = Join-Path $outDir "$Name.err.log"
$exitFile = Join-Path $outDir "$Name.exit.txt"
Remove-Item -LiteralPath $report, $exitFile -ErrorAction SilentlyContinue

$codexArgs = @('exec', '--skip-git-repo-check')
if ($Model) { $codexArgs += @('-m', $Model) }
$codexArgs += @('-c', "model_reasoning_effort=`"$Effort`"", '-C', $WorkDir, '--color', 'never', '-o', $report)
if ($Sandbox -eq 'bypass') { $codexArgs += '--dangerously-bypass-approvals-and-sandbox' }
else { $codexArgs += @('-s', $Sandbox) }
if ($Sandbox -eq 'workspace-write') {
  $codexArgs += @('-c', 'sandbox_workspace_write.network_access=true', '-c', 'sandbox_workspace_write.exclude_slash_tmp=true',
                  '-c', 'sandbox_workspace_write.exclude_tmpdir_env_var=true')
  foreach ($dir in $AddDir) { [IO.Directory]::CreateDirectory($dir) | Out-Null; $codexArgs += @('--add-dir', $dir) }
}
$codexArgs += '-'
$quoted = $codexArgs | ForEach-Object { if ($_ -match '[\s"]') { '"' + ($_ -replace '"', '\"') + '"' } else { $_ } }

# Workers cannot delete their own temporary folders (Codex's approval review refuses it), so they list them, one
# absolute path per line, in <Name>.cleanup.txt next to the prompt; skipped in read-only runs, and after a writable
# run this deletes each listed path that lies strictly inside C:\her-orch or C:\her-targets and records what it did
# in <Name>.cleanup.log.
function Invoke-Cleanup {
  if ($Sandbox -eq 'read-only') { return }
  $list = Join-Path $outDir "$Name.cleanup.txt"
  if (-not (Test-Path -LiteralPath $list)) { return }
  $roots = @('C:\her-orch\', 'C:\her-targets\')
  $log = Join-Path $outDir "$Name.cleanup.log"
  function Write-CleanupLog([string]$Line) {
    [IO.File]::AppendAllText($log, "$Line`r`n", [Text.UTF8Encoding]::new($false))
  }
  function Remove-PlainFile([string]$FilePath) {
    $fItem = Get-Item -LiteralPath $FilePath -Force -ErrorAction Stop
    if ($fItem.Attributes -band [IO.FileAttributes]::ReparsePoint) {
      throw "reparse point: $FilePath"
    }
    if ($fItem.PSIsContainer) {
      throw "expected plain file, found directory: $FilePath"
    }
    if ($fItem.Attributes -band [IO.FileAttributes]::ReadOnly) {
      $fItem.Attributes = $fItem.Attributes -band (-bnot [IO.FileAttributes]::ReadOnly)
    }
    [IO.File]::Delete($FilePath)
  }
  foreach ($entry in Get-Content -LiteralPath $list -Encoding UTF8) {
    $raw = $entry.Trim()
    if (-not $raw) { continue }
    if ($raw -notmatch '^[A-Za-z]:[\\/]') { Write-CleanupLog "refused (not an absolute path): $raw"; continue }
    try { $full = [IO.Path]::GetFullPath($raw.Replace('/', '\')).TrimEnd('\') } catch { Write-CleanupLog "refused (bad path): $raw"; continue }
    $inside = @($roots | Where-Object { $full.StartsWith($_, [StringComparison]::OrdinalIgnoreCase) -and $full.Length -gt $_.Length })
    if ($inside.Count -eq 0) { Write-CleanupLog "refused (outside C:\her-orch and C:\her-targets): $full"; continue }
    try {
      $reparse = $null
      $part = $full
      while ($part) {
        if (Test-Path -LiteralPath $part) {
          $partItem = Get-Item -LiteralPath $part -Force -ErrorAction Stop
          if ($partItem.Attributes -band [IO.FileAttributes]::ReparsePoint) {
            $reparse = $part
            break
          }
        }
        $part = Split-Path -Parent $part
      }
      if ($reparse) { Write-CleanupLog "refused (reparse point): $reparse"; continue }
      if (-not (Test-Path -LiteralPath $full)) { Write-CleanupLog "absent: $full"; continue }
      $rootItem = Get-Item -LiteralPath $full -Force -ErrorAction Stop
      if (-not $rootItem.PSIsContainer) {
        Remove-PlainFile $full
        Write-CleanupLog "deleted: $full"
        continue
      }
      $pending = New-Object 'Collections.Generic.Stack[string]'
      $files = New-Object 'Collections.Generic.List[string]'
      $directories = New-Object 'Collections.Generic.List[string]'
      $pending.Push($full)
      $reparseChild = $null
      while ($pending.Count -gt 0 -and -not $reparseChild) {
        $dir = $pending.Pop()
        $dirItem = Get-Item -LiteralPath $dir -Force -ErrorAction Stop
        if ($dirItem.Attributes -band [IO.FileAttributes]::ReparsePoint) {
          $reparseChild = $dir
          break
        }
        $directories.Add($dir)
        foreach ($child in Get-ChildItem -LiteralPath $dir -Force -ErrorAction Stop) {
          if ($child.Attributes -band [IO.FileAttributes]::ReparsePoint) {
            $reparseChild = $child.FullName
            break
          }
          if ($child.PSIsContainer) { $pending.Push($child.FullName) }
          else { $files.Add($child.FullName) }
        }
      }
      if ($reparseChild) {
        Write-CleanupLog "refused (reparse point): $reparseChild"
        continue
      }
      foreach ($f in $files) {
        Remove-PlainFile $f
      }
      for ($i = $directories.Count - 1; $i -ge 0; $i--) {
        $d = $directories[$i]
        $dItem = Get-Item -LiteralPath $d -Force -ErrorAction Stop
        if ($dItem.Attributes -band [IO.FileAttributes]::ReparsePoint) {
          throw "reparse point appeared during cleanup: $d"
        }
        if ($dItem.Attributes -band [IO.FileAttributes]::ReadOnly) {
          $dItem.Attributes = $dItem.Attributes -band (-bnot [IO.FileAttributes]::ReadOnly)
        }
        [IO.Directory]::Delete($d, $false)
      }
      Write-CleanupLog "deleted: $full"
    } catch { Write-CleanupLog "failed: $full ($($_.Exception.Message))" }
  }
}

$startedAt = [DateTimeOffset]::UtcNow
$startIso = $startedAt.ToString('yyyy-MM-ddTHH:mm:ssZ', [Globalization.CultureInfo]::InvariantCulture)
function Invoke-UsageRecord([string]$Outcome) {
  $prevEap = $ErrorActionPreference
  try {
    $ErrorActionPreference = 'Continue'
    $defaultUsage = if ($IsWindows -ne $false) { 'C:/her-vault/scripts/agent_usage.py' } else { '/root/her-vault/scripts/agent_usage.py' }
    $usageScript = if ($env:HER_USAGE_SCRIPT) { $env:HER_USAGE_SCRIPT } else { $defaultUsage }
    if (-not (Test-Path -LiteralPath $usageScript -PathType Leaf)) { return }
    $pyCmds = if ($IsWindows -ne $false) {
      @(Get-Command python -ErrorAction SilentlyContinue)
    } else {
      $c = @(Get-Command python3 -ErrorAction SilentlyContinue)
      if ($c.Count -eq 0) { $c = @(Get-Command python -ErrorAction SilentlyContinue) }
      $c
    }
    if ($pyCmds.Count -eq 0) { return }
    $hostOs = if ($IsWindows -ne $false) { 'windows' } else { 'linux' }
    $elapsedMinutes = [Math]::Round(([DateTimeOffset]::UtcNow - $startedAt).TotalMinutes, 2)
    $minutesArg = $elapsedMinutes.ToString('0.00', [Globalization.CultureInfo]::InvariantCulture)
    $usageModel = if ($Model) { $Model } else { 'configured' }
    & $pyCmds[0].Source -I $usageScript record-codex `
      --host $hostOs `
      --name $Name `
      --model $usageModel `
      --effort $Effort `
      --outcome $Outcome `
      --start $startIso `
      --minutes $minutesArg `
      --err-log $errLog `
      --out-log $outLog *>$null
  } catch { } finally {
    $ErrorActionPreference = $prevEap
  }
}

$start = @{ FilePath = $codex; ArgumentList = $quoted; PassThru = $true; RedirectStandardInput = $promptPath; RedirectStandardOutput = $outLog; RedirectStandardError = $errLog }
if ($IsWindows -ne $false) { $start.WindowStyle = 'Hidden' }  # PowerShell on Linux (the script tests) has no window style
$process = Start-Process @start
$null = $process.Handle  # keep the handle open so ExitCode is available after exit
try { $process.PriorityClass = [Diagnostics.ProcessPriorityClass]::BelowNormal } catch { }

# Codex sometimes stays alive after writing its final report (seen 2026-11-03: report at 22:45, process held until
# the 6 h timeout). Once the report exists and has not changed for 10 minutes, stop this run's own process tree.
$deadline = (Get-Date).AddMinutes($TimeoutMinutes)
$extendedUntil = (Get-Date).AddMinutes($TimeoutMinutes + 360)
# Tail of the (locked) err log, read with shared access.
function Get-ErrTail {
  try {
    $fs = [IO.File]::Open($errLog, 'Open', 'Read', 'ReadWrite')
    try { $len = [Math]::Min(4096, $fs.Length); $null = $fs.Seek(-$len, 'End'); $buf = New-Object byte[] $len; $null = $fs.Read($buf, 0, $len); [Text.Encoding]::UTF8.GetString($buf) }
    finally { $fs.Dispose() }
  } catch { '' }
}
while (-not $process.WaitForExit(30000)) {
  # A network outage leaves Codex only reconnecting; that time does not count against the run (at most 6 extra hours).
  $errItem = Get-Item -LiteralPath $errLog -ErrorAction SilentlyContinue
  if ($errItem -and ((Get-Date) - $errItem.LastWriteTime).TotalMinutes -lt 2 -and (Get-ErrTail) -match 'waiting for network|request timed out' -and $deadline -lt $extendedUntil) {
    $deadline = $deadline.AddSeconds(30)
  }
  $finished = Get-Item -LiteralPath $report -ErrorAction SilentlyContinue
  if ($finished -and $finished.Length -gt 0 -and ((Get-Date) - $finished.LastWriteTime).TotalMinutes -ge 10) {
    & taskkill.exe /PID $process.Id /T /F | Out-Null
    $null = $process.WaitForExit(5000)
    Set-Content -LiteralPath $exitFile -Value '0' -Encoding ASCII
    # The redirected err log stays locked by this process; record the stop next to the exit file instead.
    Set-Content -LiteralPath (Join-Path $outDir "$Name.stopped.txt") -Value "report written; process stopped after 10 idle minutes" -Encoding ASCII
    Invoke-Cleanup
    Invoke-UsageRecord 'idle-stop'
    exit 0
  }
  if ((Get-Date) -ge $deadline) {
    & taskkill.exe /PID $process.Id /T /F | Out-Null
    $null = $process.WaitForExit(5000)
    Set-Content -LiteralPath $exitFile -Value 'timeout' -Encoding ASCII
    Invoke-Cleanup
    Invoke-UsageRecord 'timeout'
    exit 124
  }
}
$process.WaitForExit()
$code = $process.ExitCode
$state = [string]$code
$written = Get-Item -LiteralPath $report -ErrorAction SilentlyContinue
if (-not $written -or $written.Length -eq 0) {
  # A run that left no report reviewed nothing: never a pass, whatever codex exited with.
  $state = if (Select-String -LiteralPath $errLog -Pattern 'hit your usage limit' -Quiet) { 'quota' } else { 'no-report' }
  if ($code -eq 0) { $code = 1 }
}
Set-Content -LiteralPath $exitFile -Value $state -Encoding ASCII
Invoke-Cleanup
Invoke-UsageRecord $state
exit $code
