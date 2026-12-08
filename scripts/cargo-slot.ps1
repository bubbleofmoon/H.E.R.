[CmdletBinding()]
param(
  [Parameter(Mandatory)][string]$Ticket,
  [Parameter(Mandatory)][string]$WorkTree,
  [Parameter(Mandatory)][string]$EvidenceDir,
  [Parameter(Mandatory)][string]$RunName,
  [Parameter(Mandatory)][string]$Cargo,
  [switch]$ExpectFail,
  [ValidateSet('her', 'her-memory', 'her-voice')][string]$Crate = 'her'
)

# Windows counterpart of scripts/cargo-slot.sh. Runs one cargo command in <WorkTree>\<Crate> (default 'her'), offline, hidden, with MSVC set
# up through vcvars64.bat.
# usage: scripts\cargo-slot.ps1 <ticket> <worktree> <evidence-dir> <run-name> "<cargo subcommand> [args...]"
# The cargo command is one quoted string (PowerShell would otherwise eat `--` and `--flags`); it is passed to cmd.exe
# as written, so quote any argument that contains spaces inside it.
# Receipts: <evidence-dir>\<run-name>.stdout.log, .stderr.log, .exit.txt (numeric cargo exit code); for `test` and
# `run` also <run-name>.build.log (the compile step's output).
# Compiling holds one of QQBOT_BUILD_SLOTS (default 0 = uncapped, using a per-process lease) build slots,
# optionally pinned to CPUs QQBOT_BUILD_CPUS (hex affinity mask, default unpinned) at BelowNormal with
# `-j <QQBOT_CARGO_JOBS, default ProcessorCount>` right after the subcommand. `test` and `run` compile first
# (`--no-run` / `build`), release the build slot, then run in one of QQBOT_TEST_SLOTS (default 0 = uncapped, using a
# per-process lease) test slots at Normal (optionally pinned via QQBOT_TEST_CPUS / QQBOT_TEST2_CPUS, default unpinned).
# <run-name>.slot.txt names the test slot and CPU policy (`cpus=all` or `cpus=0x<hex>`).
# Production processes are not pinned. A test run past QQBOT_TEST_TIMEOUT_MIN (default 60) or a compile past
# QQBOT_BUILD_TIMEOUT_MIN (default 90) has its own process tree stopped, exits 124 and writes <run-name>.timeout.txt.
# Disk refusal exits 123 with <run-name>.disk.txt; QQBOT_MIN_FREE_GB defaults to 40 (GiB).
# Below that minimum, prune targets whose worktree under HER_WORKTREE_ROOT (default C:\her-wt when
# HER_TARGET_ROOT is unset) no longer exists or that are older than QQBOT_TARGET_MAX_AGE_DAYS (default 2),
# oldest first, toward minimum + 20 GiB free. <run-name>.prune.txt records removals and reason (orphan|age).
# Run the integration checkout's copy, C:\her\scripts\cargo-slot.ps1 -WorkTree <worktree>; another copy that differs
# writes <run-name>.stale-slot-script.txt.
# Overrides: QQBOT_BUILD_SLOT (first build lock, default C:\her-orch\build-slot.lock; slot N>1 adds "-N" before
# ".lock"; uncapped uses "-pid-<PID>"), QQBOT_TEST_SLOT (first test lock, default C:\her-orch\test-slot.lock; slot N>1
# adds "-N"; uncapped uses "-pid-<PID>"), HER_TARGET_ROOT (default C:\her-targets).
# Each lock holds owner.txt "<ticket> <run> <time> pid=<pid>"; a waiter breaks it only when that pid no longer exists,
# or when owner.txt is missing or has no pid for over 60 s. Release removes the lock only if it is still ours.
$ErrorActionPreference = 'Stop'
if (-not $Ticket -or $Ticket -in @('.', '..') -or $Ticket -match '[/\\:]|\.\.|\s') {
  throw "cargo-slot: invalid -Ticket '$Ticket' (must be a single safe directory name)"
}
$firstLock = if ($env:QQBOT_BUILD_SLOT) { $env:QQBOT_BUILD_SLOT } else { 'C:\her-orch\build-slot.lock' }
$slotCount = if ($env:QQBOT_BUILD_SLOTS) { [int]$env:QQBOT_BUILD_SLOTS } else { 0 }
if ($slotCount -lt 0) { throw 'QQBOT_BUILD_SLOTS must be 0 (uncapped) or a positive integer' }
$buildLocks = if ($slotCount -eq 0) {
  @($firstLock -replace '\.lock$', "-pid-$PID.lock")
} else {
  @(1..$slotCount | ForEach-Object { if ($_ -eq 1) { $firstLock } else { $firstLock -replace '\.lock$', "-$_.lock" } })
}
$firstTestLock = if ($env:QQBOT_TEST_SLOT) { $env:QQBOT_TEST_SLOT } else { 'C:\her-orch\test-slot.lock' }
$testSlotCount = if ($env:QQBOT_TEST_SLOTS) { [int]$env:QQBOT_TEST_SLOTS } else { 0 }
if ($testSlotCount -lt 0) { throw 'QQBOT_TEST_SLOTS must be 0 (uncapped) or a positive integer' }
$testLocks = if ($testSlotCount -eq 0) {
  @($firstTestLock -replace '\.lock$', "-pid-$PID.lock")
} else {
  @(1..$testSlotCount | ForEach-Object { if ($_ -eq 1) { $firstTestLock } else { $firstTestLock -replace '\.lock$', "-$_.lock" } })
}
$buildCpus = @(if ($env:QQBOT_BUILD_CPUS) { [Convert]::ToInt64($env:QQBOT_BUILD_CPUS, 16) } else { [long]0 })
$testCpu1 = if ($env:QQBOT_TEST_CPUS) { [Convert]::ToInt64($env:QQBOT_TEST_CPUS, 16) } else { [long]0 }
$testCpu2 = if ($env:QQBOT_TEST2_CPUS) { [Convert]::ToInt64($env:QQBOT_TEST2_CPUS, 16) } else { [long]0 }
$testCpus = if ($testSlotCount -le 1) {
  @($testCpu1)
} else {
  @(1..$testSlotCount | ForEach-Object { if ($_ -eq 1) { $testCpu1 } elseif ($_ -eq 2) { $testCpu2 } else { [long]0 } })
}
$targetRoot = if ($env:HER_TARGET_ROOT) { $env:HER_TARGET_ROOT } else { 'C:\her-targets' }
$jobs = if ($env:QQBOT_CARGO_JOBS) { $env:QQBOT_CARGO_JOBS } else { [string]([Environment]::ProcessorCount) }
$testTimeout = if ($env:QQBOT_TEST_TIMEOUT_MIN) { [int]$env:QQBOT_TEST_TIMEOUT_MIN } else { 60 }
$buildTimeout = if ($env:QQBOT_BUILD_TIMEOUT_MIN) { [int]$env:QQBOT_BUILD_TIMEOUT_MIN } else { 90 }
# Every run should use the integration checkout's copy (`C:\her\scripts\cargo-slot.ps1 -WorkTree <wt>`); a stale
# worktree copy still works but misses newer slot rules, so say so in the evidence.
$central = 'C:\her\scripts\cargo-slot.ps1'
$staleCopy = ($PSCommandPath -ne $central) -and (Test-Path -LiteralPath $central) -and
  ((Get-FileHash -LiteralPath $PSCommandPath).Hash -ne (Get-FileHash -LiteralPath $central).Hash)
