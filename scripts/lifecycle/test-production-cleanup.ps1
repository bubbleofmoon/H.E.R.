# Native Windows behavioral rehearsal for scripts\production-cleanup.ps1 (#127).
# Runs strictly inside a new temporary folder (-FixtureRoot); never touches C:\qqbot or any live production path.
# Ends with "PASS production cleanup rehearsal" or throws / exits 1.
[CmdletBinding()]
param(
  [string]$CliPath = '',
  [string]$Candidate = '',
  [Parameter(Mandatory = $true)][string]$FixtureRoot,
  [switch]$KeepFixture
)
$ErrorActionPreference = 'Stop'
if ($PSVersionTable.PSVersion.Major -ne 5 -or $PSVersionTable.PSVersion.Minor -ne 1) {
  throw 'Run the rehearsal in Windows PowerShell 5.1.'
}

$cleanupScript = Join-Path $PSScriptRoot '..\production-cleanup.ps1'
$powershell = Join-Path $env:WINDIR 'System32\WindowsPowerShell\v1.0\powershell.exe'

if ($Candidate) {
  $Candidate = [IO.Path]::GetFullPath($Candidate).TrimEnd('\')
  $cli = Join-Path $Candidate 'her-cli.exe'
  $herExe = Join-Path $Candidate 'her.exe'
} elseif ($CliPath) {
  $cli = [IO.Path]::GetFullPath($CliPath)
  $herExe = Join-Path (Split-Path -Parent $cli) 'her.exe'
} elseif ($env:HER_TEST_CLI) {
  $cli = [IO.Path]::GetFullPath($env:HER_TEST_CLI)
  $herExe = Join-Path (Split-Path -Parent $cli) 'her.exe'
} else {
  $cli = 'C:\her-targets\127\debug\her-cli.exe'
  $herExe = 'C:\her-targets\127\debug\her.exe'
}
if (-not (Test-Path -LiteralPath $cli -PathType Leaf)) { throw ('her-cli.exe not found at ' + $cli) }
if (-not (Test-Path -LiteralPath $herExe -PathType Leaf)) { $herExe = $cli }

$F = [IO.Path]::GetFullPath($FixtureRoot).TrimEnd('\')
$temp = [IO.Path]::GetFullPath([IO.Path]::GetTempPath()).TrimEnd('\') + '\'
if (-not $F.StartsWith($temp, [StringComparison]::OrdinalIgnoreCase) -or (Test-Path -LiteralPath $F)) {
  throw 'FixtureRoot must be a new folder under the temporary folder.'
}
function Test-FixturePlace([string]$Path) {
  $step = Split-Path -Parent ([IO.Path]::GetFullPath($Path).TrimEnd('\'))
  while ($step.Length -gt $temp.TrimEnd('\').Length) {
    $item = Get-Item -LiteralPath $step -Force -ErrorAction SilentlyContinue
    if ($null -ne $item -and ($item.Attributes -band [IO.FileAttributes]::ReparsePoint)) { return $false }
    $step = Split-Path -Parent $step
  }
  return $true
}
if (-not (Test-FixturePlace $F)) { throw 'FixtureRoot must not lie behind a junction or link under the temporary folder.' }

$savedInstallRoot = $env:HER_INSTALL_ROOT
$savedScheduler = $env:HER_TASK_SCHEDULER_FILE
Remove-Item -Path Env:HER_INSTALL_ROOT -ErrorAction SilentlyContinue
Remove-Item -Path Env:HER_TASK_SCHEDULER_FILE -ErrorAction SilentlyContinue

if (-not ('HerCleanup127RehearsalNative' -as [type])) {
  Add-Type -TypeDefinition @'
using System;
using System.ComponentModel;
using System.IO;
using System.Runtime.InteropServices;
using Microsoft.Win32.SafeHandles;
public static class HerCleanup127RehearsalNative {
  [StructLayout(LayoutKind.Sequential)] struct Overlapped { public UIntPtr Internal; public UIntPtr InternalHigh; public uint Offset; public uint OffsetHigh; public IntPtr Event; }
  [DllImport("kernel32.dll", SetLastError = true, CharSet = CharSet.Unicode)] static extern SafeFileHandle CreateFile(string name, uint access, uint share, IntPtr security, uint disposition, uint flags, IntPtr template);
  [DllImport("kernel32.dll", SetLastError = true)] static extern bool LockFileEx(SafeFileHandle file, uint flags, uint reserved, uint low, uint high, ref Overlapped overlapped);
  public static SafeFileHandle HoldLock(string path) {
    const uint GenericRead = 1u << 31;
    const uint GenericWrite = 1u << 30;
    const uint ShareAll = 1u | 2u | 4u;
    const uint OpenAlways = 4;
    SafeFileHandle h = CreateFile(path, GenericRead | GenericWrite, ShareAll, IntPtr.Zero, OpenAlways, 0, IntPtr.Zero);
    if (h.IsInvalid) throw new Win32Exception(Marshal.GetLastWin32Error());
    Overlapped ov = new Overlapped();
    if (!LockFileEx(h, 3, 0, 1, 0, ref ov)) {
      int err = Marshal.GetLastWin32Error();
      h.Dispose();
      throw new Win32Exception(err);
    }
    return h;
  }
}
'@
}

$boundary = Join-Path $temp ('her-127-boundary-' + [guid]::NewGuid().ToString('N'))
$root = Join-Path $F 'qqbot'
$quarantine = Join-Path $F 'qqbot-quarantine'
$archive = Join-Path $F 'qqbot-archive'
$profileFolder = Join-Path $F 'profile''x'
$dshHome = Join-Path $profileFolder '.dsh'
$oldRuntime = Join-Path $F 'qqbot-rust'
$oldRelay = Join-Path $F 'her-orch\relay'
$evidence = Join-Path $F 'evidence'
$moveInvDir = Join-Path $F 'move-67-inventory'
$goFolder = Join-Path $F 'go'
$herScheduler = Join-Path $F 'scheduler\her-task.xml'
$guidTag = [guid]::NewGuid().ToString('N')
$legacyTask1 = 'HER-Test-127-' + $guidTag + '-qqbot-old'
$legacyTask2 = 'HER-Test-127-' + $guidTag + '-relay'
$registeredTasks = @()
$passed = $false

function Write-Fixture([string]$Path, [string]$Text) {
  [void][IO.Directory]::CreateDirectory([IO.Path]::GetDirectoryName($Path))
  [IO.File]::WriteAllText($Path, $Text, [Text.UTF8Encoding]::new($false))
}
function Write-FixtureJson([string]$Path, $Value) {
  Write-Fixture $Path (($Value | ConvertTo-Json -Depth 20) + "`r`n")
}
function Write-GoFile([string]$Line) {
  $path = Join-Path $goFolder ('go-' + [guid]::NewGuid().ToString('N') + '.txt')
  Write-Fixture $path ($Line + "`r`n")
  return $path
}
function Get-FileSha([string]$Path) {
  return (Get-FileHash -Algorithm SHA256 -LiteralPath $Path).Hash.ToLowerInvariant()
}
function Get-TreeHash([string]$Folder) {
  $base = [IO.Path]::GetFullPath($Folder).TrimEnd('\')
  $lines = [Collections.Generic.List[string]]::new()
  $pending = [Collections.Generic.Stack[string]]::new()
  $pending.Push($base)
  while ($pending.Count -gt 0) {
    foreach ($item in [IO.DirectoryInfo]::new($pending.Pop()).GetFileSystemInfos()) {
      $rel = $item.FullName.Substring($base.Length)
      if ($item.Attributes -band [IO.FileAttributes]::ReparsePoint) {
        $lines.Add('L ' + $rel + ' ' + [string]@((Get-Item -LiteralPath $item.FullName -Force).Target)[0])
        continue
      }
      if ($item -is [IO.DirectoryInfo]) { $lines.Add('D ' + $rel); $pending.Push($item.FullName); continue }
      $lines.Add('F ' + $rel + ' ' + (Get-FileSha $item.FullName))
    }
  }
  return ((@($lines | Sort-Object)) -join "`n")
}
function Invoke-Cleanup([string[]]$Arguments, [string]$Name, [string]$InputText = '') {
  $log = Join-Path $F ('run-' + $Name + '.log')
  $flags = @('-NoProfile', '-NonInteractive', '-ExecutionPolicy', 'Bypass', '-File', $cleanupScript)
  $previous = $ErrorActionPreference
  $ErrorActionPreference = 'Continue'
  try {
    if ($InputText) { $InputText | & $powershell @flags @Arguments *> $log }
    else { & $powershell @flags @Arguments *> $log }
    $code = $LASTEXITCODE
  } finally { $ErrorActionPreference = $previous }
  Write-Host ('  ' + $Name + ' -> exit ' + $code)
  return [pscustomobject]@{ Code = $code; Text = [IO.File]::ReadAllText($log); Name = $Name }
}
function Assert-True([bool]$Condition, [string]$Message) {
  if (-not $Condition) { throw ('FAIL ' + $Message) }
}
function Assert-Run($Run, [int]$Code, [string]$Substring, [string]$Scenario) {
  if ($Run.Code -ne $Code -or $Run.Text.IndexOf($Substring, [StringComparison]::OrdinalIgnoreCase) -lt 0) {
    throw ('FAIL ' + $Scenario + ': exit ' + $Run.Code + ' (expected ' + $Code + ') or output lacks "' + $Substring + '"')
  }
}
function Remove-FixtureTree([string]$Folder) {
  if (-not (Test-Path -LiteralPath $Folder)) { return $true }
  $pending = [Collections.Generic.Stack[string]]::new()
  $pending.Push($Folder)
  $links = [Collections.Generic.List[string]]::new()
  while ($pending.Count -gt 0) {
    foreach ($item in [IO.DirectoryInfo]::new($pending.Pop()).GetFileSystemInfos()) {
      if ($item.Attributes -band [IO.FileAttributes]::ReparsePoint) { $links.Add($item.FullName); continue }
      if ($item -is [IO.DirectoryInfo]) { $pending.Push($item.FullName) }
    }
  }
  foreach ($l in $links) {
    $it = Get-Item -LiteralPath $l -Force
    if ($it -is [IO.DirectoryInfo]) { [IO.Directory]::Delete($l) } else { [IO.File]::Delete($l) }
  }
  Remove-Item -LiteralPath $Folder -Recurse -Force
  return $true
}

try {
  [void][IO.Directory]::CreateDirectory($F)
  $prevPref = $ErrorActionPreference
  $ErrorActionPreference = 'Continue'
  try {
    $null = & $cli install-root check-development --runtime-root $F --install-root $boundary 2>&1
    if ($LASTEXITCODE -ne 0) { throw 'check-development refused fixture root' }
  } finally { $ErrorActionPreference = $prevPref }

  # Scenario S0: Pure SelfTest
  Write-Host 'scenario S0 SelfTest'
  $s0 = Invoke-Cleanup @('-Mode', 'SelfTest') 'S0'
  Assert-Run $s0 0 'PASS self-test:' 'S0'

  # Build synthetic post-#67 install root + legacy artifacts
  $relDir = Join-Path $root 'releases\main-abc123'
  [void][IO.Directory]::CreateDirectory($relDir)
  Copy-Item -LiteralPath $cli -Destination (Join-Path $relDir 'her-cli.exe')
  Copy-Item -LiteralPath $herExe -Destination (Join-Path $relDir 'her.exe')
  Copy-Item -LiteralPath $cli -Destination (Join-Path $root 'herupdate.exe')
  $currentLink = Join-Path $root 'current'
  [void](New-Item -ItemType Junction -Path $currentLink -Target $relDir)

  [void][IO.Directory]::CreateDirectory((Join-Path $root 'deps\relay'))
  [void][IO.Directory]::CreateDirectory((Join-Path $root 'backups'))
  Write-Fixture (Join-Path $root 'backups\live-backup.zip') 'live-zip-payload'
  $liveZipSha = Get-FileSha (Join-Path $root 'backups\live-backup.zip')

  [void][IO.Directory]::CreateDirectory((Join-Path $root 'runtime\config'))
  [void][IO.Directory]::CreateDirectory((Join-Path $root 'runtime\data\locks'))
  [void][IO.Directory]::CreateDirectory((Join-Path $root 'runtime\user\dsh\bundles\qq-mode-console'))
  Write-Fixture (Join-Path $root 'runtime\data\memory.db') 'live-memory-db'
  Write-FixtureJson (Join-Path $root 'runtime\config\config.json') ([ordered]@{
    consolePort = 39001
    backup = [ordered]@{ dir = (Join-Path $root 'backups') }
  })
  Write-FixtureJson (Join-Path $root 'runtime\dependencies.json') ([ordered]@{
    onebot = 'http://127.0.0.1:39002'
    model = 'http://127.0.0.1:39003'
  })
  Write-Fixture (Join-Path $root 'runtime\user\dsh\bundles\qq-mode-console\package.json') '{"name":"qq-mode-console"}'

  # Register rehearsal HER task XML via her-cli install
  $env:HER_TASK_SCHEDULER_FILE = $herScheduler
  $ErrorActionPreference = 'Continue'
  try {
    $null = & $cli install --install-root $root 2>&1
    if ($LASTEXITCODE -ne 0) { throw 'her-cli install failed for rehearsal scheduler file' }
  } finally { $ErrorActionPreference = 'Stop' }

  # Legacy items to quarantine/archive/delete
  Write-Fixture (Join-Path $root 'data\memory.db') 'old-root-data-memory-db-unique'
  $oldDataSha = Get-FileSha (Join-Path $root 'data\memory.db')
  Write-Fixture (Join-Path $root 'qq-bridge\plugins\qq-mode-console\index.js') 'console.log(1);'
  Write-Fixture (Join-Path $root 'SnowLuma\config\snowluma.json') '{"legacy":true}'
  Write-Fixture (Join-Path $dshHome 'secret.json') '{"token":"fixture"}'
  Write-Fixture (Join-Path $root 'move-67-attempt-1\runtime\data\memory.db') 'attempt-unique-memory-db'
  Write-Fixture (Join-Path $root 'move-67-attempt-1\runtime\data\memory.db-wal') 'attempt-unique-memory-wal'
  Write-Fixture (Join-Path $root 'move-67-attempt-1\backups\unique-attempt-backup.zip') 'attempt-unique-backup-zip'
  $attMemSha = Get-FileSha (Join-Path $root 'move-67-attempt-1\runtime\data\memory.db')
  $attWalSha = Get-FileSha (Join-Path $root 'move-67-attempt-1\runtime\data\memory.db-wal')
  $attZipSha = Get-FileSha (Join-Path $root 'move-67-attempt-1\backups\unique-attempt-backup.zip')

  # External originals
  Write-Fixture (Join-Path $oldRuntime 'runtimes\prod\marker.txt') 'old-runtime'
  Write-Fixture (Join-Path $oldRelay 'cliproxy\config.yaml') 'port: 39004'

  # Grant Users:R on a sensitive child file to verify Protect-TreeDescendants hardens child ACLs on same-volume move
  $usersSid = [Security.Principal.SecurityIdentifier]::new('S-1-5-32-545')
  $snowCfg = Join-Path $root 'SnowLuma\config\snowluma.json'
  $fsAcl = [IO.File]::GetAccessControl($snowCfg)
  $fsAcl.AddAccessRule([Security.AccessControl.FileSystemAccessRule]::new($usersSid, [Security.AccessControl.FileSystemRights]::Read, [Security.AccessControl.AccessControlType]::Allow))
  [IO.File]::SetAccessControl($snowCfg, $fsAcl)

  # Valid #67 move inventory dir (with CRLF-only empty bundle references)
  Write-FixtureJson (Join-Path $moveInvDir 'inventory.json') ([ordered]@{
    Root = $root
    BridgeRoot = (Join-Path $root 'qq-bridge')
    OtherBundleReferences = 0
  })
  Write-Fixture (Join-Path $moveInvDir 'dsh-other-bundle-references.txt') "`r`n"

  $baseArgs = @(
    '-Rehearsal',
    '-InstallRoot', $root,
    '-QuarantineRoot', $quarantine,
    '-ArchiveRoot', $archive,
    '-ProfileFolder', $profileFolder,
    '-MoveInventoryDir', $moveInvDir,
    '-OldRuntimeFolder', $oldRuntime,
    '-OldRelayFolder', $oldRelay,
    '-EvidenceRoot', $evidence,
    '-CliPath', $cli
  )

  # S1: Blocker and refusal checks
  Write-Host 'scenario S1 Blockers & Refusals'
  $s1Temp = Invoke-Cleanup @('-Rehearsal', '-Mode', 'Inventory', '-InstallRoot', ($temp.TrimEnd('\')), '-ProfileFolder', $profileFolder, '-EvidenceRoot', $evidence, '-CliPath', $cli) 'S1-temp-root'
  Assert-Run $s1Temp 1 'strictly inside the temporary folder' 'S1-temp-root'

  Remove-Item -LiteralPath (Join-Path $root 'runtime\config\config.json') -Force -ErrorAction SilentlyContinue
  Write-FixtureJson (Join-Path $root 'runtime\config\config.json') ([ordered]@{ consolePort = 39001; backup = [ordered]@{ dir = (Join-Path $root 'backups') }; legacy = $oldRuntime })
  $s1LegacyCfg = Invoke-Cleanup ($baseArgs + @('-Mode', 'Inventory')) 'S1-legacy-config'
  Assert-Run $s1LegacyCfg 1 'runtime\config\config.json still references a legacy path' 'S1-legacy-config'
  Write-FixtureJson (Join-Path $root 'runtime\config\config.json') ([ordered]@{ consolePort = 39001; backup = [ordered]@{ dir = (Join-Path $root 'backups') } })

  [IO.Directory]::Delete($currentLink)
  try {
    $s1MissingCurrent = Invoke-Cleanup ($baseArgs + @('-Mode', 'Inventory')) 'S1-missing-current'
    Assert-Run $s1MissingCurrent 1 'current junction is missing or not a reparse point' 'S1-missing-current'
  } finally {
    [void](New-Item -ItemType Junction -Path $currentLink -Target $relDir)
  }

  $pendingNext = Join-Path $root '.current-next'
  [void](New-Item -ItemType Junction -Path $pendingNext -Target $relDir)
  try {
    $s1Next = Invoke-Cleanup ($baseArgs + @('-Mode', 'Inventory')) 'S1-handover-pending'
    Assert-Run $s1Next 1 'handover pending link exists' 'S1-handover-pending'
  } finally { [IO.Directory]::Delete($pendingNext) }

  $lockPath = Join-Path $root 'runtime\data\locks\update-restore.lock'
  $held = [HerCleanup127RehearsalNative]::HoldLock($lockPath)
  try {
    $s1Lock = Invoke-Cleanup ($baseArgs + @('-Mode', 'Inventory')) 'S1-update-lock'
    Assert-Run $s1Lock 1 'update-restore.lock is locked' 'S1-update-lock'
  } finally { $held.Dispose() }

  # Standalone empty bundle references without inventory.json must be rejected
  $badInvDir = Join-Path $F 'bad-inv'
  Write-Fixture (Join-Path $badInvDir 'dsh-other-bundle-references.txt') ''
  $s1BadInv = Invoke-Cleanup (@(
    '-Rehearsal', '-Mode', 'Inventory', '-InstallRoot', $root, '-QuarantineRoot', $quarantine,
    '-ArchiveRoot', $archive, '-ProfileFolder', $profileFolder, '-MoveInventoryDir', $badInvDir,
    '-OldRuntimeFolder', $oldRuntime, '-OldRelayFolder', $oldRelay, '-EvidenceRoot', $evidence, '-CliPath', $cli
  )) 'S1-bad-inv'
  Assert-Run $s1BadInv 1 'must contain both inventory.json and dsh-other-bundle-references.txt' 'S1-bad-inv'

  # Populated dsh-other-bundle-references.txt requires -BundleDispositionsFile
  Write-FixtureJson (Join-Path $moveInvDir 'inventory.json') ([ordered]@{
    Root = $root
    BridgeRoot = (Join-Path $root 'qq-bridge')
    OtherBundleReferences = 1
  })
  Write-Fixture (Join-Path $moveInvDir 'dsh-other-bundle-references.txt') "state\fixture-index.json`r`n"
  $s1Unsettled = Invoke-Cleanup ($baseArgs + @('-Mode', 'Inventory')) 'S1-bundle-unsettled'
  Assert-Run $s1Unsettled 1 'supply -BundleDispositionsFile' 'S1-bundle-unsettled'

  $dispFile = Join-Path $F 'bundle-dispositions.json'
  Write-FixtureJson $dispFile ([ordered]@{ 'state\fixture-index.json' = 'settled-offline' })
  $s1Settled = Invoke-Cleanup ($baseArgs + @('-Mode', 'Inventory', '-BundleDispositionsFile', $dispFile)) 'S1-bundle-settled'
  Assert-Run $s1Settled 0 'INVENTORY: 0 blockers' 'S1-bundle-settled'

  # S1-profile-mask: verify profile'x never leaks into inventory.json or console output
  $invLog = $s1Settled.Text
  Assert-True ($invLog.IndexOf('profile''x', [StringComparison]::OrdinalIgnoreCase) -lt 0) 'S1-profile-mask: console leaked profile'
  $invJsonFiles = @(Get-ChildItem -LiteralPath $evidence -Recurse -Filter 'inventory.json' | Sort-Object -Property FullName -Descending)
  Assert-True ($invJsonFiles.Count -ge 1) 'S1-profile-mask: missing inventory.json'
  $invJsonText = [IO.File]::ReadAllText($invJsonFiles[0].FullName)
  Assert-True ($invJsonText.IndexOf('<profile>', [StringComparison]::Ordinal) -ge 0) 'S1-profile-mask: inventory.json lacks <profile>'
  Assert-True ($invJsonText.IndexOf('profile''x', [StringComparison]::OrdinalIgnoreCase) -lt 0) 'S1-profile-mask: inventory.json leaked plain profile'
  Assert-True ($invJsonText.IndexOf('u0027', [StringComparison]::OrdinalIgnoreCase) -lt 0) 'S1-profile-mask: inventory.json leaked escaped apostrophe'

  # S1-wrong-confirm: tree untouched
  $beforeTree = Get-TreeHash $root
  $s1Wrong = Invoke-Cleanup ($baseArgs + @('-Mode', 'Quarantine', '-BundleDispositionsFile', $dispFile, '-RehearsalConfirm')) 'S1-wrong-confirm' 'NOPE'
  Assert-Run $s1Wrong 1 'the owner did not confirm' 'S1-wrong-confirm'
  Assert-True ((Get-TreeHash $root) -ceq $beforeTree) 'S1-wrong-confirm: install root changed'

  # Register rehearsal legacy tasks (one disabled, one enabled -> Inventory/Delete must refuse enabled!)
  $action = New-ScheduledTaskAction -Execute (Join-Path $env:WINDIR 'System32\cmd.exe') -Argument '/c exit 0'
  $settingsDisabled = New-ScheduledTaskSettingsSet -Disable
  $settingsEnabled = New-ScheduledTaskSettingsSet
  [void](Register-ScheduledTask -TaskName $legacyTask1 -TaskPath '\' -Action $action -Settings $settingsDisabled -Force)
  $registeredTasks += $legacyTask1
  [void](Register-ScheduledTask -TaskName $legacyTask2 -TaskPath '\' -Action $action -Settings $settingsEnabled -Force)
  $registeredTasks += $legacyTask2

  $legacyArg = $legacyTask1 + ',' + $legacyTask2
  $s1EnabledTask = Invoke-Cleanup ($baseArgs + @('-Mode', 'Inventory', '-BundleDispositionsFile', $dispFile, '-LegacyTaskNames', $legacyArg)) 'S1-enabled-task'
  Assert-Run $s1EnabledTask 1 ('legacy task ' + $legacyTask2 + ' is still enabled') 'S1-enabled-task'
  # Start legacyTask2 with a short sleeper, then disable it while running to prove disabled-with-Running-state is refused
  $sleepAction = New-ScheduledTaskAction -Execute (Join-Path $env:WINDIR 'System32\cmd.exe') -Argument '/c ping -n 20 127.0.0.1 >nul'
  [void](Register-ScheduledTask -TaskName $legacyTask2 -TaskPath '\' -Action $sleepAction -Settings $settingsEnabled -Force)
  Start-ScheduledTask -TaskName $legacyTask2 -TaskPath '\'
  Start-Sleep -Milliseconds 500
  Disable-ScheduledTask -TaskName $legacyTask2 -TaskPath '\' | Out-Null
  $t2State = (Get-ScheduledTask -TaskName $legacyTask2 -TaskPath '\').State
  if ($t2State -eq 'Running') {
    $s1RunningDisabled = Invoke-Cleanup ($baseArgs + @('-Mode', 'Inventory', '-BundleDispositionsFile', $dispFile, '-LegacyTaskNames', $legacyArg)) 'S1-disabled-running-task'
    Assert-Run $s1RunningDisabled 1 'is still enabled or running' 'S1-disabled-running-task'
    Stop-ScheduledTask -TaskName $legacyTask2 -TaskPath '\' -ErrorAction SilentlyContinue
    Start-Sleep -Milliseconds 400
  }
  [void](Register-ScheduledTask -TaskName $legacyTask2 -TaskPath '\' -Action $action -Settings $settingsDisabled -Force)

  # S2: Mid-quarantine interruption & retry with single-use OwnerGoFile
  Write-Host 'scenario S2 Quarantine interruption & retry'
  $go1 = Write-GoFile 'QUARANTINE'
  $s2Abort = Invoke-Cleanup ($baseArgs + @('-Mode', 'Quarantine', '-BundleDispositionsFile', $dispFile, '-OwnerGoFile', $go1, '-RehearsalAbortAfter', 'AfterQqBridgeMove')) 'S2-abort'
  Assert-Run $s2Abort 4 'REHEARSAL ABORT after AfterQqBridgeMove' 'S2-abort'
  Assert-True (-not (Test-Path -LiteralPath $go1)) 'S2-abort: go file not deleted'
  Assert-True (-not (Test-Path -LiteralPath (Join-Path $root 'qq-bridge'))) 'S2-abort: qq-bridge still in root'
  Assert-True (Test-Path -LiteralPath $dshHome) 'S2-abort: profile .dsh should still exist before retry'

  $partialState = @(Get-ChildItem -LiteralPath $evidence -Recurse -Filter 'state.json' | Sort-Object -Property FullName -Descending)[0].FullName
  $s2DelPartial = Invoke-Cleanup ($baseArgs + @('-Mode', 'Delete', '-StateFile', $partialState, '-LegacyTaskNames', $legacyArg)) 'S2-delete-partial'
  Assert-Run $s2DelPartial 1 'QuarantineComplete is false' 'S2-delete-partial'

  # Retry Quarantine with a fresh go file
  $go2 = Write-GoFile 'QUARANTINE'
  $s2Finish = Invoke-Cleanup ($baseArgs + @('-Mode', 'Quarantine', '-BundleDispositionsFile', $dispFile, '-OwnerGoFile', $go2)) 'S2-finish'
  Assert-Run $s2Finish 0 'QUARANTINE DONE' 'S2-finish'
  # Replaying same path fails (missing)
  $s2Replay = Invoke-Cleanup ($baseArgs + @('-Mode', 'Quarantine', '-OwnerGoFile', $go2)) 'S2-replay'
  Assert-Run $s2Replay 1 'owner go file is not there' 'S2-replay'

  $completedState = @(Get-ChildItem -LiteralPath $evidence -Recurse -Filter 'state.json' | Sort-Object -Property FullName -Descending)[0].FullName

  # S3: Verify child ACL hardening + memory/backup preservation + unarchived DB guard
  Write-Host 'scenario S3 Memory/backup preservation & ACL hardening'
  $qSnowCfg = Join-Path $quarantine 'root\SnowLuma\config\snowluma.json'
  $qAcl = Get-Acl -LiteralPath $qSnowCfg
  $qForeign = @($qAcl.Access | Where-Object { $_.IdentityReference.Translate([Security.Principal.SecurityIdentifier]).Value -eq 'S-1-5-32-545' })
  Assert-True ($qAcl.AreAccessRulesProtected -and $qForeign.Count -eq 0) 'S3: child ACL on moved sensitive file still grants Users access'
  Assert-True ((Get-FileSha (Join-Path $archive 'data\memory.db')) -ceq $oldDataSha) 'S3: archived data\memory.db missing or altered'

  # Inject an unarchived unique memory DB inside quarantine and verify Delete refuses
  $injectedDb = Join-Path $quarantine 'injected\memory-unarchived.db'
  Write-Fixture $injectedDb 'unarchived-unique-memory-db-payload'
  $goDelFail = Write-GoFile 'DELETE'
  $s3Unarchived = Invoke-Cleanup ($baseArgs + @('-Mode', 'Delete', '-StateFile', $completedState, '-OwnerGoFile', $goDelFail, '-LegacyTaskNames', $legacyArg)) 'S3-unarchived-refused'
  Assert-Run $s3Unarchived 1 'unarchived memory DB or backup archive' 'S3-unarchived-refused'
  Remove-Item -LiteralPath (Join-Path $quarantine 'injected') -Recurse -Force

  # S4: Reparse-safe deletion (nested junction + file symlink to external sentinels) + Delete completion
  Write-Host 'scenario S4 Reparse-safe Delete & legacy task unregister'
  $sentinelDir = Join-Path $F 'external-sentinel-dir'
  $sentinelFile = Join-Path $F 'external-sentinel-file.txt'
  Write-Fixture (Join-Path $sentinelDir 'keep.txt') 'sentinel-dir-content'
  Write-Fixture $sentinelFile 'sentinel-file-content'
  $qJunction = Join-Path $quarantine 'links\dir-junction'
  [void][IO.Directory]::CreateDirectory((Split-Path -Parent $qJunction))
  [void](New-Item -ItemType Junction -Path $qJunction -Target $sentinelDir)
  $qSymFile = Join-Path $quarantine 'links\file-symlink.txt'
  try { [void](New-Item -ItemType SymbolicLink -Path $qSymFile -Target $sentinelFile -ErrorAction Stop) } catch { }

  $goDel = Write-GoFile 'DELETE'
  $s4Delete = Invoke-Cleanup ($baseArgs + @('-Mode', 'Delete', '-StateFile', $completedState, '-OwnerGoFile', $goDel, '-LegacyTaskNames', $legacyArg)) 'S4-delete'
  Assert-Run $s4Delete 0 'DELETE DONE' 'S4-delete'

  Assert-True (-not (Test-Path -LiteralPath $quarantine)) 'S4: quarantine root still exists'
  Assert-True (-not (Test-Path -LiteralPath $oldRuntime)) 'S4: oldRuntime still exists'
  Assert-True (-not (Test-Path -LiteralPath $oldRelay)) 'S4: oldRelay still exists'
  Assert-True (Test-Path -LiteralPath (Join-Path $sentinelDir 'keep.txt')) 'S4: external sentinel behind junction was deleted!'
  Assert-True ([IO.File]::ReadAllText((Join-Path $sentinelDir 'keep.txt')) -ceq 'sentinel-dir-content') 'S4: sentinel content altered'
  Assert-True (Test-Path -LiteralPath $sentinelFile) 'S4: external sentinel file was deleted!'
  Assert-True ([IO.File]::ReadAllText($sentinelFile) -ceq 'sentinel-file-content') 'S4: sentinel file content altered'
  Assert-True ((Get-FileSha (Join-Path $archive 'data\memory.db')) -ceq $oldDataSha) 'S3/S4: archived data\memory.db lost after Delete'
  Assert-True ((Get-FileSha (Join-Path $archive 'preserved\move-67-attempt-1\runtime\data\memory.db')) -ceq $attMemSha) 'S3/S4: preserved attempt memory.db lost'
  Assert-True ((Get-FileSha (Join-Path $archive 'preserved\move-67-attempt-1\runtime\data\memory.db-wal')) -ceq $attWalSha) 'S3/S4: preserved attempt memory.db-wal lost'
  Assert-True ((Get-FileSha (Join-Path $archive 'preserved\move-67-attempt-1\backups\unique-attempt-backup.zip')) -ceq $attZipSha) 'S3/S4: preserved attempt backup zip lost'
  Assert-True ((Get-FileSha (Join-Path $root 'backups\live-backup.zip')) -ceq $liveZipSha) 'S4: live backup zip lost'
  Assert-True (-not (Test-Path -LiteralPath (Join-Path $root 'qq-bridge'))) 'S4: qq-bridge still in root'
  Assert-True (-not (Test-Path -LiteralPath (Join-Path $root 'SnowLuma'))) 'S4: SnowLuma still in root'
  Assert-True (-not (Test-Path -LiteralPath (Join-Path $root 'move-67-attempt-1'))) 'S4: attempt folder still in root'
  Assert-True (Test-Path -LiteralPath (Join-Path $root 'current\her-cli.exe')) 'S4: current\her-cli.exe lost'

  foreach ($tName in @($legacyTask1, $legacyTask2)) {
    $still = @(Get-ScheduledTask -TaskPath '\' -ErrorAction SilentlyContinue | Where-Object { $_.TaskName -ceq $tName })
    Assert-True ($still.Count -eq 0) ('S5: legacy task was not unregistered: ' + $tName)
  }
  $registeredTasks = @()
  Assert-True (Test-Path -LiteralPath $herScheduler) 'S5: HER scheduler file disappeared'

  $passed = $true
  Write-Host 'PASS production cleanup rehearsal'
} finally {
  foreach ($tName in $registeredTasks) {
    Unregister-ScheduledTask -TaskName $tName -TaskPath '\' -Confirm:$false -ErrorAction SilentlyContinue
  }
  Remove-Item -Path Env:HER_TASK_SCHEDULER_FILE -ErrorAction SilentlyContinue
  Remove-Item -Path Env:HER_INSTALL_ROOT -ErrorAction SilentlyContinue
  if ($savedScheduler) { $env:HER_TASK_SCHEDULER_FILE = $savedScheduler }
  if ($savedInstallRoot) { $env:HER_INSTALL_ROOT = $savedInstallRoot }
  if ($passed -and -not $KeepFixture) {
    [void](Remove-FixtureTree $F)
  }
}
if (-not $passed) { exit 1 }
exit 0
