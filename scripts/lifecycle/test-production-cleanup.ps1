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

$fixtureRootPath = [IO.Path]::GetFullPath($FixtureRoot).TrimEnd('\')
$temp = [IO.Path]::GetFullPath([IO.Path]::GetTempPath()).TrimEnd('\') + '\'
if (-not $fixtureRootPath.StartsWith($temp, [StringComparison]::OrdinalIgnoreCase) -or (Test-Path -LiteralPath $fixtureRootPath)) {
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
if (-not (Test-FixturePlace $fixtureRootPath)) { throw 'FixtureRoot must not lie behind a junction or link under the temporary folder.' }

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
  [StructLayout(LayoutKind.Sequential)] struct Overlapped { public UIntPtr Internal; public UIntPtr InternalHigh; public uint Offset; public uint OffsetHigh; IntPtr Event; }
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
$root = Join-Path $fixtureRootPath 'qqbot'
$quarantine = Join-Path $fixtureRootPath 'qqbot-quarantine'
$archive = Join-Path $fixtureRootPath 'qqbot-archive'
$profileFolder = Join-Path $fixtureRootPath 'profile''x'
$dshHome = Join-Path $profileFolder '.dsh'
$oldRuntime = Join-Path $fixtureRootPath 'qqbot-rust'
$oldRelay = Join-Path $fixtureRootPath 'her-orch\relay'
$evidence = Join-Path $fixtureRootPath 'evidence'
$moveInvDir = Join-Path $fixtureRootPath 'move-67-inventory'
$goFolder = Join-Path $fixtureRootPath 'go'
$herScheduler = Join-Path $fixtureRootPath 'scheduler\her-task.xml'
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
function Wait-For([scriptblock]$Condition, [string]$Description, [int]$Seconds = 15) {
  $deadline = [DateTime]::UtcNow.AddSeconds($Seconds)
  while ([DateTime]::UtcNow -lt $deadline) {
    if (& $Condition) { return }
    Start-Sleep -Milliseconds 100
  }
  throw ('Timed out waiting for: ' + $Description)
}
function Invoke-Cleanup([string[]]$Arguments, [string]$Name, [string]$InputText = '') {
  $log = Join-Path $fixtureRootPath ('run-' + $Name + '.log')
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
  [void][IO.Directory]::CreateDirectory($fixtureRootPath)
  $prevPref = $ErrorActionPreference
  $ErrorActionPreference = 'Continue'
  try {
    $null = & $cli install-root check-development --runtime-root $fixtureRootPath --install-root $boundary 2>&1
    if ($LASTEXITCODE -ne 0) { throw 'check-development refused fixture root' }
  } finally { $ErrorActionPreference = $prevPref }

  # S0: Pure SelfTest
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
  # Deliberately give live runtime\data\memory.db distinct content and verify legacy identical-content DB is still archived
  Write-Fixture (Join-Path $root 'runtime\data\memory.db') 'attempt-unique-memory-db'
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

  # Legacy items + realistic .dsh bundle junction pointing into <root>\qq-bridge
  Write-Fixture (Join-Path $root 'data\memory.db') 'old-root-data-memory-db-unique'
  $oldDataSha = Get-FileSha (Join-Path $root 'data\memory.db')
  Write-Fixture (Join-Path $root 'qq-bridge\plugins\qq-mode-console\index.js') 'console.log(1);'
  Write-Fixture (Join-Path $root 'qq-bridge\config.json') '{"snowluma":{"accessToken":"fixture-bridge-secret"}}'
  [void][IO.Directory]::CreateDirectory((Join-Path $dshHome 'plugins'))
  [void](New-Item -ItemType Junction -Path (Join-Path $dshHome 'plugins\qq-mode-console') -Target (Join-Path $root 'qq-bridge\plugins\qq-mode-console'))
  Write-Fixture (Join-Path $dshHome 'secret.json') '{"token":"fixture"}'
  Write-Fixture (Join-Path $root 'SnowLuma\config\snowluma.json') '{"legacy":true}'
  Write-Fixture (Join-Path $root ' legacy') 'leading-space'
  Write-Fixture (Join-Path $root 'profile-dsh\root-item.txt') 'root-profile-dsh-collision-check'
  Write-Fixture (Join-Path $root 'move-67-attempt-1\runtime\data\memory.db') 'attempt-unique-memory-db'
  Write-Fixture (Join-Path $root 'move-67-attempt-1\runtime\data\memory.db-wal') 'attempt-unique-memory-wal'
  Write-Fixture (Join-Path $root 'move-67-attempt-1\backups\unique-attempt-backup.zip') 'attempt-unique-backup-zip'
  $attMemSha = Get-FileSha (Join-Path $root 'move-67-attempt-1\runtime\data\memory.db')
  $attWalSha = Get-FileSha (Join-Path $root 'move-67-attempt-1\runtime\data\memory.db-wal')
  $attZipSha = Get-FileSha (Join-Path $root 'move-67-attempt-1\backups\unique-attempt-backup.zip')

  # External originals
  Write-Fixture (Join-Path $oldRuntime 'runtimes\prod\marker.txt') 'old-runtime'
  Write-Fixture (Join-Path $oldRelay 'cliproxy\config.yaml') 'port: 39004'

  # Grant Users:R on sensitive child files in SnowLuma and qq-bridge to verify descendant ACL hardening
  $usersSid = [Security.Principal.SecurityIdentifier]::new('S-1-5-32-545')
  foreach ($sensitiveChild in @((Join-Path $root 'SnowLuma\config\snowluma.json'), (Join-Path $root 'qq-bridge\config.json'))) {
    $fsAcl = [IO.File]::GetAccessControl($sensitiveChild)
    $fsAcl.AddAccessRule([Security.AccessControl.FileSystemAccessRule]::new($usersSid, [Security.AccessControl.FileSystemRights]::Read, [Security.AccessControl.AccessControlType]::Allow))
    [IO.File]::SetAccessControl($sensitiveChild, $fsAcl)
  }

  # Valid #67 move inventory dir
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

  $s1Ops = Invoke-Cleanup (@($baseArgs + @('-Mode', 'Inventory', '-OldOpsFolder', 'C:\her-orch'))) 'S1-ops-overlap'
  Assert-Run $s1Ops 1 'protected ops folder' 'S1-ops-overlap'

  Write-FixtureJson (Join-Path $root 'runtime\config\config.json') ([ordered]@{ consolePort = 39001; backup = [ordered]@{ dir = (Join-Path $root 'backups') }; legacy = $oldRuntime })
  $s1LegacyCfg = Invoke-Cleanup ($baseArgs + @('-Mode', 'Inventory')) 'S1-legacy-config'
  Assert-Run $s1LegacyCfg 1 'runtime\config\config.json still references a legacy path' 'S1-legacy-config'
  Write-FixtureJson (Join-Path $root 'runtime\config\config.json') ([ordered]@{ consolePort = 39001; backup = [ordered]@{ dir = (Join-Path $root 'backups') } })

  [void][IO.Directory]::CreateDirectory((Join-Path $root 'data\backups'))
  Write-FixtureJson (Join-Path $root 'runtime\config\config.json') ([ordered]@{ consolePort = 39001; backup = [ordered]@{ dir = 'data\backups' } })
  $s1BackupData = Invoke-Cleanup ($baseArgs + @('-Mode', 'Inventory')) 'S1-backup-data'
  Assert-Run $s1BackupData 1 'backup destination overlaps required move' 'S1-backup-data'

  # Relative custom backup.dir inside root must stay in keep set and not be quarantined
  [void][IO.Directory]::CreateDirectory((Join-Path $root 'custom-backups'))
  Write-FixtureJson (Join-Path $root 'runtime\config\config.json') ([ordered]@{ consolePort = 39001; backup = [ordered]@{ dir = 'custom-backups' } })
  $s1CustomBackup = Invoke-Cleanup ($baseArgs + @('-Mode', 'Inventory')) 'S1-relative-backup-custom'
  Assert-Run $s1CustomBackup 0 'INVENTORY: 0 blockers' 'S1-relative-backup-custom'
  $invCustom = ([IO.File]::ReadAllText((@(Get-ChildItem -LiteralPath $evidence -Recurse -Filter 'inventory.json' | Sort-Object -Property FullName -Descending)[0].FullName)) | ConvertFrom-Json)
  Assert-True (@($invCustom.KeepTopLevel) -contains 'custom-backups') 'S1-relative-backup-custom: custom-backups not in KeepTopLevel'
  Assert-True (-not (@($invCustom.QuarantineItems | ForEach-Object { $_.Label }) -contains 'custom-backups')) 'S1-relative-backup-custom: custom-backups classified for quarantine!'
  Write-FixtureJson (Join-Path $root 'runtime\config\config.json') ([ordered]@{ consolePort = 39001; backup = [ordered]@{ dir = (Join-Path $root 'backups') } })
  Remove-Item -LiteralPath (Join-Path $root 'custom-backups') -Recurse -Force

  [IO.Directory]::Delete($currentLink)
  try {
    $s1MissingCurrent = Invoke-Cleanup ($baseArgs + @('-Mode', 'Inventory')) 'S1-missing-current'
    Assert-Run $s1MissingCurrent 1 'current junction is missing or not a reparse point' 'S1-missing-current'
  } finally { [void](New-Item -ItemType Junction -Path $currentLink -Target $relDir) }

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

  # F2 sessions.json check
  Write-FixtureJson (Join-Path $root 'runtime\data\sessions.json') ([ordered]@{ workspace = (Join-Path $oldRuntime 'data\agents') })
  try {
    $s1Sessions = Invoke-Cleanup ($baseArgs + @('-Mode', 'Inventory')) 'S1-sessions-f2'
    Assert-Run $s1Sessions 1 'F2 workspace check failed' 'S1-sessions-f2'
  } finally { Remove-Item -LiteralPath (Join-Path $root 'runtime\data\sessions.json') -Force }

  # Live DSH workspace link and undecodable UTF-8 file must both block Inventory
  $liveBadLink = Join-Path $root 'runtime\user\dsh\plugins\bad-link'
  [void][IO.Directory]::CreateDirectory((Split-Path -Parent $liveBadLink))
  [void](New-Item -ItemType Junction -Path $liveBadLink -Target (Join-Path $root 'qq-bridge\plugins\qq-mode-console'))
  try {
    $s1LiveLink = Invoke-Cleanup ($baseArgs + @('-Mode', 'Inventory')) 'S1-dsh-live-link'
    Assert-Run $s1LiveLink 1 'live DSH workspace contains a link to a legacy or invalid target' 'S1-dsh-live-link'
  } finally { [IO.Directory]::Delete($liveBadLink) }

  $liveBadUtf8 = Join-Path $root 'runtime\user\dsh\profiles\bad.json'
  [void][IO.Directory]::CreateDirectory((Split-Path -Parent $liveBadUtf8))
  [IO.File]::WriteAllBytes($liveBadUtf8, [byte[]](0x80, 0x81, 0xC3, 0x28))
  try {
    $s1BadUtf8 = Invoke-Cleanup ($baseArgs + @('-Mode', 'Inventory')) 'S1-dsh-bad-utf8'
    Assert-Run $s1BadUtf8 1 'live DSH workspace file could not be read as UTF-8' 'S1-dsh-bad-utf8'
  } finally { Remove-Item -LiteralPath $liveBadUtf8 -Force }

  # BOM-prefixed invalid UTF-8 must also fail strict UTF-8 decoding
  [IO.File]::WriteAllBytes($liveBadUtf8, [byte[]](0xEF, 0xBB, 0xBF, 0xFF, 0xFE))
  try {
    $s1BadUtf8Bom = Invoke-Cleanup ($baseArgs + @('-Mode', 'Inventory')) 'S1-dsh-bad-utf8-bom'
    Assert-Run $s1BadUtf8Bom 1 'live DSH workspace file could not be read as UTF-8' 'S1-dsh-bad-utf8-bom'
  } finally { Remove-Item -LiteralPath $liveBadUtf8 -Force }

  # Junction at runtime\user\dsh root itself must block Inventory
  $liveDshRoot = Join-Path $root 'runtime\user\dsh'
  $liveDshMoved = Join-Path $fixtureRootPath 'dsh-root-saved'
  [IO.Directory]::Move($liveDshRoot, $liveDshMoved)
  [void](New-Item -ItemType Junction -Path $liveDshRoot -Target $dshHome)
  try {
    $s1DshRootLink = Invoke-Cleanup ($baseArgs + @('-Mode', 'Inventory')) 'S1-dsh-root-link'
    Assert-Run $s1DshRootLink 1 'live DSH workspace root' 'S1-dsh-root-link'
  } finally {
    [IO.Directory]::Delete($liveDshRoot)
    [IO.Directory]::Move($liveDshMoved, $liveDshRoot)
  }

  # Standalone empty bundle references without inventory.json must be rejected
  $badInvDir = Join-Path $fixtureRootPath 'bad-inv'
  Write-Fixture (Join-Path $badInvDir 'dsh-other-bundle-references.txt') ''
  $s1BadInv = Invoke-Cleanup (@(
    '-Rehearsal', '-Mode', 'Inventory', '-InstallRoot', $root, '-QuarantineRoot', $quarantine,
    '-ArchiveRoot', $archive, '-ProfileFolder', $profileFolder, '-MoveInventoryDir', $badInvDir,
    '-OldRuntimeFolder', $oldRuntime, '-OldRelayFolder', $oldRelay, '-EvidenceRoot', $evidence, '-CliPath', $cli
  )) 'S1-bad-inv'
  Assert-Run $s1BadInv 1 'must contain both inventory.json and dsh-other-bundle-references.txt' 'S1-bad-inv'

  # Populated dsh-other-bundle-references.txt requires resolved disposition
  Write-FixtureJson (Join-Path $moveInvDir 'inventory.json') ([ordered]@{
    Root = $root; BridgeRoot = (Join-Path $root 'qq-bridge'); OtherBundleReferences = 1
  })
  Write-Fixture (Join-Path $moveInvDir 'dsh-other-bundle-references.txt') "state\fixture-index.json`r`n"
  $s1Unsettled = Invoke-Cleanup ($baseArgs + @('-Mode', 'Inventory')) 'S1-bundle-unsettled'
  Assert-Run $s1Unsettled 1 'supply -BundleDispositionsFile' 'S1-bundle-unsettled'

  $dispFile = Join-Path $fixtureRootPath 'bundle-dispositions.json'
  Write-FixtureJson $dispFile ([ordered]@{ 'state\fixture-index.json' = 'pending' })
  $s1PendingDisp = Invoke-Cleanup ($baseArgs + @('-Mode', 'Inventory', '-BundleDispositionsFile', $dispFile)) 'S1-pending-disposition'
  Assert-Run $s1PendingDisp 1 'must be settled/migrated/ignored/removed/replaced' 'S1-pending-disposition'

  Write-FixtureJson $dispFile ([ordered]@{ 'state\fixture-index.json' = 'settled' })
  $s1Settled = Invoke-Cleanup ($baseArgs + @('-Mode', 'Inventory', '-BundleDispositionsFile', $dispFile)) 'S1-bundle-settled'
  Assert-Run $s1Settled 0 'INVENTORY: 0 blockers' 'S1-bundle-settled'

  # Profile masking check
  Assert-True ($s1Settled.Text.IndexOf('profile''x', [StringComparison]::OrdinalIgnoreCase) -lt 0) 'S1-profile-mask: console leaked profile'
  $invJsonFiles = @(Get-ChildItem -LiteralPath $evidence -Recurse -Filter 'inventory.json' | Sort-Object -Property FullName -Descending)
  $invJsonText = [IO.File]::ReadAllText($invJsonFiles[0].FullName)
  Assert-True ($invJsonText.IndexOf('<profile>', [StringComparison]::Ordinal) -ge 0) 'S1-profile-mask: missing <profile>'
  Assert-True ($invJsonText.IndexOf('profile''x', [StringComparison]::OrdinalIgnoreCase) -lt 0) 'S1-profile-mask: leaked plain profile'
  Assert-True ($invJsonText.IndexOf('u0027', [StringComparison]::OrdinalIgnoreCase) -lt 0) 'S1-profile-mask: leaked escaped apostrophe'

  # Wrong confirmation word leaves root untouched
  $beforeTree = Get-TreeHash $root
  $s1Wrong = Invoke-Cleanup ($baseArgs + @('-Mode', 'Quarantine', '-BundleDispositionsFile', $dispFile, '-RehearsalConfirm')) 'S1-wrong-confirm' 'NOPE'
  Assert-Run $s1Wrong 1 'the owner did not confirm' 'S1-wrong-confirm'
  Assert-True ((Get-TreeHash $root) -ceq $beforeTree) 'S1-wrong-confirm: install root changed'

  # Register rehearsal legacy tasks (-Hidden so no window pops)
  $action = New-ScheduledTaskAction -Execute (Join-Path $env:WINDIR 'System32\cmd.exe') -Argument '/c exit 0'
  $settingsDisabled = New-ScheduledTaskSettingsSet -Disable -Hidden
  $settingsEnabled = New-ScheduledTaskSettingsSet -Hidden
  [void](Register-ScheduledTask -TaskName $legacyTask1 -TaskPath '\' -Action $action -Settings $settingsDisabled -Force)
  $registeredTasks += $legacyTask1
  [void](Register-ScheduledTask -TaskName $legacyTask2 -TaskPath '\' -Action $action -Settings $settingsEnabled -Force)
  $registeredTasks += $legacyTask2

  $legacyArg = $legacyTask1 + ',' + $legacyTask2
  $s1EnabledTask = Invoke-Cleanup ($baseArgs + @('-Mode', 'Inventory', '-BundleDispositionsFile', $dispFile, '-LegacyTaskNames', $legacyArg)) 'S1-enabled-task'
  Assert-Run $s1EnabledTask 1 ('legacy task ' + $legacyTask2 + ' is still enabled') 'S1-enabled-task'

  # Start sleeper task, wait deterministically for Running state, disable while running, and assert refusal
  $releaseTask = Join-Path $fixtureRootPath 'release-task'
  $waitScript = '$end = [DateTime]::UtcNow.AddMinutes(2); while (-not [IO.File]::Exists(''' + $releaseTask.Replace("'", "''") + ''') -and [DateTime]::UtcNow -lt $end) { Start-Sleep -Milliseconds 100 }'
  $encoded = [Convert]::ToBase64String([Text.Encoding]::Unicode.GetBytes($waitScript))
  $sleepAction = New-ScheduledTaskAction -Execute $powershell -Argument ('-NoProfile -WindowStyle Hidden -EncodedCommand ' + $encoded)
  [void](Register-ScheduledTask -TaskName $legacyTask2 -TaskPath '\' -Action $sleepAction -Settings $settingsEnabled -Force)
  try {
    Start-ScheduledTask -TaskName $legacyTask2 -TaskPath '\'
    Wait-For { (Get-ScheduledTask -TaskName $legacyTask2 -TaskPath '\').State -eq 'Running' } 'legacyTask2 entering Running state'
    Disable-ScheduledTask -TaskName $legacyTask2 -TaskPath '\' | Out-Null
    $s1RunningDisabled = Invoke-Cleanup ($baseArgs + @('-Mode', 'Inventory', '-BundleDispositionsFile', $dispFile, '-LegacyTaskNames', $legacyArg)) 'S1-disabled-running-task'
    Assert-Run $s1RunningDisabled 1 'is still enabled or running' 'S1-disabled-running-task'
  } finally {
    Write-Fixture $releaseTask 'done'
    Wait-For { (Get-ScheduledTask -TaskName $legacyTask2 -TaskPath '\').State -ne 'Running' } 'legacyTask2 stopping'
  }
  [void](Register-ScheduledTask -TaskName $legacyTask2 -TaskPath '\' -Action $action -Settings $settingsDisabled -Force)

  # S2: Mid-quarantine interruption (AfterQqBridgeMove) -> partial Delete refused -> resume Quarantine with -StateFile
  Write-Host 'scenario S2 Quarantine interruption & resume'
  $go1 = Write-GoFile 'QUARANTINE'
  $s2Abort = Invoke-Cleanup ($baseArgs + @('-Mode', 'Quarantine', '-BundleDispositionsFile', $dispFile, '-OwnerGoFile', $go1, '-RehearsalAbortAfter', 'AfterQqBridgeMove')) 'S2-abort'
  Assert-Run $s2Abort 4 'REHEARSAL ABORT after AfterQqBridgeMove' 'S2-abort'
  Assert-True (-not (Test-Path -LiteralPath $go1)) 'S2-abort: go file not deleted'
  Assert-True (-not (Test-Path -LiteralPath (Join-Path $root 'qq-bridge'))) 'S2-abort: qq-bridge still in root'
  Assert-True (Test-Path -LiteralPath $dshHome) 'S2-abort: profile .dsh should still exist before resume'

  $partialState = @(Get-ChildItem -LiteralPath $evidence -Recurse -Filter 'state.json' | Sort-Object -Property FullName -Descending)[0].FullName
  $s2DelPartial = Invoke-Cleanup ($baseArgs + @('-Mode', 'Delete', '-StateFile', $partialState, '-LegacyTaskNames', $legacyArg)) 'S2-delete-partial'
  Assert-Run $s2DelPartial 1 'QuarantineComplete is false' 'S2-delete-partial'

  $otherProfile = Join-Path $fixtureRootPath 'other-profile'
  [void][IO.Directory]::CreateDirectory($otherProfile)
  $wrongProfileArgs = @($baseArgs | ForEach-Object { if ($_ -eq $profileFolder) { $otherProfile } else { $_ } })
  $s2WrongProfile = Invoke-Cleanup ($wrongProfileArgs + @('-Mode', 'Quarantine', '-StateFile', $partialState, '-BundleDispositionsFile', $dispFile)) 'S2-wrong-profile'
  Assert-Run $s2WrongProfile 1 'does not match these roots' 'S2-wrong-profile'
  Assert-True (Test-Path -LiteralPath $dshHome) 'S2-wrong-profile: original profile was moved'

  # Fresh Quarantine without -StateFile refuses non-empty QuarantineRoot
  $goNoResume = Write-GoFile 'QUARANTINE'
  $s2NoResume = Invoke-Cleanup ($baseArgs + @('-Mode', 'Quarantine', '-BundleDispositionsFile', $dispFile, '-OwnerGoFile', $goNoResume)) 'S2-fresh-quarantine-refused'
  Assert-Run $s2NoResume 1 'QuarantineRoot already exists and is non-empty' 'S2-fresh-quarantine-refused'

  # Re-grant Users:R on interrupted qq-bridge child to prove resume re-hardens & verifies ACLs before QuarantineComplete
  $qBridgeCfg = Join-Path $quarantine 'qq-bridge\config.json'
  $qBridgeAcl = [IO.File]::GetAccessControl($qBridgeCfg)
  $qBridgeAcl.AddAccessRule([Security.AccessControl.FileSystemAccessRule]::new($usersSid, [Security.AccessControl.FileSystemRights]::Read, [Security.AccessControl.AccessControlType]::Allow))
  [IO.File]::SetAccessControl($qBridgeCfg, $qBridgeAcl)

  # Resume Quarantine with -StateFile (with realistic .dsh bundle junction present!)
  $go2 = Write-GoFile 'QUARANTINE'
  $s2Finish = Invoke-Cleanup ($baseArgs + @('-Mode', 'Quarantine', '-BundleDispositionsFile', $dispFile, '-StateFile', $partialState, '-OwnerGoFile', $go2)) 'S2-finish'
  Assert-Run $s2Finish 0 'QUARANTINE DONE' 'S2-finish'
  $s2Replay = Invoke-Cleanup ($baseArgs + @('-Mode', 'Quarantine', '-OwnerGoFile', $go2)) 'S2-replay'
  Assert-Run $s2Replay 1 'owner go file is not there' 'S2-replay'

  $completedState = @(Get-ChildItem -LiteralPath $evidence -Recurse -Filter 'state.json' | Sort-Object -Property FullName -Descending)[0].FullName

  # S3: Verify child ACL hardening on BOTH SnowLuma AND qq-bridge, plus non-overwriting preservation
  Write-Host 'scenario S3 Memory/backup preservation & ACL hardening'
  foreach ($qSensitive in @((Join-Path $quarantine 'root\SnowLuma\config\snowluma.json'), (Join-Path $quarantine 'qq-bridge\config.json'))) {
    $qAcl = Get-Acl -LiteralPath $qSensitive
    $qForeign = @($qAcl.Access | Where-Object { $_.IdentityReference.Translate([Security.Principal.SecurityIdentifier]).Value -eq 'S-1-5-32-545' })
    Assert-True ($qAcl.AreAccessRulesProtected -and $qForeign.Count -eq 0) ('S3: child ACL still grants Users access: ' + $qSensitive)
  }
  Assert-True ([IO.File]::ReadAllText((Join-Path $quarantine 'root\profile-dsh\root-item.txt')) -ceq 'root-profile-dsh-collision-check') 'S3: <root>\profile-dsh must quarantine under root\profile-dsh'
  Assert-True (Test-Path -LiteralPath (Join-Path $quarantine 'profile-dsh\secret.json')) 'S3: profile .dsh must quarantine under profile-dsh'

  Assert-True ([IO.File]::ReadAllText((Join-Path $quarantine 'root\ legacy')) -ceq 'leading-space') 'S3: leading-space name lost'
  # Forged traversal Label/To in state.json must fail resume BEFORE hardening any outside directory ACL
  $outsideDir = Join-Path $fixtureRootPath 'outside-escape-target'
  $outsideFile = Join-Path $outsideDir 'keep-acl.txt'
  Write-Fixture $outsideFile 'must-not-touch-acl'
  $outAcl = [IO.File]::GetAccessControl($outsideFile)
  $outAcl.AddAccessRule([Security.AccessControl.FileSystemAccessRule]::new($usersSid, [Security.AccessControl.FileSystemRights]::Read, [Security.AccessControl.AccessControlType]::Allow))
  [IO.File]::SetAccessControl($outsideFile, $outAcl)
  $badTravState = Join-Path $fixtureRootPath 'tampered-traversal-state.json'
  $travObj = [IO.File]::ReadAllText($completedState) | ConvertFrom-Json
  $travObj.Moves = @($travObj.Moves) + @([pscustomobject]@{
    Label = '..\..\outside-escape-target'
    From = (Join-Path $root 'outside-escape-target')
    To = $outsideDir
    Kind = 'quarantine'
  })
  Write-FixtureJson $badTravState $travObj
  $goTrav = Write-GoFile 'QUARANTINE'
  $s3Trav = Invoke-Cleanup ($baseArgs + @('-Mode', 'Quarantine', '-StateFile', $badTravState, '-OwnerGoFile', $goTrav)) 'S3-traversal-label-refused'
  Assert-Run $s3Trav 1 'invalid label component' 'S3-traversal-label-refused'
  $outAclAfter = Get-Acl -LiteralPath $outsideFile
  $outForeignAfter = @($outAclAfter.Access | Where-Object { $_.IdentityReference.Translate([Security.Principal.SecurityIdentifier]).Value -eq 'S-1-5-32-545' })
  Assert-True ($outForeignAfter.Count -gt 0) 'S3-traversal-label-refused: outside directory ACL was modified!'
  Assert-True ((Get-FileSha (Join-Path $archive 'data\memory.db')) -ceq $oldDataSha) 'S3: archived data\memory.db missing or altered'
  # Even though live runtime\data\memory.db matched attempt-1 memory.db bytes, legacy attempt-1 DB was still preserved!
  Assert-True ((Get-FileSha (Join-Path $archive 'preserved\move-67-attempt-1\runtime\data\memory.db')) -ceq $attMemSha) 'S3: attempt memory.db skipped (must not rely on live runtime)'

  # Inject an unrecorded unrelated file inside QuarantineRoot -> Delete must refuse!
  Write-Fixture (Join-Path $quarantine 'unrelated-owner-note.txt') 'keep-me'
  $badRootState = Join-Path $fixtureRootPath 'bad-root.json'
  $badRoot = [IO.File]::ReadAllText($completedState) | ConvertFrom-Json
  $badRoot.Moves += [pscustomobject]@{ Kind = 'quarantine'; From = (Join-Path $root 'legacy'); To = $quarantine; Label = 'legacy' }
  Write-FixtureJson $badRootState $badRoot
  $s3Root = Invoke-Cleanup ($baseArgs + @('-Mode', 'Delete', '-StateFile', $badRootState, '-LegacyTaskNames', $legacyArg)) 'S3-root-as-target'
  Assert-Run $s3Root 1 'outside QuarantineRoot' 'S3-root-as-target'
  Assert-True ([IO.File]::ReadAllText((Join-Path $quarantine 'unrelated-owner-note.txt')) -ceq 'keep-me') 'S3: unrelated file changed'
  $goDelUnrelated = Write-GoFile 'DELETE'
  $s3Unrelated = Invoke-Cleanup ($baseArgs + @('-Mode', 'Delete', '-StateFile', $completedState, '-OwnerGoFile', $goDelUnrelated, '-LegacyTaskNames', $legacyArg)) 'S3-unrelated-quarantine-file'
  Assert-Run $s3Unrelated 1 'QuarantineRoot holds an unrecorded file' 'S3-unrelated-quarantine-file'
  Remove-Item -LiteralPath (Join-Path $quarantine 'unrelated-owner-note.txt') -Force

  # Test non-overwriting preservation when an earlier preserved path exists with different bytes
  Write-Fixture (Join-Path $quarantine 'root\move-67-attempt-1\runtime\data\memory.db') 'second-distinct-memory-db'
  $distinctSha = Get-FileSha (Join-Path $quarantine 'root\move-67-attempt-1\runtime\data\memory.db')
  # Inject an unarchived memory DB inside recorded quarantine subfolder -> Delete refuses -> Quarantine -StateFile preserves as .v2 without overwriting!
  $retryDb = Join-Path $quarantine 'root\move-67-attempt-1\runtime\data\memory-retry.db'
  Write-Fixture $retryDb 'retry-unique-payload-v1'
  $retrySha1 = Get-FileSha $retryDb
  $goDelUnarchived = Write-GoFile 'DELETE'
  $s3Unarchived = Invoke-Cleanup ($baseArgs + @('-Mode', 'Delete', '-StateFile', $completedState, '-OwnerGoFile', $goDelUnarchived, '-LegacyTaskNames', $legacyArg)) 'S3-unarchived-refused'
  Assert-Run $s3Unarchived 1 'unarchived memory DB or backup archive' 'S3-unarchived-refused'

  # Mismatched OldRuntimeFolder refused by Delete
  $goMismatch = Write-GoFile 'DELETE'
  $s3Mismatch = Invoke-Cleanup (@(
    '-Rehearsal', '-Mode', 'Delete', '-InstallRoot', $root, '-QuarantineRoot', $quarantine,
    '-ArchiveRoot', $archive, '-ProfileFolder', $profileFolder, '-OldRuntimeFolder', (Join-Path $fixtureRootPath 'other-old-runtime'),
    '-OldRelayFolder', $oldRelay, '-EvidenceRoot', $evidence, '-CliPath', $cli, '-StateFile', $completedState, '-OwnerGoFile', $goMismatch, '-LegacyTaskNames', $legacyArg
  )) 'S3-mismatch-old-runtime'
  Assert-Run $s3Mismatch 1 'do not match this Delete invocation' 'S3-mismatch-old-runtime'

  # Preserve retry DBs via Quarantine -StateFile, then overwrite with a 3rd version to prove same-label -v2 preservation + Delete verification!
  $goPreserve = Write-GoFile 'QUARANTINE'
  $s3Preserve = Invoke-Cleanup ($baseArgs + @('-Mode', 'Quarantine', '-StateFile', $completedState, '-OwnerGoFile', $goPreserve)) 'S3-preserve-retry'
  Assert-Run $s3Preserve 0 'QUARANTINE DONE' 'S3-preserve-retry'
  $completedState = @(Get-ChildItem -LiteralPath $evidence -Recurse -Filter 'state.json' | Sort-Object -Property FullName -Descending)[0].FullName

  Write-Fixture (Join-Path $quarantine 'root\move-67-attempt-1\runtime\data\memory.db') 'third-distinct-memory-db'
  $distinctSha3 = Get-FileSha (Join-Path $quarantine 'root\move-67-attempt-1\runtime\data\memory.db')
  $goPreserve2 = Write-GoFile 'QUARANTINE'
  $s3Preserve2 = Invoke-Cleanup ($baseArgs + @('-Mode', 'Quarantine', '-StateFile', $completedState, '-OwnerGoFile', $goPreserve2)) 'S3-preserve-retry-v2'
  Assert-Run $s3Preserve2 0 'QUARANTINE DONE' 'S3-preserve-retry-v2'
  $completedState = @(Get-ChildItem -LiteralPath $evidence -Recurse -Filter 'state.json' | Sort-Object -Property FullName -Descending)[0].FullName

  # $nothingLeft resume branch must require owner confirmation before touching ACLs
  $qResumeTarget = Join-Path $quarantine 'qq-bridge\config.json'
  $rAclBefore = [IO.File]::GetAccessControl($qResumeTarget)
  $rAclBefore.AddAccessRule([Security.AccessControl.FileSystemAccessRule]::new($usersSid, [Security.AccessControl.FileSystemRights]::Read, [Security.AccessControl.AccessControlType]::Allow))
  [IO.File]::SetAccessControl($qResumeTarget, $rAclBefore)
  $s3ResumeConfirm = Invoke-Cleanup ($baseArgs + @('-Mode', 'Quarantine', '-StateFile', $completedState, '-RehearsalConfirm')) 'S3-resume-wrong-confirm' 'NOPE'
  Assert-Run $s3ResumeConfirm 1 'the owner did not confirm' 'S3-resume-wrong-confirm'
  $rAclAfter = Get-Acl -LiteralPath $qResumeTarget
  $rForeignAfter = @($rAclAfter.Access | Where-Object { $_.IdentityReference.Translate([Security.Principal.SecurityIdentifier]).Value -eq 'S-1-5-32-545' })
  Assert-True ($rForeignAfter.Count -gt 0) 'S3-resume-wrong-confirm: ACL changed despite failed owner confirmation!'
  $goReharden = Write-GoFile 'QUARANTINE'
  $s3Reharden = Invoke-Cleanup ($baseArgs + @('-Mode', 'Quarantine', '-StateFile', $completedState, '-OwnerGoFile', $goReharden)) 'S3-resume-reharden'
  Assert-Run $s3Reharden 0 'QUARANTINE DONE' 'S3-resume-reharden'
  $completedState = @(Get-ChildItem -LiteralPath $evidence -Recurse -Filter 'state.json' | Sort-Object -Property FullName -Descending)[0].FullName

  # Recreated attempt directory reusing move-67-attempt-1 name must be refused by Delete
  $lateAttemptSame = Join-Path $root 'move-67-attempt-1'
  Write-Fixture (Join-Path $lateAttemptSame 'note.txt') 'recreated-same-attempt'
  $goLateSame = Write-GoFile 'DELETE'
  try {
    $s3LateSame = Invoke-Cleanup ($baseArgs + @('-Mode', 'Delete', '-StateFile', $completedState, '-OwnerGoFile', $goLateSame, '-LegacyTaskNames', $legacyArg)) 'S3-recreated-same-attempt'
    Assert-Run $s3LateSame 1 'unquarantined move-67-attempt-*' 'S3-recreated-same-attempt'
  } finally { Remove-Item -LiteralPath $lateAttemptSame -Recurse -Force }

  # A new move-67-attempt-* appearing after Quarantine completed must be refused by Delete
  $lateAttempt = Join-Path $root 'move-67-attempt-999'
  Write-Fixture (Join-Path $lateAttempt 'note.txt') 'new-attempt-after-quarantine'
  $goLateAttempt = Write-GoFile 'DELETE'
  try {
    $s3LateAttempt = Invoke-Cleanup ($baseArgs + @('-Mode', 'Delete', '-StateFile', $completedState, '-OwnerGoFile', $goLateAttempt, '-LegacyTaskNames', $legacyArg)) 'S3-late-attempt-refused'
    Assert-Run $s3LateAttempt 1 'unquarantined move-67-attempt-*' 'S3-late-attempt-refused'
  } finally { Remove-Item -LiteralPath $lateAttempt -Recurse -Force }

  # S4: Reparse-safe deletion (nested junction inside recorded move dir; file symlink when elevated) + Delete completion
  Write-Host 'scenario S4 Reparse-safe Delete & legacy task unregister'
  $sentinelDir = Join-Path $fixtureRootPath 'external-sentinel-dir'
  Write-Fixture (Join-Path $sentinelDir 'keep.txt') 'sentinel-dir-content'
  $unrecordedLink = Join-Path $quarantine 'unrecorded-junction'
  [void](New-Item -ItemType Junction -Path $unrecordedLink -Target $sentinelDir)
  try {
    $s4Unknown = Invoke-Cleanup ($baseArgs + @('-Mode', 'Delete', '-StateFile', $completedState, '-LegacyTaskNames', $legacyArg)) 'S4-unrecorded-link'
    Assert-Run $s4Unknown 1 'QuarantineRoot holds an unrecorded' 'S4-unrecorded-link'
  } finally { if (Test-Path -LiteralPath $unrecordedLink) { [IO.Directory]::Delete($unrecordedLink) } }
  $qNestedJunction = Join-Path $quarantine 'root\move-67-attempt-1\nested\dir-junction'
  [void][IO.Directory]::CreateDirectory((Split-Path -Parent $qNestedJunction))
  [void](New-Item -ItemType Junction -Path $qNestedJunction -Target $sentinelDir)

  $isAdmin = ([Security.Principal.WindowsPrincipal]::new([Security.Principal.WindowsIdentity]::GetCurrent())).IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)
  $sentinelFile = Join-Path $fixtureRootPath 'external-sentinel-file.txt'
  if ($isAdmin) {
    Write-Fixture $sentinelFile 'sentinel-file-content'
    $qSymFile = Join-Path $quarantine 'root\move-67-attempt-1\nested\file-symlink.txt'
    [void](New-Item -ItemType SymbolicLink -Path $qSymFile -Target $sentinelFile)
    Write-Host '  S4 file-symlink: created (elevated)'
  } else {
    Write-Host '  S4 file-symlink: skipped (non-elevated account)'
  }

  # Extra unrelated folder injected into state ExternalDeleteTargets must NOT be deleted by Delete
  $extraKeepDir = Join-Path $fixtureRootPath 'extra-not-in-plan'
  Write-Fixture (Join-Path $extraKeepDir 'keep.txt') 'must-survive'
  $tamperedState = Join-Path $fixtureRootPath 'tampered-state.json'
  $stateObj = [IO.File]::ReadAllText($completedState) | ConvertFrom-Json
  $stateObj.ExternalDeleteTargets = @($stateObj.ExternalDeleteTargets) + @($extraKeepDir)
  Write-FixtureJson $tamperedState $stateObj

  $goDel = Write-GoFile 'DELETE'
  $s4Delete = Invoke-Cleanup ($baseArgs + @('-Mode', 'Delete', '-StateFile', $tamperedState, '-OwnerGoFile', $goDel, '-LegacyTaskNames', $legacyArg)) 'S4-delete'
  Assert-Run $s4Delete 0 'DELETE DONE' 'S4-delete'
  Assert-True ([IO.File]::ReadAllText((Join-Path $extraKeepDir 'keep.txt')) -ceq 'must-survive') 'S4: extra state ExternalDeleteTargets entry was deleted!'

  Assert-True (-not (Test-Path -LiteralPath $quarantine)) 'S4: quarantine root still exists'
  Assert-True (-not (Test-Path -LiteralPath $oldRuntime)) 'S4: oldRuntime still exists'
  Assert-True (-not (Test-Path -LiteralPath $oldRelay)) 'S4: oldRelay still exists'
  Assert-True (Test-Path -LiteralPath (Join-Path $sentinelDir 'keep.txt')) 'S4: external sentinel behind nested junction was deleted!'
  Assert-True ([IO.File]::ReadAllText((Join-Path $sentinelDir 'keep.txt')) -ceq 'sentinel-dir-content') 'S4: sentinel content altered'
  if ($isAdmin) {
    Assert-True (Test-Path -LiteralPath $sentinelFile) 'S4: external sentinel behind file symlink was deleted!'
    Assert-True ([IO.File]::ReadAllText($sentinelFile) -ceq 'sentinel-file-content') 'S4: sentinel file content altered'
  }
  Assert-True ((Get-FileSha (Join-Path $archive 'data\memory.db')) -ceq $oldDataSha) 'S3/S4: archived data\memory.db lost after Delete'
  Assert-True ((Get-FileSha (Join-Path $archive 'preserved\move-67-attempt-1\runtime\data\memory.db')) -ceq $attMemSha) 'S3/S4: original preserved memory.db overwritten or lost'
  $preservedRetryFiles = @(Get-ChildItem -LiteralPath $archive -Recurse -File | Where-Object { (Get-FileSha $_.FullName) -ceq $distinctSha })
  Assert-True ($preservedRetryFiles.Count -ge 1) 'S3/S4: distinct second memory.db version was not preserved separately'
  $preservedRetryFiles3 = @(Get-ChildItem -LiteralPath $archive -Recurse -File | Where-Object { (Get-FileSha $_.FullName) -ceq $distinctSha3 })
  Assert-True ($preservedRetryFiles3.Count -ge 1) 'S3/S4: distinct third memory.db (-v2) version was not preserved separately'
  Assert-True ((Get-FileSha (Join-Path $archive 'preserved\move-67-attempt-1\runtime\data\memory.db-wal')) -ceq $attWalSha) 'S3/S4: preserved attempt memory.db-wal lost'
  Assert-True ((Get-FileSha (Join-Path $archive 'preserved\move-67-attempt-1\backups\unique-attempt-backup.zip')) -ceq $attZipSha) 'S3/S4: preserved attempt backup zip lost'
  Assert-True ((Get-FileSha (Join-Path $root 'backups\live-backup.zip')) -ceq $liveZipSha) 'S4: live backup zip lost'
  Assert-True (-not (Test-Path -LiteralPath (Join-Path $root 'qq-bridge'))) 'S4: qq-bridge still in root'
  Assert-True (-not (Test-Path -LiteralPath (Join-Path $root 'SnowLuma'))) 'S4: SnowLuma still in root'
  Assert-True (-not (Test-Path -LiteralPath (Join-Path $root 'profile-dsh'))) 'S4: profile-dsh still in root'
  Assert-True (-not (Test-Path -LiteralPath (Join-Path $root 'move-67-attempt-1'))) 'S4: attempt folder still in root'
  Assert-True (Test-Path -LiteralPath (Join-Path $root 'current\her-cli.exe')) 'S4: current\her-cli.exe lost'

  foreach ($tName in @($legacyTask1, $legacyTask2)) {
    $still = @(Get-ScheduledTask -TaskPath '\' -ErrorAction Stop | Where-Object { $_.TaskName -ceq $tName })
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
    [void](Remove-FixtureTree $fixtureRootPath)
  }
}
if (-not $passed) { exit 1 }
exit 0