[IO.Directory]::CreateDirectory($EvidenceDir) | Out-Null
[IO.Directory]::CreateDirectory((Split-Path -Parent $firstLock)) | Out-Null
$stdout = Join-Path $EvidenceDir "$RunName.stdout.log"
$stderr = Join-Path $EvidenceDir "$RunName.stderr.log"
$buildLog = Join-Path $EvidenceDir "$RunName.build.log"
$exitFile = Join-Path $EvidenceDir "$RunName.exit.txt"
Remove-Item -LiteralPath $exitFile -ErrorAction SilentlyContinue
if ($staleCopy) {
  Set-Content -LiteralPath (Join-Path $EvidenceDir "$RunName.stale-slot-script.txt") -Encoding ASCII `
    -Value "ran $PSCommandPath, which differs from $central; use $central -WorkTree $WorkTree"
}

$vswhere = Join-Path ${env:ProgramFiles(x86)} 'Microsoft Visual Studio\Installer\vswhere.exe'
$vsPath = & $vswhere -latest -products * -requires Microsoft.VisualStudio.Component.VC.Tools.x86.x64 -property installationPath 2>$null
$vcvars = Join-Path $vsPath 'VC\Auxiliary\Build\vcvars64.bat'
if (-not (Test-Path -LiteralPath $vcvars)) { throw "vcvars64.bat not found under '$vsPath'" }

$me = "$Ticket $RunName $(Get-Date -Format o) pid=$PID"
# Serialize lock publication, release, and stale-lock sweeps with pruning.
$targetMaintenance = New-Object Threading.Mutex($false, 'Global\HER.CargoSlot.TargetMaintenance')
function Enter-TargetMaintenance {
  try { $null = $targetMaintenance.WaitOne() } catch [Threading.AbandonedMutexException] { }
}
function Test-OwnerProcessAlive([string]$OwnerText) {
  if (-not $OwnerText -or $OwnerText -notmatch '\bpid=(\d+)') { return $false }
  $ownerPid = [int]$Matches[1]
  $proc = Get-Process -Id $ownerPid -ErrorAction SilentlyContinue
  if (-not $proc) { return $false }
  if ($OwnerText -match '\s(\d{4}-\d{2}-\d{2}T\S+)\s+pid=') {
    $claimedAt = [DateTimeOffset]::MinValue
    if ([DateTimeOffset]::TryParse($Matches[1], [Globalization.CultureInfo]::InvariantCulture, [Globalization.DateTimeStyles]::RoundtripKind, [ref]$claimedAt)) {
      try {
        if ($proc.StartTime.ToUniversalTime() -gt $claimedAt.UtcDateTime.AddSeconds(5)) { return $false }
      } catch { }
    }
  }
  return $true
}
function Test-Stale([string]$Candidate) {
  if (-not (Test-Path -LiteralPath $Candidate)) { return $false }
  $owner = Join-Path $Candidate 'owner.txt'
  if (Test-Path -LiteralPath $owner) {
    $text = Get-Content -LiteralPath $owner -Raw -ErrorAction SilentlyContinue
    if ($text -match '\bpid=(\d+)') { return ([int]$Matches[1] -eq $PID) -or (-not (Test-OwnerProcessAlive $text)) }
    # An empty owner.txt means the owner was stopped between creating the lock and writing it.
    $ownerItem = Get-Item -LiteralPath $owner -ErrorAction SilentlyContinue
    if (-not $ownerItem) { return $false }
    return ((Get-Date) - $ownerItem.LastWriteTime).TotalSeconds -gt 60
  }
  $candidateItem = Get-Item -LiteralPath $Candidate -ErrorAction SilentlyContinue
  if (-not $candidateItem) { return $false }
  return ((Get-Date) - $candidateItem.LastWriteTime).TotalSeconds -gt 60
}
function Clear-StalePidLocks {
  foreach ($baseLock in @($firstLock, $firstTestLock)) {
    $lockDirectory = Split-Path -Parent $baseLock
    if (-not $lockDirectory -or -not (Test-Path -LiteralPath $lockDirectory)) { continue }
    $lockPattern = '^' + [regex]::Escape([IO.Path]::GetFileNameWithoutExtension($baseLock)) +
      '-pid-\d+' + [regex]::Escape([IO.Path]::GetExtension($baseLock)) + '$'
    foreach ($entry in (Get-ChildItem -LiteralPath $lockDirectory -Directory -Force -ErrorAction SilentlyContinue |
      Where-Object { $_.Name -match $lockPattern })) {
      if ($entry.Attributes -band [IO.FileAttributes]::ReparsePoint) { continue }
      if (Test-Stale $entry.FullName) {
        Remove-Item -LiteralPath $entry.FullName -Recurse -Force -ErrorAction SilentlyContinue
      }
    }
  }
}
function Enter-Slot([string[]]$Candidates) {
  while ($true) {
    Enter-TargetMaintenance
    try {
      Clear-StalePidLocks
    } finally { $targetMaintenance.ReleaseMutex() }
    foreach ($candidate in $Candidates) {
      Enter-TargetMaintenance
      try {
        New-Item -ItemType Directory -Path $candidate -ErrorAction Stop | Out-Null
        Set-Content -LiteralPath (Join-Path $candidate 'owner.txt') -Value $me -Encoding ASCII
        return $candidate
      } catch {
        if (Test-Stale $candidate) { Remove-Item -LiteralPath $candidate -Recurse -Force -ErrorAction SilentlyContinue }
      } finally { $targetMaintenance.ReleaseMutex() }
    }
    Start-Sleep -Seconds 15
  }
}
function Exit-Slot([string]$Lock) {
  Enter-TargetMaintenance
  try {
    $text = Get-Content -LiteralPath (Join-Path $Lock 'owner.txt') -Raw -ErrorAction SilentlyContinue
    if ($text -and $text.Trim() -eq $me) { Remove-Item -LiteralPath $Lock -Recurse -Force -ErrorAction SilentlyContinue }
  } finally { $targetMaintenance.ReleaseMutex() }
}
function Get-TargetFreeBytes {
  # DriveInfo is recreated for each probe: free space can change while waiting for a slot or pruning.
  $drive = New-Object IO.DriveInfo ([IO.Path]::GetPathRoot([IO.Path]::GetFullPath($targetRoot)))
  return $drive.AvailableFreeSpace
}
function Assert-PlainTargetPath([string]$Path) {
  $root = [IO.Path]::GetFullPath($targetRoot).TrimEnd([char[]]'\/')
  $full = [IO.Path]::GetFullPath($Path)
  if ($full -ne $root -and -not $full.StartsWith($root + '\', [StringComparison]::OrdinalIgnoreCase)) {
    throw "path outside target root: $full"
  }
  # Inspect ancestors too: a plain child inside a junction is still outside the intended tree.
  $part = $full
  while ($part) {
    if (Test-Path -LiteralPath $part) {
      if ((Get-Item -LiteralPath $part -Force).Attributes -band [IO.FileAttributes]::ReparsePoint) {
        throw "reparse point: $part"
      }
    }
    $part = Split-Path -Parent $part
  }
}
function Get-TargetTree([string]$Path) {
  $pending = New-Object 'Collections.Generic.Stack[string]'
  $directories = New-Object 'Collections.Generic.List[string]'
  $files = New-Object 'Collections.Generic.List[string]'
  $pending.Push($Path)
  $latest = [DateTime]::MinValue
  $size = [long]0
  while ($pending.Count -gt 0) {
    $directory = $pending.Pop()
    Assert-PlainTargetPath $directory
    $item = Get-Item -LiteralPath $directory -Force
    if ($item.LastWriteTimeUtc -gt $latest) { $latest = $item.LastWriteTimeUtc }
    $directories.Add($directory)
    foreach ($entry in Get-ChildItem -LiteralPath $directory -Force) {
      if ($entry.Attributes -band [IO.FileAttributes]::ReparsePoint) { throw "reparse point: $($entry.FullName)" }
      if ($entry.LastWriteTimeUtc -gt $latest) { $latest = $entry.LastWriteTimeUtc }
      if ($entry.PSIsContainer) { $pending.Push($entry.FullName) } else {
        $files.Add($entry.FullName)
        $size += $entry.Length
      }
    }
  }
  return [pscustomobject]@{ Path = $Path; LastWrite = $latest; Size = $size; Files = $files; Directories = $directories }
}
function Test-TargetLocked([string]$Name) {
  # Discover capped and uncapped per-PID build/test leases so active targets are never pruned.
  $locks = New-Object 'Collections.Generic.List[string]'
  foreach ($s in (@($buildLocks) + @($testLocks))) { $locks.Add($s) }
  foreach ($baseLock in @($firstLock, $firstTestLock)) {
    $lockDirectory = Split-Path -Parent $baseLock
    if (-not (Test-Path -LiteralPath $lockDirectory)) { continue }
    $lockPattern = '^' + [regex]::Escape([IO.Path]::GetFileNameWithoutExtension($baseLock)) +
      '(?:-(?:pid-)?\d+)?' + [regex]::Escape([IO.Path]::GetExtension($baseLock)) + '$'
    foreach ($entry in (Get-ChildItem -LiteralPath $lockDirectory -Directory -Force | Where-Object { $_.Name -match $lockPattern })) {
      $locks.Add($entry.FullName)
    }
  }
  foreach ($slot in $locks | Select-Object -Unique) {
    if (-not (Test-Path -LiteralPath $slot)) { continue }
    try {
      $owner = Get-Content -LiteralPath (Join-Path $slot 'owner.txt') -Raw -ErrorAction Stop
      if ($owner -match '^(\S+)\s+.*\bpid=(\d+)') {
        $ownerTicket = $Matches[1]
        if ($ownerTicket -eq $Name -and (Test-OwnerProcessAlive $owner)) { return $true }
      } else {
        # Owner publication is not atomic with mkdir. An unknown owner protects every target.
        return $true
      }
    } catch {
      if (Test-Path -LiteralPath $slot) { return $true }
    }
  }
  return $false
}
function Append-Utf8Line([string]$Path, [string]$Line) {
  [IO.File]::AppendAllText($Path, $Line + [Environment]::NewLine, [Text.UTF8Encoding]::new($false))
}
function Get-WorktreeRoot {
  if ($env:HER_WORKTREE_ROOT) { return $env:HER_WORKTREE_ROOT }
  $normalizedTarget = [IO.Path]::GetFullPath($targetRoot).TrimEnd([char[]]'\/')
  if ($normalizedTarget -ieq 'C:\her-targets') { return 'C:\her-wt' }
  return ''
}
function Test-TargetOrphaned([string]$TargetPath) {
  $name = Split-Path -Leaf $TargetPath
  if (-not $name -or $name -in @('main', 'her')) { return $false }
  $marker = Join-Path $TargetPath '.her-worktree.txt'
  if (Test-Path -LiteralPath $marker -PathType Leaf) {
    $recorded = (Get-Content -LiteralPath $marker -Raw -ErrorAction SilentlyContinue)
    if ($recorded -and $recorded.Trim()) {
      return -not (Test-Path -LiteralPath $recorded.Trim() -PathType Container)
    }
  }
  $wtRoot = Get-WorktreeRoot
  if (-not $wtRoot -or -not (Test-Path -LiteralPath $wtRoot -PathType Container)) { return $false }
  return -not (Test-Path -LiteralPath (Join-Path $wtRoot $name))
}
function Invoke-TargetPrune([double]$MinimumBytes) {
  $receipt = Join-Path $EvidenceDir "$RunName.prune.txt"
  $maxAge = if ($env:QQBOT_TARGET_MAX_AGE_DAYS) { [double]$env:QQBOT_TARGET_MAX_AGE_DAYS } else { 2.0 }
  if ([double]::IsNaN($maxAge) -or [double]::IsInfinity($maxAge) -or $maxAge -lt 0) {
    throw 'QQBOT_TARGET_MAX_AGE_DAYS must be a finite, nonnegative number'
  }
  $root = [IO.Path]::GetFullPath($targetRoot).TrimEnd([char[]]'\/')
  Assert-PlainTargetPath $root
  $ownTarget = [IO.Path]::GetFullPath((Join-Path $root $Ticket))
  $goal = $MinimumBytes + 20GB
  $wtRoot = Get-WorktreeRoot
  Append-Utf8Line $receipt "prune root=$root worktree_root=$wtRoot max_age_days=$maxAge goal_bytes=$goal"
  if (-not (Test-Path -LiteralPath $root)) { return }
  $candidates = @(
    foreach ($directory in Get-ChildItem -LiteralPath $root -Directory -Force) {
      if ($ownTarget -eq $directory.FullName -or $ownTarget.StartsWith($directory.FullName + '\', [StringComparison]::OrdinalIgnoreCase)) { continue }
      try {
        if (Test-TargetLocked $directory.Name) {
          Append-Utf8Line $receipt "skipped locked path=""$($directory.FullName)"""
          continue
        }
        $tree = Get-TargetTree $directory.FullName
        $orphaned = Test-TargetOrphaned $directory.FullName
        if ($orphaned -or (([DateTime]::UtcNow - $tree.LastWrite).TotalDays -gt $maxAge)) { $tree }
      } catch {
        Append-Utf8Line $receipt "skipped path=""$($directory.FullName)"" error=$($_.Exception.Message)"
      }
    }
  )
  foreach ($candidate in $candidates | Sort-Object LastWrite) {
    if ((Get-TargetFreeBytes) -ge $goal) { break }
    try {
      $name = Split-Path -Leaf $candidate.Path
      # Recheck after scanning/sorting: the tree may have been written or claimed in the meantime.
      if (Test-TargetLocked $name) {
        Append-Utf8Line $receipt "skipped locked path=""$($candidate.Path)"""
        continue
      }
      $tree = Get-TargetTree $candidate.Path
      $age = ([DateTime]::UtcNow - $tree.LastWrite).TotalDays
      $orphaned = Test-TargetOrphaned $candidate.Path
      if (-not $orphaned -and $age -le $maxAge) { continue }
      # Never use recursive deletion: PS 5.1 can traverse junctions. Delete checked leaves then empty parents.
      foreach ($file in $tree.Files) {
        Assert-PlainTargetPath $file
        [IO.File]::SetAttributes($file, [IO.FileAttributes]::Normal)
        [IO.File]::Delete($file)
      }
      for ($index = $tree.Directories.Count - 1; $index -ge 0; $index--) {
        $directory = $tree.Directories[$index]
        Assert-PlainTargetPath $directory
        [IO.Directory]::Delete($directory, $false)
      }
      $reason = if ($orphaned) { 'orphan' } else { 'age' }
      Append-Utf8Line $receipt "removed path=""$($tree.Path)"" size_bytes=$($tree.Size) age_days=$([math]::Round($age, 3)) reason=$reason"
    } catch {
      Append-Utf8Line $receipt "failed path=""$($candidate.Path)"" size_bytes=$($candidate.Size) age_days=$([math]::Round(([DateTime]::UtcNow - $candidate.LastWrite).TotalDays, 3)) error=$($_.Exception.Message)"
    }
  }
}
function Test-TargetDisk {
  $diskReceipt = Join-Path $EvidenceDir "$RunName.disk.txt"
  Enter-TargetMaintenance
  try {
    $minimum = if ($env:QQBOT_MIN_FREE_GB) { [double]$env:QQBOT_MIN_FREE_GB } else { 40.0 }
    if ([double]::IsNaN($minimum) -or [double]::IsInfinity($minimum) -or $minimum -lt 0) {
      throw 'QQBOT_MIN_FREE_GB must be a finite, nonnegative number'
    }
    Assert-PlainTargetPath ([IO.Path]::GetFullPath($targetRoot))
    $free = Get-TargetFreeBytes
    if ($free -ge ($minimum * 1GB)) { return $true }
    Invoke-TargetPrune ($minimum * 1GB)
    $free = Get-TargetFreeBytes
    if ($free -ge ($minimum * 1GB)) { return $true }
    $message = "Cargo refused: target root '$targetRoot' has $([math]::Round($free / 1GB, 2)) GiB free; requires $minimum GiB (QQBOT_MIN_FREE_GB). Free space or allow old targets to be pruned. Exit 123."
  } catch {
    $message = "Cargo refused: cannot check target disk '$targetRoot': $($_.Exception.Message). Exit 123."
  } finally { $targetMaintenance.ReleaseMutex() }
  Append-Utf8Line $diskReceipt $message
  [Console]::Error.WriteLine($message)
  return $false
}
# Runs one cargo command line inside a held slot; returns its exit code as a string ('124' when it ran past
# $TimeoutMinutes and its own process tree was stopped, so a hung test cannot hold a slot).
# $Cpus holds one affinity mask, or one per slot in $Slots order.
function Invoke-Cargo([string[]]$Slots, [string]$Line, [long[]]$Cpus, [Diagnostics.ProcessPriorityClass]$Priority, [string]$Out, [string]$Err, [int]$TimeoutMinutes, [string]$SlotReceipt) {
  $lock = Enter-Slot $Slots
  $slotIdx = [array]::IndexOf($Slots, $lock)
  $mask = if ($slotIdx -ge 0 -and $slotIdx -lt $Cpus.Count) { $Cpus[$slotIdx] } else { [long]0 }
  if ($SlotReceipt) {
    $cpuLabel = if ($mask -gt 0) { '0x{0:X}' -f $mask } else { 'all' }
    Set-Content -LiteralPath $SlotReceipt -Value "$lock cpus=$cpuLabel" -Encoding ASCII
  }
  try {
    if (-not (Test-TargetDisk)) {
      Set-Content -LiteralPath $Out -Value '' -Encoding ASCII
      [IO.File]::WriteAllText($Err, [IO.File]::ReadAllText((Join-Path $EvidenceDir "$RunName.disk.txt")), [Text.UTF8Encoding]::new($false))
      return '123'
    }
    $env:CARGO_HOME = Join-Path $env:USERPROFILE '.cargo'
    $env:CARGO_TARGET_DIR = Join-Path $targetRoot $Ticket
    [IO.Directory]::CreateDirectory($env:CARGO_TARGET_DIR) | Out-Null
    [IO.File]::WriteAllText((Join-Path $env:CARGO_TARGET_DIR '.her-worktree.txt'), [IO.Path]::GetFullPath($WorkTree), [Text.UTF8Encoding]::new($false))
    $cargo = Join-Path $env:USERPROFILE '.cargo\bin\cargo.exe'
    $cmd = '"' + $vcvars + '" >nul && "' + $cargo + '" +stable-x86_64-pc-windows-msvc ' + $Line
    $p = Start-Process -FilePath 'cmd.exe' -ArgumentList @('/d', '/s', '/c', '"' + $cmd + '"') -WorkingDirectory (Join-Path $WorkTree $Crate) `
      -WindowStyle Hidden -PassThru -RedirectStandardOutput $Out -RedirectStandardError $Err
    $null = $p.Handle
    # vcvars64.bat runs for about a second before cargo starts, so cargo and everything below it inherit these.
    if ($mask -gt 0) { try { $p.ProcessorAffinity = [IntPtr]$mask } catch { } }
    try { $p.PriorityClass = $Priority } catch { }
    if (-not $p.WaitForExit($TimeoutMinutes * 60000)) {
      & taskkill.exe /PID $p.Id /T /F | Out-Null
      $p.WaitForExit()
      Add-Content -LiteralPath $exitFile.Replace('.exit.txt', '.timeout.txt') -Value "stopped after $TimeoutMinutes min: $Line" -Encoding ASCII
      return '124'
    }
    return [string]$p.ExitCode
  } finally { Exit-Slot $lock }
}

function Write-CompactTail([string]$StdoutPath, [string]$StderrPath) {
  $readNonEmpty = {
    param([string]$Path)
    if (-not (Test-Path -LiteralPath $Path)) { return @() }
    try {
      $rawLines = [IO.File]::ReadAllLines($Path, [Text.UTF8Encoding]::new($false))
      return @($rawLines | Where-Object { $_ -and $_.Trim().Length -gt 0 })
    } catch {
      return @()
    }
  }
  $outLines = @(& $readNonEmpty $StdoutPath)
  $errLines = @(& $readNonEmpty $StderrPath)
  $allLines = @($outLines + $errLines)
  $selected = New-Object 'Collections.Generic.List[string]'
  $seen = New-Object 'Collections.Generic.HashSet[string]'
  foreach ($pattern in @('test result:', 'FAILED|error\[')) {
    foreach ($line in $allLines) {
      if ($selected.Count -ge 15) { break }
      if ($line -match $pattern -and $seen.Add($line)) {
        $selected.Add($line)
      }
    }
    if ($selected.Count -ge 15) { break }
  }
  if ($selected.Count -lt 15 -and $errLines.Count -gt 0) {
    $remaining = 15 - $selected.Count
    $tailErr = New-Object 'Collections.Generic.List[string]'
    for ($i = $errLines.Count - 1; $i -ge 0 -and $tailErr.Count -lt $remaining; $i--) {
      $line = $errLines[$i]
      if ($seen.Add($line)) { $tailErr.Add($line) }
    }
    for ($i = $tailErr.Count - 1; $i -ge 0; $i--) {
      $selected.Add($tailErr[$i])
    }
  }
  if ($selected.Count -eq 0 -and $outLines.Count -gt 0) {
    $start = [Math]::Max(0, $outLines.Count - 15)
    for ($i = $start; $i -lt $outLines.Count; $i++) {
      $selected.Add($outLines[$i])
    }
  }
  foreach ($line in $selected) {
    [Console]::Out.WriteLine($line)
  }
}

$code = 'unknown'
try {
  $sub, $rest = $Cargo.Trim() -split '\s+', 2
  if ($null -eq $rest) { $rest = '' }
  [Console]::Out.WriteLine("cargo-slot: started $sub in $Crate -> $stderr")
  $full = if ($sub -eq 'fmt') { "$sub $rest".Trim() } else { "$sub --offline -j $jobs $rest".Trim() }
  $compileOnly = $sub -eq 'test' -and (" $rest " -match '\s--no-run\s')
  if ($sub -in @('test', 'run') -and -not $compileOnly) {
    # Compile step: the same selection without the test binary's or program's own arguments (after `--`).
    $head = ($rest -split '(^|\s)--(\s|$)', 2)[0].Trim()
    $compile = if ($sub -eq 'test') { "test --offline -j $jobs --no-run $head" } else { "build --offline -j $jobs $head" }
    $code = Invoke-Cargo $buildLocks $compile.Trim() $buildCpus ([Diagnostics.ProcessPriorityClass]::BelowNormal) $buildLog "$buildLog.err" $buildTimeout
    if ($code -eq '0') {
      $code = Invoke-Cargo $testLocks $full $testCpus ([Diagnostics.ProcessPriorityClass]::Normal) $stdout $stderr $testTimeout (Join-Path $EvidenceDir "$RunName.slot.txt")
    } else {
      Copy-Item -LiteralPath "$buildLog.err" -Destination $stderr -Force
      Set-Content -LiteralPath $stdout -Value '' -Encoding ASCII
    }
  } else {
    $code = Invoke-Cargo $buildLocks $full $buildCpus ([Diagnostics.ProcessPriorityClass]::BelowNormal) $stdout $stderr $buildTimeout
  }
} finally {
  Set-Content -LiteralPath $exitFile -Value $code -Encoding ASCII
  $targetMaintenance.Dispose()
}
Write-CompactTail $stdout $stderr
if ($ExpectFail -and $code -eq '0') {
  [Console]::Error.WriteLine("cargo-slot: -ExpectFail was set but command exited 0 (non-red receipt)")
  exit 1
}
if ($code -ne '0' -and -not $ExpectFail -and $code -notin @('123', '124')) {
  [Console]::Error.WriteLine("cargo-slot: '$sub' exited $code (see $stderr)")
}
if ($code -match '^\d+$') { exit [int]$code } else { exit 1 }
