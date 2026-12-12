# Post-#67 F3 cleanup script for C:\qqbot (#127).
# Windows PowerShell 5.1. Never touches live C:\qqbot from development: development runs only with -Rehearsal under
# a folder strictly inside the temporary folder via scripts\lifecycle\test-production-cleanup.ps1.
#   -Mode SelfTest    pure checks of layout, disjointness, bundle-reference parsing, and go-file rules
#   -Mode Inventory   read-only dry-run listing keep, quarantine, archive, and delete items plus all blockers
#   -Mode Quarantine  moves non-layout items of <root> into <quarantine>, moves <root>\data and any unique memory DBs
#                     / backup zips into <archive> (outside <quarantine>), moves qq-bridge + profile .dsh together;
#                     deletes nothing
#   -Mode Delete      requires a completed Quarantine state file; re-verifies memory/backup preservation, removes
#                     recorded quarantine entries, external originals, leftover move-67-attempt-* folders, and
#                     disabled legacy tasks reparse-safely
# Exit codes: 0 done (or Inventory with 0 blockers); 1 refused / blockers / error before mutation; 2 partial failure
# during mutation (check state.json / evidence log); 4 rehearsal abort point reached.
[CmdletBinding()]
param(
  [Parameter(Mandatory = $true)][ValidateSet('SelfTest', 'Inventory', 'Quarantine', 'Delete')][string]$Mode,
  [switch]$Production,
  [switch]$Rehearsal,
  [string]$InstallRoot = 'C:\qqbot',
  [string]$QuarantineRoot = 'C:\qqbot-quarantine',
  [string]$ArchiveRoot = 'C:\qqbot-archive',
  [string]$ProfileFolder = '',
  [string]$MoveInventoryDir = '',
  [string]$BundleDispositionsFile = '',
  [string]$OldRuntimeFolder = 'C:\qqbot-rust',
  [string]$OldRelayFolder = 'C:\her-orch\relay',
  [string]$OldOpsFolder = '',
  [string]$EvidenceRoot = 'C:\her-orch\127\evidence',
  [string]$StateFile = '',
  [string]$CliPath = '',
  [string]$SupervisorTask = 'HER',
  [string]$LegacyTaskNames = '',
  [string]$OwnerGoFile = '',
  [switch]$RehearsalConfirm,
  [ValidateSet('', 'AfterQqBridgeMove')][string]$RehearsalAbortAfter = ''
)
$ErrorActionPreference = 'Stop'

$KeepNames = @(
  'current',
  'last-good',
  'releases',
  'runtime',
  'deps',
  'backups',
  'ops',
  'herupdate.exe',
  '.current-previous',
  '.last-good-previous',
  '.current-next',
  '.last-good-next',
  'update-starts.json',
  'update-alert.json'
)
$PendingHandoverNames = @('.current-next', '.last-good-next')
$LegacyPathMarkers = @('qqbot-rust', 'qq-bridge', 'move-67-attempt-')
$ResolvedDispositions = @('settled', 'migrated', 'ignored', 'removed', 'replaced')
$ProtectedOpsRoot = 'C:\her-orch\ops'

$script:Root = ''
$script:Temp = ''
$script:ProfilePath = ''
$script:Evidence = ''
$script:Log = ''
# Lock order: claim owner file then go ledger, releasing both before the run lock.
# Hold run lock then evidence lock and only probe the restore lock without waiting.
$script:LockStream = $null
$script:RunLockStream = $null
$script:StatePath = ''
$script:State = $null
$script:CallNumber = 0
$script:SelfChecks = 0
$script:Blockers = [Collections.Generic.List[string]]::new()
$script:ProfileRoots = $null
$script:GoClaim = $null
$script:Cli = ''
$script:MutationStarted = $false

if (-not ('HerCleanup127Native' -as [type])) {
  Add-Type -TypeDefinition @'
using System;
using System.IO;
using System.Runtime.InteropServices;
using System.Text;
using Microsoft.Win32.SafeHandles;
public static class HerCleanup127Native {
  [StructLayout(LayoutKind.Sequential)] struct FileTime { public uint Low; public uint High; }
  [StructLayout(LayoutKind.Sequential)] struct ByHandleInfo { public uint Attributes; public FileTime Created; public FileTime Accessed; public FileTime Written; public uint VolumeSerial; public uint SizeHigh; public uint SizeLow; public uint Links; public uint IndexHigh; public uint IndexLow; }
  [StructLayout(LayoutKind.Sequential)] struct DispositionInfo { [MarshalAs(UnmanagedType.U1)] public bool DeleteFile; }
  [StructLayout(LayoutKind.Sequential)] struct Overlapped { public UIntPtr Internal; public UIntPtr InternalHigh; public uint Offset; public uint OffsetHigh; public IntPtr Event; }
  [DllImport("kernel32.dll", SetLastError = true, CharSet = CharSet.Unicode)] static extern SafeFileHandle CreateFile(string name, uint access, uint share, IntPtr security, uint disposition, uint flags, IntPtr template);
  [DllImport("kernel32.dll", SetLastError = true)] static extern bool GetFileInformationByHandle(SafeFileHandle file, out ByHandleInfo info);
  [DllImport("kernel32.dll", SetLastError = true, CharSet = CharSet.Unicode)] static extern uint GetFinalPathNameByHandle(SafeFileHandle file, StringBuilder path, uint size, uint flags);
  [DllImport("kernel32.dll", SetLastError = true, CharSet = CharSet.Unicode)] static extern uint GetLongPathName(string shortPath, StringBuilder longPath, uint size);
  [DllImport("kernel32.dll", SetLastError = true)] static extern bool SetFileInformationByHandle(SafeFileHandle file, int infoClass, ref DispositionInfo info, uint size);
  [DllImport("kernel32.dll", SetLastError = true)] static extern bool ReadFile(SafeFileHandle file, byte[] buffer, uint toRead, out uint read, IntPtr overlapped);
  [DllImport("kernel32.dll", SetLastError = true)] static extern bool LockFileEx(SafeFileHandle file, uint flags, uint reserved, uint low, uint high, ref Overlapped overlapped);
  [DllImport("kernel32.dll", SetLastError = true)] static extern bool UnlockFileEx(SafeFileHandle file, uint reserved, uint low, uint high, ref Overlapped overlapped);
  [DllImport("kernel32.dll", SetLastError = true)] static extern IntPtr OpenProcess(uint access, bool inherit, uint pid);
  [DllImport("kernel32.dll", SetLastError = true)] static extern bool GetProcessTimes(IntPtr process, out FileTime creation, out FileTime exit, out FileTime kernel, out FileTime user);
  [DllImport("kernel32.dll", SetLastError = true, CharSet = CharSet.Unicode)] static extern bool QueryFullProcessImageName(IntPtr process, uint flags, StringBuilder path, ref uint size);
  [DllImport("kernel32.dll", SetLastError = true)] static extern bool GetExitCodeProcess(IntPtr process, out uint code);
  [DllImport("kernel32.dll")] static extern bool CloseHandle(IntPtr handle);
  const uint QueryLimited = 0x1000;
  const uint Synchronize = 0x100000;
  const uint StillActive = 259;
  const int InvalidParameter = 87;

  public static string IdentifyImage(uint pid) {
    IntPtr process = OpenProcess(QueryLimited | Synchronize, false, pid);
    if (process == IntPtr.Zero) return Marshal.GetLastWin32Error() == InvalidParameter ? "gone" : "unknown";
    try {
      uint code;
      if (!GetExitCodeProcess(process, out code)) return "unknown";
      if (code != StillActive) return "gone";
      FileTime creation, exit, kernel, user;
      if (!GetProcessTimes(process, out creation, out exit, out kernel, out user)) return "unknown";
      StringBuilder path = new StringBuilder(32768);
      uint size = (uint)path.Capacity;
      if (!QueryFullProcessImageName(process, 0, path, ref size)) return "unknown";
      return path.ToString();
    } finally { CloseHandle(process); }
  }

  public static string LongPath(string path) {
    StringBuilder buffer = new StringBuilder(32768);
    uint length = GetLongPathName(path, buffer, (uint)buffer.Capacity);
    if (length == 0 || length >= buffer.Capacity) return path;
    return buffer.ToString();
  }

  public static string TestFileLockFree(string path) {
    const uint GenericRead = 1u << 31;
    const uint GenericWrite = 1u << 30;
    const uint ShareAll = 1u | 2u | 4u;
    const uint OpenExisting = 3;
    const uint OpenReparsePoint = 1u << 21;
    SafeFileHandle handle = CreateFile(path, GenericRead | GenericWrite, ShareAll, IntPtr.Zero, OpenExisting, OpenReparsePoint, IntPtr.Zero);
    if (handle.IsInvalid) {
      int error = Marshal.GetLastWin32Error();
      return (error == 2 || error == 3) ? "missing" : (error == 32 ? "locked" : "error");
    }
    try {
      ByHandleInfo info;
      if (!GetFileInformationByHandle(handle, out info)) return "error";
      if ((info.Attributes & 0x400) != 0 || (info.Attributes & 0x10) != 0) return "link";
      Overlapped ov = new Overlapped();
      if (!LockFileEx(handle, 3, 0, 1, 0, ref ov)) {
        int error = Marshal.GetLastWin32Error();
        return (error == 33 || error == 32) ? "locked" : "error";
      }
      UnlockFileEx(handle, 0, 1, 0, ref ov);
      return "free";
    } finally { handle.Dispose(); }
  }

  public sealed class GoFile {
    public string Status = ""; public string Identity = ""; public string Written = ""; public string Text = "";
    internal SafeFileHandle Handle;
    public bool Delete() {
      if (Handle == null) return false;
      DispositionInfo info; info.DeleteFile = true;
      return SetFileInformationByHandle(Handle, 4, ref info, (uint)Marshal.SizeOf(typeof(DispositionInfo)));
    }
    public void Close() { if (Handle != null) { Handle.Dispose(); Handle = null; } }
  }

  public static GoFile OpenGoFile(string path, string expected) {
    const uint GenericRead = 1u << 31; const uint DeleteAccess = 1u << 16; const uint OpenExisting = 3; const uint OpenReparsePoint = 1u << 21;
    GoFile go = new GoFile();
    SafeFileHandle handle = CreateFile(path, GenericRead | DeleteAccess, 0, IntPtr.Zero, OpenExisting, OpenReparsePoint, IntPtr.Zero);
    if (handle.IsInvalid) {
      int error = Marshal.GetLastWin32Error();
      go.Status = (error == 2 || error == 3) ? "missing" : (error == 32 ? "busy" : "unreadable");
      return go;
    }
    go.Handle = handle;
    ByHandleInfo info;
    if (!GetFileInformationByHandle(handle, out info)) { go.Status = "unreadable"; return go; }
    go.Identity = info.VolumeSerial.ToString("x8") + "-" + info.IndexHigh.ToString("x8") + info.IndexLow.ToString("x8");
    go.Written = (((ulong)info.Written.High << 32) | info.Written.Low).ToString();
    if ((info.Attributes & 0x400) != 0 || (info.Attributes & 0x10) != 0) { go.Status = "link"; return go; }
    StringBuilder final = new StringBuilder(32768);
    uint length = GetFinalPathNameByHandle(handle, final, (uint)final.Capacity, 0);
    if (length == 0 || length >= final.Capacity) { go.Status = "unreadable"; return go; }
    string finalPath = final.ToString();
    if (finalPath.StartsWith(@"\\?\")) finalPath = finalPath.Substring(4);
    if (!String.Equals(finalPath, expected, StringComparison.OrdinalIgnoreCase)) { go.Status = "moved"; return go; }
    if (info.Links != 1) { go.Status = "aliased"; return go; }
    if (info.SizeHigh != 0 || info.SizeLow > 4096) { go.Status = "toolarge"; return go; }
    byte[] bytes = new byte[info.SizeLow];
    uint read = 0;
    while (read < bytes.Length) {
      byte[] chunk = new byte[bytes.Length - read];
      uint got;
      if (!ReadFile(handle, chunk, (uint)chunk.Length, out got, IntPtr.Zero) || got == 0) break;
      Array.Copy(chunk, 0, bytes, read, got);
      read += got;
    }
    go.Text = new UTF8Encoding(false).GetString(bytes, 0, (int)read).TrimStart((char)0xFEFF);
    go.Status = "ok";
    return go;
  }

  public static FileStream OpenExclusivePlain(string path) {
    const uint GenericRead = 1u << 31; const uint GenericWrite = 1u << 30; const uint OpenAlways = 4; const uint OpenReparsePoint = 1u << 21;
    SafeFileHandle handle = CreateFile(path, GenericRead | GenericWrite, 0, IntPtr.Zero, OpenAlways, OpenReparsePoint, IntPtr.Zero);
    if (handle.IsInvalid) throw new IOException("the file is held by another holder or cannot be opened", Marshal.GetHRForLastWin32Error());
    ByHandleInfo info;
    if (!GetFileInformationByHandle(handle, out info) || (info.Attributes & 0x400) != 0 || (info.Attributes & 0x10) != 0) { handle.Dispose(); return null; }
    return new FileStream(handle, FileAccess.ReadWrite);
  }
}
'@
}

# ---------- output, refusals, and path helpers ----------
function Write-Log([string]$Text) {
  if ($script:Log) { [IO.File]::AppendAllText($script:Log, ([DateTime]::UtcNow.ToString('o') + ' ' + $Text + "`r`n"), [Text.UTF8Encoding]::new($false)) }
}
function Write-Utf8([string]$Path, [string]$Text) {
  [IO.File]::WriteAllText($Path, $Text, [Text.UTF8Encoding]::new($false))
}
function Read-StrictUtf8([string]$Path) {
  $stream = [IO.File]::Open($Path, [IO.FileMode]::Open, [IO.FileAccess]::Read, [IO.FileShare]'ReadWrite, Delete')
  try {
    if ($stream.Length -gt 512MB) { throw ([IO.IOException]::new('file exceeds 512 MiB limit')) }
    $len = [int]$stream.Length
    $bytes = New-Object byte[] $len
    $read = 0
    while ($read -lt $len) {
      $got = $stream.Read($bytes, $read, $len - $read)
      if ($got -le 0) { break }
      $read += $got
    }
  } finally { $stream.Dispose() }
  $offset = 0
  if ($read -ge 3 -and $bytes[0] -eq 0xEF -and $bytes[1] -eq 0xBB -and $bytes[2] -eq 0xBF) { $offset = 3 }
  return [Text.UTF8Encoding]::new($false, $true).GetString($bytes, $offset, $read - $offset)
}
function Read-Text([string]$Path) {
  $stream = [IO.File]::Open($Path, [IO.FileMode]::Open, [IO.FileAccess]::Read, [IO.FileShare]'ReadWrite, Delete')
  try { return ([IO.StreamReader]::new($stream, [Text.UTF8Encoding]::new($false, $true), $true)).ReadToEnd() }
  finally { $stream.Dispose() }
}
function Read-Json([string]$Path) { return (Read-Text $Path | ConvertFrom-Json) }
function Write-JsonFile([string]$Path, $Value) {
  $text = ($Value | ConvertTo-Json -Depth 100) + "`r`n"
  Write-Utf8 $Path $text
}
function Split-Lines([string]$Text) {
  if (-not $Text) { return @() }
  $lines = @($Text -split "`r?`n")
  if ($lines.Count -gt 0 -and $lines[$lines.Count - 1] -eq '') {
    if ($lines.Count -eq 1) { return @() }
    return @($lines[0..($lines.Count - 2)])
  }
  return $lines
}
function Get-Prop($Object, [string]$Name) {
  if ($null -eq $Object) { return $null }
  $prop = $Object.PSObject.Properties[$Name]
  if ($null -eq $prop) { return $null }
  return $prop.Value
}
function Get-ProfileRoots {
  if ($null -ne $script:ProfileRoots) { return ,$script:ProfileRoots }
  $found = [Collections.Generic.List[string]]::new()
  foreach ($path in @($script:ProfilePath, $env:USERPROFILE)) {
    if (-not $path) { continue }
    $long = ([string]$path).TrimEnd('\')
    if ($long.Length -gt 3 -and -not $found.Contains($long)) { $found.Add($long) }
    try {
      $short = ([string](New-Object -ComObject Scripting.FileSystemObject).GetFolder($long).ShortPath).TrimEnd('\')
      if ($short.Length -gt 3 -and -not $found.Contains($short)) { $found.Add($short) }
    } catch { Write-Log 'no short spelling of a profile root' }
  }
  $script:ProfileRoots = @($found | Sort-Object -Property Length -Descending)
  return ,$script:ProfileRoots
}
function Hide-ProfilePath([string]$Text) {
  $result = $Text
  foreach ($root in (Get-ProfileRoots)) {
    foreach ($spelling in @($root.Replace('\', '\\'), $root, $root.Replace('\', '/'))) {
      $result = [regex]::Replace($result, [regex]::Escape($spelling), '<profile>', [Text.RegularExpressions.RegexOptions]::IgnoreCase)
    }
  }
  return $result
}
function Edit-ProjectionStrings($Value) {
  if ($Value -is [string]) { return (Hide-ProfilePath $Value) }
  if ($Value -is [Management.Automation.PSCustomObject]) {
    foreach ($property in @($Value.PSObject.Properties)) { $property.Value = Edit-ProjectionStrings $property.Value }
    return $Value
  }
  if ($Value -is [Array]) {
    for ($index = 0; $index -lt $Value.Count; $index++) { $Value[$index] = Edit-ProjectionStrings $Value[$index] }
    return ,$Value
  }
  return $Value
}
function Write-Step([string]$Text) {
  $shown = Hide-ProfilePath $Text
  Write-Host ('[127] ' + $shown)
  Write-Log $shown
}
function Stop-Refused([string]$Reason) { throw ('REFUSED: ' + $Reason) }
function Stop-Failed([string]$Reason) { throw ('FAILED: ' + $Reason) }
function Get-SafeMessage([string]$Text) {
  if ($Text.StartsWith('REFUSED: ') -or $Text.StartsWith('FAILED: ')) { return $Text }
  Write-Log ('unexpected error: ' + $Text)
  return 'an unexpected error (details in the evidence log)'
}
function Add-Blocker([string]$Reason) {
  if ($Mode -eq 'Inventory') { $script:Blockers.Add($Reason); Write-Step ('BLOCKED: ' + $Reason) }
  else { Stop-Refused $Reason }
}
function Add-Failure($ErrorRecord, [string]$Section) {
  $text = [string]$ErrorRecord.Exception.Message
  Write-Log ($Section + ': ' + $text)
  if ($Mode -ne 'Inventory') { throw $ErrorRecord }
  $safe = Get-SafeMessage $text
  $script:Blockers.Add($Section + ': ' + $safe)
  Write-Step ('BLOCKED: ' + $Section + ': ' + $safe)
}
function Resolve-NormalPath([string]$Path) {
  if (-not $Path -or $Path -notmatch '^[A-Za-z]:[\\/]') { Stop-Refused 'a path is not an absolute local drive path' }
  $full = [IO.Path]::GetFullPath($Path).TrimEnd('\')
  if ($full.Length -le 3) { Stop-Refused 'a drive root is not a valid folder here' }
  return $full
}
function Resolve-BackupDestination([string]$InstallBase, [string]$ConfiguredDir) {
  if (-not $ConfiguredDir -or -not $ConfiguredDir.Trim()) {
    return (Join-Path $InstallBase 'backups')
  }
  $raw = $ConfiguredDir.Trim()
  if ($raw -match '^[A-Za-z]:[\\/]') {
    return (Resolve-NormalPath $raw)
  }
  if ($raw.StartsWith('\') -or $raw.StartsWith('/')) {
    $driveRoot = [IO.Path]::GetPathRoot($InstallBase)
    $combined = [IO.Path]::GetFullPath((Join-Path $driveRoot $raw.TrimStart('\', '/'))).TrimEnd('\')
  } else {
    $combined = [IO.Path]::GetFullPath((Join-Path $InstallBase $raw)).TrimEnd('\')
  }
  if (-not (Test-Within $combined $InstallBase)) {
    Stop-Refused 'relative backup.dir must stay inside the install root'
  }
  return $combined
}
# PowerShell uses linguistic equality, which can ignore characters significant to NTFS.
function Test-SamePath([string]$Left, [string]$Right) {
  return [string]::Equals($Left, $Right, [StringComparison]::OrdinalIgnoreCase)
}
function Test-Within([string]$Path, [string]$Root) {
  $inner = (Resolve-NormalPath $Path).ToLowerInvariant() + '\'
  $outer = (Resolve-NormalPath $Root).ToLowerInvariant() + '\'
  return $inner.StartsWith($outer, [StringComparison]::Ordinal)
}
function Test-Disjoint([string]$First, [string]$Second) {
  return (-not (Test-Within $First $Second)) -and (-not (Test-Within $Second $First))
}
function Test-Present([string]$Path) {
  return $null -ne (Get-Item -LiteralPath $Path -Force -ErrorAction SilentlyContinue)
}
function Test-SameVolume([string]$Source, [string]$Destination) {
  $srcRoot = [IO.Path]::GetPathRoot((Resolve-NormalPath $Source))
  $dstRoot = [IO.Path]::GetPathRoot((Resolve-NormalPath $Destination))
  return ($srcRoot -ieq $dstRoot)
}
function Assert-RehearsalPath([string]$Path) {
  if (-not $Rehearsal) { return }
  $norm = Resolve-NormalPath $Path
  if (-not (Test-Within $norm $script:Temp) -or (Test-SamePath $norm $script:Temp)) {
    Stop-Refused 'rehearsal paths must lie strictly inside the temporary folder'
  }
  $current = $norm
  while ($current.Length -gt $script:Temp.Length) {
    $item = Get-Item -LiteralPath $current -Force -ErrorAction SilentlyContinue
    if ($null -ne $item -and ($item.Attributes -band [IO.FileAttributes]::ReparsePoint)) {
      Stop-Refused 'a rehearsal path passes through a junction or link'
    }
    $current = Split-Path -Parent $current
  }
}
function Assert-NoLinkAbove([string]$Path, [string]$What) {
  $current = Resolve-NormalPath $Path
  while ($current.Length -gt 3) {
    $item = Get-Item -LiteralPath $current -Force -ErrorAction SilentlyContinue
    if ($null -ne $item -and ($item.Attributes -band [IO.FileAttributes]::ReparsePoint)) {
      Stop-Refused ('a junction or link lies on the path of ' + $What)
    }
    $current = Split-Path -Parent $current
  }
}
function Get-FileSha([string]$Path) {
  $stream = [IO.File]::Open($Path, [IO.FileMode]::Open, [IO.FileAccess]::Read, [IO.FileShare]'ReadWrite, Delete')
  $algo = [Security.Cryptography.SHA256]::Create()
  try { return ([BitConverter]::ToString($algo.ComputeHash($stream))).Replace('-', '').ToLowerInvariant() }
  finally { $algo.Dispose(); $stream.Dispose() }
}
function Get-LinkTarget([string]$Path) {
  $targets = @((Get-Item -LiteralPath $Path -Force).Target)
  if ($targets.Count -ne 1 -or -not [string]$targets[0]) { return '' }
  $raw = [string]$targets[0]
  $target = $raw
  if ($target.StartsWith('\\?\') -or $target.StartsWith('\??\')) { $target = $target.Substring(4) }
  if ($target -match '^[A-Za-z]:[\\/]') { return (Resolve-NormalPath $target) }
  if ($raw.StartsWith('\\') -or $raw.StartsWith('\??\') -or $target.StartsWith('\') -or $target.StartsWith('/') -or $target -match '^(Volume\{|UNC[\\/])' -or $target.Contains(':')) { return '' }
  return (Resolve-NormalPath (Join-Path (Split-Path -Parent $Path) $target))
}
# Shared iterative walk without following reparse points.
function Walk-NoFollow([string]$Folder, [switch]$IncludeStartLinks, [string[]]$SkipTopSubdirs = @()) {
  $links = [Collections.Generic.List[object]]::new()
  $dirs = [Collections.Generic.List[object]]::new()
  $files = [Collections.Generic.List[object]]::new()
  $start = Get-Item -LiteralPath $Folder -Force -ErrorAction SilentlyContinue
  if ($null -eq $start) { return [pscustomobject]@{ Links = $links; Dirs = $dirs; Files = $files; StartIsLink = $false } }
  if ($start.Attributes -band [IO.FileAttributes]::ReparsePoint) {
    if ($IncludeStartLinks) { $links.Add($start) }
    return [pscustomobject]@{ Links = $links; Dirs = $dirs; Files = $files; StartIsLink = $true }
  }
  if ($start -isnot [IO.DirectoryInfo]) {
    $files.Add($start)
    return [pscustomobject]@{ Links = $links; Dirs = $dirs; Files = $files; StartIsLink = $false }
  }
  $dirs.Add($start)
  $pending = [Collections.Generic.Stack[string]]::new()
  $pending.Push($start.FullName)
  $baseLen = $start.FullName.TrimEnd('\').Length
  while ($pending.Count -gt 0) {
    $current = $pending.Pop()
    try { $items = [IO.DirectoryInfo]::new($current).GetFileSystemInfos() }
    catch [System.IO.PathTooLongException] { Stop-Failed 'a path is too long to inspect safely' }
    foreach ($item in $items) {
      if ($SkipTopSubdirs.Count -gt 0 -and $current.TrimEnd('\').Length -eq $baseLen) {
        $skip = $false
        foreach ($s in $SkipTopSubdirs) { if ((Test-SamePath $item.Name $s)) { $skip = $true; break } }
        if ($skip) { continue }
      }
      if ($item.Attributes -band [IO.FileAttributes]::ReparsePoint) { $links.Add($item); continue }
      if ($item -is [IO.DirectoryInfo]) { $dirs.Add($item); $pending.Push($item.FullName) }
      else { $files.Add($item) }
    }
  }
  return [pscustomobject]@{ Links = $links; Dirs = $dirs; Files = $files; StartIsLink = $false }
}
function Get-ReparsePoints([string]$Folder) {
  $walk = Walk-NoFollow $Folder -IncludeStartLinks
  $found = [Collections.Generic.List[string]]::new()
  foreach ($l in $walk.Links) { $found.Add($l.FullName) }
  return ,$found
}
function Remove-LinksUnder([string]$Folder) {
  foreach ($path in (Get-ReparsePoints $Folder)) {
    $item = Get-Item -LiteralPath $path -Force
    Write-Log ('removed link ' + $path)
    if ($item -is [IO.DirectoryInfo]) { [IO.Directory]::Delete($path) } else { [IO.File]::Delete($path) }
    if (Test-Present $path) { Stop-Failed ('a link could not be removed before deletion: ' + $path) }
  }
  $remaining = Get-ReparsePoints $Folder
  if ($remaining.Count -gt 0) { Stop-Failed 'a junction or link remained after link removal' }
}
function Remove-TreeSafely([string]$Path) {
  if (-not (Test-Present $Path)) { return }
  $item = Get-Item -LiteralPath $Path -Force
  if ($item.Attributes -band [IO.FileAttributes]::ReparsePoint) {
    if ($item -is [IO.DirectoryInfo]) { [IO.Directory]::Delete($Path) } else { [IO.File]::Delete($Path) }
    if (Test-Present $Path) { Stop-Failed ('the link could not be removed: ' + $Path) }
    return
  }
  if ($item -is [IO.DirectoryInfo]) {
    Remove-LinksUnder $Path
    Remove-Item -LiteralPath $Path -Recurse -Force
  } else {
    Remove-Item -LiteralPath $Path -Force
  }
}
function Assert-LinksInside([string]$Path, [string]$What) {
  $base = Resolve-NormalPath $Path
  foreach ($link in (Get-ReparsePoints $base)) {
    $target = ''
    if (-not (Test-SamePath $link $base)) { $target = Get-LinkTarget $link }
    if (-not $target -or -not (Test-Within $target $base)) {
      Stop-Failed ($What + ' is or holds a junction or link that leads outside it, so its access was not changed')
    }
  }
}
function Set-PathPrivateAcl([string]$Path, [string]$OwnerSid, [bool]$IsContainer) {
  $sec = if ($IsContainer) { [IO.Directory]::GetAccessControl($Path) } else { [IO.File]::GetAccessControl($Path) }
  $sec.SetAccessRuleProtection($true, $false)
  foreach ($rule in @($sec.GetAccessRules($true, $true, [Security.Principal.SecurityIdentifier]))) {
    [void]$sec.RemoveAccessRuleSpecific($rule)
  }
  $inherit = if ($IsContainer) { [Security.AccessControl.InheritanceFlags]'ContainerInherit, ObjectInherit' } else { [Security.AccessControl.InheritanceFlags]::None }
  foreach ($accountSid in @($OwnerSid, 'S-1-5-18', 'S-1-5-32-544')) {
    $sec.AddAccessRule([Security.AccessControl.FileSystemAccessRule]::new(
      [Security.Principal.SecurityIdentifier]::new($accountSid),
      [Security.AccessControl.FileSystemRights]::FullControl,
      $inherit,
      [Security.AccessControl.PropagationFlags]::None,
      [Security.AccessControl.AccessControlType]::Allow
    ))
  }
  if ($IsContainer) { [IO.Directory]::SetAccessControl($Path, $sec) } else { [IO.File]::SetAccessControl($Path, $sec) }
  $acl = Get-Acl -LiteralPath $Path
  if (-not $acl.AreAccessRulesProtected) { Stop-Failed ('entry still inherits access: ' + $Path) }
  $foreign = @($acl.Access | Where-Object { @($OwnerSid, 'S-1-5-18', 'S-1-5-32-544') -notcontains $_.IdentityReference.Translate([Security.Principal.SecurityIdentifier]).Value })
  if ($foreign.Count -gt 0) { Stop-Failed ('entry grants access to another account: ' + $Path) }
}
function Protect-Folder([string]$Path, [string]$What) {
  Assert-LinksInside $Path $What
  $sid = [Security.Principal.WindowsIdentity]::GetCurrent().User.Value
  Set-PathPrivateAcl $Path $sid $true
  Write-Step ($What + ' is restricted to the owner, SYSTEM and Administrators')
}
# Hardens moved entries without following reparse points (bundle links inside .dsh legitimately point outside).
function Protect-TreeDescendants([string]$TargetPath, [string]$What) {
  $walk = Walk-NoFollow $TargetPath
  if ($walk.StartIsLink) { Stop-Failed ($What + ' is itself a junction or link') }
  $sid = [Security.Principal.WindowsIdentity]::GetCurrent().User.Value
  foreach ($d in $walk.Dirs) { Set-PathPrivateAcl $d.FullName $sid $true }
  foreach ($f in $walk.Files) { Set-PathPrivateAcl $f.FullName $sid $false }
}

# ---------- owner go file and confirmation ----------
function Get-GoFolder {
  if ($Rehearsal) { return (Join-Path (Split-Path -Parent $script:Root) 'go') }
  return 'C:\her-orch\127\go'
}
function Get-GoLedger { return (Join-Path (Split-Path -Parent (Get-GoFolder)) 'go-claimed.txt') }
function Use-GoLedger([string]$Identity) {
  $ledger = Get-GoLedger
  [void][IO.Directory]::CreateDirectory((Split-Path -Parent $ledger))
  Assert-NoLinkAbove (Split-Path -Parent $ledger) 'the go ledger'
  $stream = $null
  try { $stream = [HerCleanup127Native]::OpenExclusivePlain($ledger) } catch { Stop-Refused 'the go ledger is held by another run' }
  if ($null -eq $stream) { Stop-Refused 'the go ledger is a link or a folder' }
  try {
    $reader = [IO.StreamReader]::new($stream, [Text.ASCIIEncoding]::new(), $false, 4096, $true)
    $lines = Split-Lines ($reader.ReadToEnd())
    $seen = @($lines) -contains $Identity
    $bytes = [Text.ASCIIEncoding]::new().GetBytes($Identity + "`r`n")
    [void]$stream.Seek(0, [IO.SeekOrigin]::End)
    $stream.Write($bytes, 0, $bytes.Length)
    $stream.Flush($true)
    return $seen
  } finally { $stream.Dispose() }
}
function Test-OwnerGoLine([string[]]$Lines, [string]$Word) {
  $all = @($Lines)
  return ($all.Count -eq 1 -and [string]::Equals($all[0], $Word, [StringComparison]::Ordinal))
}
function Test-GoAge([DateTime]$WrittenUtc, [DateTime]$NowUtc) {
  $age = $NowUtc - $WrittenUtc
  return ($age.TotalMinutes -ge -5 -and $age.TotalHours -le 2)
}
function Claim-OwnerGo {
  $path = Resolve-NormalPath $OwnerGoFile
  $folder = Resolve-NormalPath (Get-GoFolder)
  if (-not (Test-SamePath (Split-Path -Parent $path) $folder)) { Stop-Refused 'the owner go file must lie directly in the go folder' }
  if (Test-Within $path $script:Root) { Stop-Refused 'the owner go file must lie outside the install root' }
  Assert-NoLinkAbove $folder 'the owner go file'
  Assert-RehearsalPath $folder
  $expected = [HerCleanup127Native]::LongPath($folder) + '\' + (Split-Path -Leaf $path)
  $claim = [HerCleanup127Native]::OpenGoFile($path, $expected)
  try {
    $status = [string]$claim.Status
    if (@('ok', 'aliased', 'toolarge') -contains $status) {
      $seen = Use-GoLedger ([string]$claim.Identity)
      if ($status -eq 'ok' -and $seen) { $status = 'replayed' }
      if (-not $claim.Delete()) { Stop-Failed 'the owner go file could not be deleted' }
    }
    $script:GoClaim = [pscustomobject]@{ Status = $status; Identity = [string]$claim.Identity; Written = [string]$claim.Written; Text = [string]$claim.Text }
  } finally { $claim.Close() }
  switch ($script:GoClaim.Status) {
    'ok' { return }
    'missing' { Stop-Refused 'the owner go file is not there' }
    'busy' { Stop-Refused 'the owner go file is held by another run' }
    'link' { Stop-Refused 'the owner go file is a junction, link or folder' }
    'moved' { Stop-Refused 'the owner go file path is redirected' }
    'aliased' { Stop-Refused 'the owner go file has more than one name; it was deleted' }
    'toolarge' { Stop-Refused 'the owner go file is larger than one line; it was deleted' }
    'replayed' { Stop-Refused 'the owner go file identity was already used' }
    default { Stop-Refused 'the owner go file could not be read' }
  }
}
function Confirm-Owner([string]$Word, [string]$Summary) {
  Write-Step $Summary
  if ($OwnerGoFile) {
    $written = [DateTime]::FromFileTimeUtc([long]$script:GoClaim.Written)
    if (-not (Test-GoAge $written ([DateTime]::UtcNow))) { Stop-Refused 'the owner go file is too old or dated in the future; it was deleted' }
    $lines = Split-Lines $script:GoClaim.Text
    if (-not (Test-OwnerGoLine $lines $Word)) { Stop-Refused ('the owner go file must hold one exact line: ' + $Word) }
    Write-Step ('the owner go file names ' + $Word + '; it is deleted')
    return
  }
  if ($Rehearsal -and -not $RehearsalConfirm) { return }
  Write-Step ('Type ' + $Word + ' to go on; anything else stops here with nothing changed')
  $answer = if ($Rehearsal) { [string][Console]::In.ReadLine() } else { Read-Host 'Confirmation' }
  if (-not [string]::Equals($answer, $Word, [StringComparison]::Ordinal)) { Stop-Refused 'the owner did not confirm' }
}

# ---------- domain helpers: keep set, bundle refs, memory/backup protection, tasks ----------
function Test-KeepTopLevelName([string]$Name) {
  foreach ($keep in $KeepNames) {
    if (Test-SamePath $Name $keep) { return $true }
  }
  return $false
}
function Parse-BundleReferences([string]$Text) {
  $entries = [Collections.Generic.List[string]]::new()
  foreach ($line in (Split-Lines $Text)) {
    $trimmed = $line.Trim()
    if ($trimmed) { $entries.Add($trimmed) }
  }
  return ,$entries
}
function Test-ResolvedDisposition([string]$Value) {
  if (-not $Value) { return $false }
  $v = $Value.Trim()
  foreach ($allowed in $ResolvedDispositions) {
    if ($v.Equals($allowed, [StringComparison]::OrdinalIgnoreCase)) { return $true }
  }
  return $false
}
function Parse-BundleDispositions([string]$Path) {
  $raw = Read-Text $Path
  $map = @{}
  $parsedJson = $false
  try {
    $parsed = $raw | ConvertFrom-Json
    if ($parsed -is [Management.Automation.PSCustomObject]) {
      foreach ($prop in @($parsed.PSObject.Properties)) {
        $val = ([string]$prop.Value).Trim()
        if ($val) { $map[$prop.Name.Trim().ToLowerInvariant()] = $val }
      }
      $parsedJson = $true
    }
  } catch { }
  if ($parsedJson) { return $map }
  foreach ($line in (Split-Lines $raw)) {
    $trimmed = $line.Trim()
    if (-not $trimmed -or $trimmed.StartsWith('#')) { continue }
    $eq = $trimmed.IndexOf('=')
    if ($eq -gt 0) {
      $k = $trimmed.Substring(0, $eq).Trim().ToLowerInvariant()
      $v = $trimmed.Substring($eq + 1).Trim()
      if ($k -and $v) { $map[$k] = $v }
    }
  }
  return $map
}
function Get-LegacyTaskList {
  if (-not $LegacyTaskNames) { return @() }
  return @($LegacyTaskNames.Split(',') | ForEach-Object { $_.Trim() } | Where-Object { $_ })
}
function Test-LegacyTaskName([string]$Name) {
  if ($Name -ieq 'HER' -or $Name -ieq 'HER-Elevated-Test') { return $false }
  if ($Rehearsal) { return ($Name -cmatch '^HER-Test-127-[0-9a-f]{32}-(qqbot-[a-z0-9-]+|relay)$') }
  return ($Name.StartsWith('QQBot-', [StringComparison]::OrdinalIgnoreCase) -or $Name.Equals('HER-Relay', [StringComparison]::OrdinalIgnoreCase))
}
function Test-ContainsPathReference([string]$Text, [string[]]$Roots) {
  if (-not $Text) { return $false }
  $normalized = $Text.Replace('/', '\')
  foreach ($legacy in @($Roots)) {
    if (-not $legacy) { continue }
    $needle = (Resolve-NormalPath $legacy).Replace('/', '\')
    if ($normalized.IndexOf($needle, [StringComparison]::OrdinalIgnoreCase) -ge 0) { return $true }
    if ($Text.IndexOf(($needle.Replace('\', '\\')), [StringComparison]::OrdinalIgnoreCase) -ge 0) { return $true }
    if ($Text.IndexOf(($needle.Replace('\', '/')), [StringComparison]::OrdinalIgnoreCase) -ge 0) { return $true }
  }
  return $false
}
function Test-ContainsLegacyReference([string]$Text, [string[]]$LegacyRoots) {
  if (-not $Text) { return $false }
  $normalized = $Text.Replace('/', '\')
  foreach ($marker in $LegacyPathMarkers) {
    if ($normalized.IndexOf($marker, [StringComparison]::OrdinalIgnoreCase) -ge 0) { return $true }
  }
  return (Test-ContainsPathReference $Text $LegacyRoots)
}
function Find-ProtectedArtifacts([string]$Folder, [string]$SourceLabel, [string[]]$Kinds = @('memory', 'backup')) {
  $found = [Collections.Generic.List[object]]::new()
  $walk = Walk-NoFollow $Folder
  if ($walk.StartIsLink) { return ,$found }
  $base = Resolve-NormalPath $Folder
  foreach ($item in $walk.Files) {
    $name = $item.Name
    $kind = ''
    if (($Kinds -contains 'memory') -and ($name -imatch '^memory.*\.db$' -or $name -imatch '^memory.*\.db-(wal|shm|journal)$')) { $kind = 'memory' }
    elseif (($Kinds -contains 'backup') -and ($name -imatch '\.zip$')) { $kind = 'backup' }
    if ($kind) {
      $rel = if ($item.FullName.Length -le $base.Length) { $item.Name } else { $item.FullName.Substring($base.Length + 1) }
      $found.Add([pscustomobject]@{
        Kind = $kind
        SourceLabel = $SourceLabel
        RelativePath = $rel
        FullPath = $item.FullName
        Sha256 = (Get-FileSha $item.FullName)
        Length = $item.Length
      })
    }
  }
  return ,$found
}
function Get-KnownBackupAndArchiveHashes([string]$BackupDestination, [string]$ArchiveRoot) {
  $hashes = @{}
  if ($BackupDestination -and (Test-Present $BackupDestination)) {
    foreach ($art in (Find-ProtectedArtifacts $BackupDestination 'backups' @('backup'))) {
      $hashes[$art.Sha256] = $art.FullPath
    }
  }
  if ($ArchiveRoot -and (Test-Present $ArchiveRoot)) {
    foreach ($art in (Find-ProtectedArtifacts $ArchiveRoot 'archive' @('memory', 'backup'))) {
      $hashes[$art.Sha256] = $art.FullPath
    }
  }
  return $hashes
}
function Collect-UniqueArtifacts([object[]]$Sources, [hashtable]$KnownHashes) {
  $toArchive = [Collections.Generic.List[object]]::new()
  foreach ($src in @($Sources)) {
    if (-not $src.Path -or -not (Test-Present $src.Path)) { continue }
    foreach ($art in (Find-ProtectedArtifacts $src.Path $src.Label)) {
      if (-not $KnownHashes.ContainsKey($art.Sha256)) {
        $toArchive.Add($art)
        $KnownHashes[$art.Sha256] = $art.FullPath
      }
    }
  }
  return ,$toArchive
}
function Format-ArchiveCopyPath([string]$ArchiveRoot, [string]$SourceLabel, [string]$RelativePath, [int]$Version = 1) {
  $suffix = if ($Version -le 1) { '' } else { '-v' + $Version }
  return (Join-Path $ArchiveRoot ('preserved\' + $SourceLabel + $suffix + '\' + $RelativePath))
}
function Resolve-ArchiveCopyTarget([string]$ArchiveRoot, [string]$SourceLabel, [string]$RelativePath, [string]$Sha256) {
  $baseDest = Format-ArchiveCopyPath $ArchiveRoot $SourceLabel $RelativePath 1
  if (-not (Test-Present $baseDest)) { return $baseDest }
  if ((Get-FileSha $baseDest) -ceq $Sha256) { return '' }
  for ($n = 2; $n -lt 999; $n++) {
    $candidate = Format-ArchiveCopyPath $ArchiveRoot $SourceLabel $RelativePath $n
    if (-not (Test-Present $candidate)) { return $candidate }
    if ((Get-FileSha $candidate) -ceq $Sha256) { return '' }
  }
  Stop-Failed ('too many distinct preserved versions for ' + $RelativePath)
}
function Resolve-CliPath {
  if ($CliPath) {
    $p = Resolve-NormalPath $CliPath
    if (-not (Test-Path -LiteralPath $p -PathType Leaf)) { Stop-Refused 'her-cli.exe not found at -CliPath' }
    return $p
  }
  $inCurrent = Join-Path $script:Root 'current\her-cli.exe'
  if (Test-Path -LiteralPath $inCurrent -PathType Leaf) { return $inCurrent }
  Stop-Refused 'her-cli.exe was not found in <install root>\current or -CliPath'
}
function Invoke-Cli([string[]]$Arguments, [string]$Label, [int[]]$Allowed = @(0)) {
  $script:CallNumber++
  $stem = Join-Path $script:Evidence ('{0:D3}-{1}' -f $script:CallNumber, $Label)
  $errorFile = $stem + '.err.txt'
  $previous = $ErrorActionPreference
  $ErrorActionPreference = 'Continue'
  try {
    $output = & $script:Cli @($Arguments + @('--install-root', $script:Root)) 2> $errorFile | Out-String
    $code = $LASTEXITCODE
  } finally { $ErrorActionPreference = $previous }
  Write-Utf8 ($stem + '.out.txt') $output
  if ($Allowed -notcontains $code) { Stop-Refused ($Label + ' exited ' + $code + '; see the evidence folder') }
  return [pscustomobject]@{ Code = $code; Output = $output }
}
function Test-SavedStateMatches([object]$Saved, [object]$Plan) {
  if ($Saved.Rehearsal -isnot [bool] -or $Saved.Rehearsal -ne $Plan.Rehearsal) { return $false }
  foreach ($key in @('Root', 'QuarantineRoot', 'ArchiveRoot', 'DshHome', 'BackupDestination',
                      'OldRuntimeFolder', 'OldRelayFolder', 'OldOpsFolder')) {
    if (-not (Test-SamePath $Saved.$key $Plan.$key)) { return $false }
  }
  return $true
}

# ---------- setup and planning ----------
function Assert-ProductionTargets([string]$Runtime, [string]$Relay, [string]$Ops) {
  if (-not (Test-SamePath $Runtime 'C:\qqbot-rust') -or -not (Test-SamePath $Relay 'C:\her-orch\relay') -or $Ops) {
    Stop-Refused 'production cleanup allows only the retired runtime and relay originals'
  }
}
function Initialize-Run {
  if ($env:OS -ne 'Windows_NT') { Stop-Refused 'this script runs on Windows only' }
  if ($PSVersionTable.PSVersion.Major -ne 5 -or $PSVersionTable.PSVersion.Minor -ne 1) { Stop-Refused 'run this script in Windows PowerShell 5.1' }
  if ($Production -eq $Rehearsal) { Stop-Refused 'pass -Production for live cleanup or -Rehearsal for a rehearsal, exactly one' }
  if ($OwnerGoFile -and $Mode -eq 'Inventory') { Stop-Refused 'Inventory changes nothing and takes no owner go file' }
  $script:Root = Resolve-NormalPath $InstallRoot
  $script:Temp = Resolve-NormalPath ([IO.Path]::GetTempPath())
  if ($Rehearsal -and (-not (Test-Within $script:Root $script:Temp) -or (Test-SamePath $script:Root $script:Temp))) {
    Stop-Refused 'a rehearsal install root must lie strictly inside the temporary folder'
  }
  if ($OwnerGoFile) { Claim-OwnerGo }
  if ($env:HER_INSTALL_ROOT) { Stop-Refused 'HER_INSTALL_ROOT is set; open a new PowerShell without it' }
  if ($OwnerGoFile -and $RehearsalConfirm) { Stop-Refused 'pass either -RehearsalConfirm or -OwnerGoFile, not both' }
  if ($Rehearsal) {
    if (-not $env:HER_TASK_SCHEDULER_FILE -or -not (Test-Within $env:HER_TASK_SCHEDULER_FILE $script:Temp) -or (Test-Within $env:HER_TASK_SCHEDULER_FILE $script:Root)) {
      Stop-Refused 'a rehearsal needs HER_TASK_SCHEDULER_FILE inside the temporary folder, outside the install root'
    }
    Assert-RehearsalPath $script:Root
    Assert-RehearsalPath $env:HER_TASK_SCHEDULER_FILE
    if (-not $ProfileFolder) { Stop-Refused 'a rehearsal needs -ProfileFolder inside the temporary folder' }
    foreach ($taskName in (Get-LegacyTaskList)) {
      if (-not (Test-LegacyTaskName $taskName)) { Stop-Refused ('rehearsal legacy task name not allowed: ' + $taskName) }
    }
  } else {
    if (-not (Test-SamePath $script:Root 'C:\qqbot')) { Stop-Refused 'the production install root is C:\qqbot' }
    Assert-ProductionTargets (Resolve-NormalPath $OldRuntimeFolder) (Resolve-NormalPath $OldRelayFolder) $OldOpsFolder
    if ($env:HER_TASK_SCHEDULER_FILE) { Stop-Refused 'HER_TASK_SCHEDULER_FILE is set; open a new PowerShell without it' }
    if ($RehearsalAbortAfter -or $RehearsalConfirm) { Stop-Refused 'rehearsal switches need -Rehearsal' }
    if ($Mode -ne 'Inventory' -and -not $OwnerGoFile) {
      $nonInteractive = @([Environment]::GetCommandLineArgs() | Where-Object { $_ -like '-noni*' })
      if (-not [Environment]::UserInteractive -or $nonInteractive.Count -gt 0) { Stop-Refused 'production runs need an interactive PowerShell without -NonInteractive' }
      if ([Console]::IsInputRedirected) { Stop-Refused 'production runs need keyboard input; the input of this PowerShell is redirected' }
    }
    $principal = [Security.Principal.WindowsPrincipal]::new([Security.Principal.WindowsIdentity]::GetCurrent())
    if (-not $principal.IsInRole([Security.Principal.WindowsBuiltInRole]::Administrator)) { Stop-Refused 'run this script from an administrator PowerShell' }
  }
  Assert-NoLinkAbove $script:Root 'the install root'
  $script:ProfilePath = if ($ProfileFolder) { $ProfileFolder } else { $env:USERPROFILE }
  $script:ProfilePath = Resolve-NormalPath $script:ProfilePath
  Assert-RehearsalPath $script:ProfilePath
  Assert-NoLinkAbove $script:ProfilePath 'the profile folder'
  $base = Resolve-NormalPath $EvidenceRoot
  Assert-RehearsalPath $base
  Assert-NoLinkAbove $base 'the evidence folder'
  if ($Production) {
    foreach ($profileRoot in (Get-ProfileRoots)) {
      if (Test-Within $base $profileRoot) { Stop-Refused 'the evidence folder must not be under the account profile' }
    }
  }
  if (Test-Within $base $script:Root) { Stop-Refused 'the evidence folder must be outside the install root' }
  [void][IO.Directory]::CreateDirectory($base)
  $runLock = Join-Path (Split-Path -Parent (Get-GoFolder)) 'cleanup-run.lock'
  [void][IO.Directory]::CreateDirectory((Split-Path -Parent $runLock))
  Assert-NoLinkAbove (Split-Path -Parent $runLock) 'the run lock'
  try { $script:RunLockStream = [HerCleanup127Native]::OpenExclusivePlain($runLock) } catch { Stop-Refused 'another run of this script is active' }
  if ($null -eq $script:RunLockStream) { Stop-Refused 'the run lock is a link or a folder' }
  try { $script:LockStream = [IO.File]::Open((Join-Path $base 'cleanup.lock'), [IO.FileMode]::OpenOrCreate, [IO.FileAccess]::ReadWrite, [IO.FileShare]::None) }
  catch { Stop-Refused 'another run of this script is active' }
  $script:Evidence = Join-Path $base ($Mode.ToLowerInvariant() + '-' + [DateTime]::UtcNow.ToString('yyyyMMdd-HHmmss-fff'))
  if (Test-Present $script:Evidence) { Stop-Refused 'the evidence folder for this run already exists' }
  [void][IO.Directory]::CreateDirectory($script:Evidence)
  $script:Log = Join-Path $script:Evidence 'log.txt'
  Write-Step ('mode ' + $Mode + '; evidence ' + $script:Evidence)
  if ($null -ne $script:GoClaim) {
    Write-Log ('owner go file claimed and deleted at the start of this run; identity ' + $script:GoClaim.Identity)
  }
}

function Get-CleanupPlan {
  $plan = [ordered]@{}
  $plan.Root = $script:Root
  $plan.Rehearsal = [bool]$Rehearsal
  $plan.QuarantineRoot = Resolve-NormalPath $QuarantineRoot
  $plan.ArchiveRoot = Resolve-NormalPath $ArchiveRoot
  $plan.DshHome = Join-Path $script:ProfilePath '.dsh'
  $plan.OldRuntimeFolder = if ($OldRuntimeFolder) { Resolve-NormalPath $OldRuntimeFolder } else { '' }
  $plan.OldRelayFolder = if ($OldRelayFolder) { Resolve-NormalPath $OldRelayFolder } else { '' }
  $plan.OldOpsFolder = if ($OldOpsFolder) { Resolve-NormalPath $OldOpsFolder } else { '' }
  $plan.BackupDestination = Join-Path $script:Root 'backups'
  $plan.KeepTopLevel = @()
  $plan.QuarantineItems = @()
  $plan.ArchiveData = $null
  $plan.ExternalDeleteFolders = @()
  $plan.AttemptDeleteFolders = @()
  $plan.UniqueArtifactsToArchive = @()
  $plan.LegacyTasks = @()

  foreach ($p in @($plan.QuarantineRoot, $plan.ArchiveRoot, $plan.DshHome, $plan.OldRuntimeFolder, $plan.OldRelayFolder, $plan.OldOpsFolder)) {
    if (-not $p) { continue }
    if (-not (Test-Disjoint $p $ProtectedOpsRoot)) {
      Stop-Refused ('cleanup target must not overlap protected ops folder: ' + $ProtectedOpsRoot)
    }
    Assert-RehearsalPath $p
    Assert-NoLinkAbove $p 'a cleanup path'
  }
  if (-not (Test-Disjoint $plan.ArchiveRoot $plan.Root)) { Stop-Refused 'ArchiveRoot and InstallRoot must be disjoint' }
  if (-not (Test-Disjoint $plan.ArchiveRoot $plan.QuarantineRoot)) { Stop-Refused 'ArchiveRoot and QuarantineRoot must be disjoint' }
  if (-not (Test-Disjoint $plan.QuarantineRoot $plan.Root)) { Stop-Refused 'QuarantineRoot and InstallRoot must be disjoint' }
  foreach ($ext in @($plan.OldRuntimeFolder, $plan.OldRelayFolder, $plan.OldOpsFolder, $plan.DshHome)) {
    if (-not $ext) { continue }
    if (-not (Test-Disjoint $ext $plan.ArchiveRoot)) { Stop-Refused 'external cleanup target must be disjoint from ArchiveRoot' }
    if (-not (Test-Disjoint $ext $plan.Root)) { Stop-Refused 'external cleanup target must be disjoint from InstallRoot' }
    if (-not (Test-Disjoint $ext $plan.QuarantineRoot)) { Stop-Refused 'external cleanup target must be disjoint from QuarantineRoot' }
  }

  # 1. Positive cutover proof
  try {
    if (-not (Test-Path -LiteralPath $script:Root -PathType Container)) { Stop-Refused 'the install root does not exist' }
    $currentLink = Join-Path $script:Root 'current'
    $currentItem = Get-Item -LiteralPath $currentLink -Force -ErrorAction SilentlyContinue
    if ($null -eq $currentItem -or -not ($currentItem.Attributes -band [IO.FileAttributes]::ReparsePoint)) {
      Add-Blocker 'current junction is missing or not a reparse point'
    } else {
      $currentTarget = Get-LinkTarget $currentLink
      $releasesDir = Join-Path $script:Root 'releases'
      if (-not $currentTarget -or (Test-SamePath $currentTarget $releasesDir) -or -not (Test-Within $currentTarget $releasesDir)) {
        Add-Blocker 'current junction does not resolve strictly inside <install root>\releases'
      }
      foreach ($bin in @('her.exe', 'her-cli.exe')) {
        $binPath = Join-Path $currentLink $bin
        $binItem = Get-Item -LiteralPath $binPath -Force -ErrorAction SilentlyContinue
        if ($null -eq $binItem -or ($binItem.Attributes -band [IO.FileAttributes]::ReparsePoint) -or $binItem -is [IO.DirectoryInfo]) {
          Add-Blocker ('current\' + $bin + ' is missing or redirected')
        }
      }
    }
    foreach ($pendingName in $PendingHandoverNames) {
      if (Test-Present (Join-Path $script:Root $pendingName)) {
        Add-Blocker ('handover pending link exists (' + $pendingName + '); finish or recover handover first')
      }
    }
    $restoreLock = Join-Path $script:Root 'runtime\data\locks\update-restore.lock'
    $lockState = [HerCleanup127Native]::TestFileLockFree($restoreLock)
    if ($lockState -ne 'free' -and $lockState -ne 'missing') {
      Add-Blocker ('update-restore.lock is ' + $lockState + '; release handover or restore must be idle')
    }
    $script:Cli = Resolve-CliPath
    $supCheck = Invoke-Cli @('install-root', 'check-supervisor', '--runtime-root', (Join-Path $script:Root 'runtime'), '--executable', (Join-Path $script:Root 'current\her.exe')) 'check-supervisor' @(0, 2)
    if ($supCheck.Code -ne 0 -or $supCheck.Output.Trim() -ne '{"ok":true}') {
      Add-Blocker 'her-cli install-root check-supervisor failed'
    }
  } catch { Add-Failure $_ 'cutover' }

  # 2. Live config, backup destination, and legacy reference scan
  $legacyRoots = @($plan.OldRuntimeFolder, $plan.OldRelayFolder, $plan.OldOpsFolder, $plan.DshHome, (Join-Path $script:Root 'qq-bridge'), (Join-Path $script:Root 'SnowLuma'), (Join-Path $script:Root 'data'))
  try {
    $cfgPath = Join-Path $script:Root 'runtime\config\config.json'
    $depsPath = Join-Path $script:Root 'runtime\dependencies.json'
    if (-not (Test-Path -LiteralPath $cfgPath -PathType Leaf)) { Add-Blocker 'runtime\config\config.json is missing' }
    else {
      $cfgText = Read-Text $cfgPath
      if (Test-ContainsLegacyReference $cfgText $legacyRoots) { Add-Blocker 'runtime\config\config.json still references a legacy path' }
      $cfgObj = $cfgText | ConvertFrom-Json
      $backupCfg = Get-Prop $cfgObj 'backup'
      $configuredBackup = Get-Prop $backupCfg 'dir'
      if ($configuredBackup -is [string] -and $configuredBackup.Trim()) {
        $plan.BackupDestination = Resolve-BackupDestination $script:Root $configuredBackup
      }
    }
    if (-not (Test-Path -LiteralPath $depsPath -PathType Leaf)) { Add-Blocker 'runtime\dependencies.json is missing' }
    else {
      $depsText = Read-Text $depsPath
      if (Test-ContainsLegacyReference $depsText $legacyRoots) { Add-Blocker 'runtime\dependencies.json still references a legacy path' }
    }
    Assert-NoLinkAbove $plan.BackupDestination 'the backup destination'
    Assert-RehearsalPath $plan.BackupDestination
    if (-not (Test-Path -LiteralPath $plan.BackupDestination -PathType Container)) {
      Add-Blocker 'the effective backup destination directory does not exist'
    }
    foreach ($delRoot in @($plan.QuarantineRoot, $plan.OldRuntimeFolder, $plan.OldRelayFolder, $plan.OldOpsFolder, $plan.DshHome)) {
      if ($delRoot -and -not (Test-Disjoint $delRoot $plan.BackupDestination)) {
        Add-Blocker ('cleanup target overlaps effective backup destination: ' + $delRoot)
      }
    }
  } catch { Add-Failure $_ 'configuration' }

  # 3. HER scheduled task check
  try {
    if ($Rehearsal) {
      $schedFile = $env:HER_TASK_SCHEDULER_FILE
      if (-not (Test-Path -LiteralPath $schedFile -PathType Leaf)) {
        Add-Blocker 'rehearsal HER_TASK_SCHEDULER_FILE does not exist'
      } else {
        $xmlText = Read-Text $schedFile
        if (Test-ContainsLegacyReference $xmlText $legacyRoots) { Add-Blocker 'the HER task scheduler file still references a legacy path' }
        [xml]$doc = $xmlText
        $execNode = $doc.Task.Actions.Exec
        $cmd = [string]$execNode.Command
        $wd = [string]$execNode.WorkingDirectory
        $enabled = [string]$doc.Task.Settings.Enabled
        if ($enabled -ieq 'false') { Add-Blocker 'the HER scheduled task is disabled' }
        if (-not $cmd -or -not (Test-Within $cmd $script:Root)) { Add-Blocker 'the HER scheduled task command is outside the install root' }
        if (-not $wd -or -not (Test-Within $wd $script:Root)) { Add-Blocker 'the HER scheduled task working directory is outside the install root' }
      }
    } else {
      $herTasks = @(Get-ScheduledTask -TaskPath '\' -ErrorAction Stop | Where-Object { [string]::Equals($_.TaskName, $SupervisorTask, [StringComparison]::Ordinal) })
      if ($herTasks.Count -ne 1) { Add-Blocker ('scheduled task ' + $SupervisorTask + ' was not found') }
      else {
        $t = $herTasks[0]
        if (-not $t.Settings.Enabled) { Add-Blocker ('scheduled task ' + $SupervisorTask + ' is disabled') }
        foreach ($act in @($t.Actions)) {
          $combined = [string]$act.Execute + ' ' + [string]$act.Arguments + ' ' + [string]$act.WorkingDirectory
          if (Test-ContainsLegacyReference $combined $legacyRoots) { Add-Blocker ('scheduled task ' + $SupervisorTask + ' still references a legacy path') }
          if (-not $act.Execute -or -not (Test-Within ([string]$act.Execute) $script:Root)) { Add-Blocker ('scheduled task ' + $SupervisorTask + ' executable is outside the install root') }
        }
      }
    }
    $cmp = Invoke-Cli @('scheduled-task', 'compare') 'task-compare' @(0, 1, 2, 3)
    if ($cmp.Code -ne 0) { Add-Blocker 'her-cli scheduled-task compare failed' }
  } catch { Add-Failure $_ 'her-task' }

  # 4. Running process guard (full image path via IdentifyImage + CommandLine)
  try {
    $blockRoots = [Collections.Generic.List[string]]::new()
    foreach ($r in @($plan.OldRuntimeFolder, $plan.OldRelayFolder, $plan.OldOpsFolder, $plan.DshHome)) { if ($r) { $blockRoots.Add($r) } }
    foreach ($item in [IO.DirectoryInfo]::new($script:Root).GetFileSystemInfos()) {
      if (-not (Test-KeepTopLevelName $item.Name) -and (Test-Disjoint $item.FullName $plan.BackupDestination)) {
        $blockRoots.Add($item.FullName)
      }
    }
    if ($Mode -eq 'Delete' -and (Test-Present $plan.QuarantineRoot)) { $blockRoots.Add($plan.QuarantineRoot) }
    foreach ($proc in @(Get-CimInstance -ClassName Win32_Process)) {
      $pidVal = [uint32]$proc.ProcessId
      if ($pidVal -eq $PID) { continue }
      $ident = [HerCleanup127Native]::IdentifyImage($pidVal)
      $imagePath = if ($ident -and $ident -ne 'gone' -and $ident -ne 'unknown') { $ident } elseif ($proc.ExecutablePath) { [string]$proc.ExecutablePath } else { '' }
      $cmdLine = [string]$proc.CommandLine
      foreach ($br in $blockRoots) {
        if ($imagePath -and ($imagePath -match '^[A-Za-z]:\\') -and (Test-Within $imagePath $br)) {
          Add-Blocker ('running process image is inside legacy target: pid ' + $pidVal)
          break
        }
        if ($cmdLine -and (Test-ContainsPathReference $cmdLine @($br))) {
          Add-Blocker ('running process command line references legacy target: pid ' + $pidVal)
          break
        }
      }
    }
  } catch { Add-Failure $_ 'processes' }

  # 5. Classify top-level items of <root> (never move/quarantine an ancestor of BackupDestination!)
  try {
    $qItems = [Collections.Generic.List[object]]::new()
    $keepList = [Collections.Generic.List[string]]::new()
    $attemptList = [Collections.Generic.List[string]]::new()
    foreach ($item in [IO.DirectoryInfo]::new($script:Root).GetFileSystemInfos()) {
      $name = $item.Name
      if (-not (Test-SinglePathSegment $name)) {
        Add-Blocker ('invalid top-level path component: ' + $name)
        continue
      }
      $holdsBackupDest = -not (Test-Disjoint $item.FullName $plan.BackupDestination)
      if ($holdsBackupDest -and ($name -in @('data', 'qq-bridge') -or $name -like 'move-67-attempt-*')) {
        Add-Blocker ('backup destination overlaps required move: ' + $name)
        continue
      }
      if ((Test-KeepTopLevelName $name) -or $holdsBackupDest) {
        $keepList.Add($name)
        continue
      }
      if (Test-SamePath $name 'data') {
        if ($item.Attributes -band [IO.FileAttributes]::ReparsePoint) { Add-Blocker '<root>\data is a junction or link' }
        else { $plan.ArchiveData = [pscustomobject]@{ Name = $name; From = $item.FullName; To = (Join-Path $plan.ArchiveRoot 'data') } }
        continue
      }
      if ($item.Attributes -band [IO.FileAttributes]::ReparsePoint) {
        Add-Blocker ('top-level non-keep item is a junction or link: ' + $name)
        continue
      }
      if ($name -imatch '^move-67-attempt-') { $attemptList.Add($item.FullName) }
      $destSub = if (Test-SamePath $name 'qq-bridge') { 'qq-bridge' } else { 'root\' + $name }
      $qItems.Add([pscustomobject]@{
        Label = $name
        From = $item.FullName
        To = (Join-Path $plan.QuarantineRoot $destSub)
        IsDir = ($item -is [IO.DirectoryInfo])
      })
    }
    if (Test-Present $plan.DshHome) {
      $dshItem = Get-Item -LiteralPath $plan.DshHome -Force
      if ($dshItem.Attributes -band [IO.FileAttributes]::ReparsePoint) {
        Add-Blocker 'profile .dsh is a junction or link'
      } else {
        $qItems.Add([pscustomobject]@{
          Label = 'profile-dsh'
          From = $plan.DshHome
          To = (Join-Path $plan.QuarantineRoot 'profile-dsh')
          IsDir = $true
        })
      }
    }
    $plan.KeepTopLevel = @($keepList | Sort-Object)
    $plan.QuarantineItems = @($qItems)
    $plan.AttemptDeleteFolders = @($attemptList)
  } catch { Add-Failure $_ 'top-level' }

  # 6. Bundle clearance & F2 workspace checks (live DSH + sessions.json always scanned; MoveInventoryDir required when moving bridge/dsh)
  $hasBridgeOrDsh = (Test-Present (Join-Path $script:Root 'qq-bridge')) -or (Test-Present $plan.DshHome)
  try {
    if ($hasBridgeOrDsh) {
      if (-not $MoveInventoryDir) {
        Add-Blocker '-MoveInventoryDir is required before moving qq-bridge or profile .dsh'
      } else {
        $invDir = Resolve-NormalPath $MoveInventoryDir
        Assert-RehearsalPath $invDir
        Assert-NoLinkAbove $invDir 'the #67 inventory folder'
        $invJsonPath = Join-Path $invDir 'inventory.json'
        $bundleRefPath = Join-Path $invDir 'dsh-other-bundle-references.txt'
        if (-not (Test-Path -LiteralPath $invJsonPath -PathType Leaf) -or -not (Test-Path -LiteralPath $bundleRefPath -PathType Leaf)) {
          Add-Blocker '-MoveInventoryDir must contain both inventory.json and dsh-other-bundle-references.txt'
        } else {
          $inv = Read-Json $invJsonPath
          $invRoot = [string](Get-Prop $inv 'Root')
          $invBridge = [string](Get-Prop $inv 'BridgeRoot')
          $invRefCount = Get-Prop $inv 'OtherBundleReferences'
          if (-not $invRoot -or (-not (Test-SamePath $invRoot $script:Root)) -or -not $invBridge -or (-not (Test-SamePath $invBridge (Join-Path $script:Root 'qq-bridge'))) -or $null -eq $invRefCount) {
            Add-Blocker 'inventory.json does not match a valid #67 inventory for this install root'
          } else {
            $bundleEntries = Parse-BundleReferences (Read-Text $bundleRefPath)
            if ([int]$invRefCount -ne $bundleEntries.Count) {
              Add-Blocker 'dsh-other-bundle-references.txt entry count disagrees with inventory.json'
            } elseif ($bundleEntries.Count -gt 0) {
              if (-not $BundleDispositionsFile) {
                Add-Blocker ('dsh-other-bundle-references.txt has ' + $bundleEntries.Count + ' entries; supply -BundleDispositionsFile')
              } else {
                $dispPath = Resolve-NormalPath $BundleDispositionsFile
                Assert-RehearsalPath $dispPath
                Assert-NoLinkAbove $dispPath 'the bundle dispositions file'
                if (-not (Test-Path -LiteralPath $dispPath -PathType Leaf)) { Add-Blocker '-BundleDispositionsFile does not exist' }
                else {
                  $dispMap = Parse-BundleDispositions $dispPath
                  foreach ($entry in $bundleEntries) {
                    $key = $entry.ToLowerInvariant()
                    if (-not $dispMap.ContainsKey($key)) {
                      Add-Blocker ('missing bundle reference disposition for: ' + $entry)
                    } elseif (-not (Test-ResolvedDisposition $dispMap[$key])) {
                      Add-Blocker ('bundle reference disposition must be settled/migrated/ignored/removed/replaced (got "' + $dispMap[$key] + '"): ' + $entry)
                    }
                  }
                }
              }
            }
          }
        }
      }
    }
    # Always verify live DSH workspace (excluding historical conversation sessions/) has zero legacy links or text
    $newDsh = Join-Path $script:Root 'runtime\user\dsh'
    if (Test-Present $newDsh) {
      $dshWalk = Walk-NoFollow $newDsh -SkipTopSubdirs @('sessions')
      if ($dshWalk.StartIsLink) {
        Add-Blocker 'live DSH workspace root (runtime\user\dsh) is a junction or link'
      } else {
        $scanTargets = @($plan.DshHome, (Join-Path $script:Root 'qq-bridge'), $plan.OldRuntimeFolder)
        foreach ($lnk in $dshWalk.Links) {
          $lnkTarget = Get-LinkTarget $lnk.FullName
          if (-not $lnkTarget -or (Test-ContainsPathReference $lnkTarget $scanTargets)) {
            Add-Blocker ('live DSH workspace contains a link to a legacy or invalid target: ' + $lnk.Name)
          }
        }
        $binaryExts = @('.png', '.jpg', '.jpeg', '.gif', '.webp', '.ico', '.woff', '.woff2', '.ttf', '.wasm', '.node', '.exe', '.dll', '.pdb', '.db', '.zip', '.gz')
        foreach ($f in $dshWalk.Files) {
          if ([Array]::IndexOf([string[]]$binaryExts, $f.Extension.ToLowerInvariant()) -ge 0) { continue }
          $txt = $null
          $readErr = ''
          try { $txt = Read-StrictUtf8 $f.FullName }
          catch { $readErr = [string]$_.Exception.Message }
          if ($readErr) {
            Add-Blocker ('live DSH workspace file could not be read as UTF-8: ' + $f.Name)
            continue
          }
          if ($null -ne $txt -and (Test-ContainsLegacyReference $txt $scanTargets)) {
            Add-Blocker ('live DSH workspace still references legacy bundle, old DSH home, or old runtime: ' + $f.Name)
          }
        }
      }
    }
    # F2 check before deleting OldRuntimeFolder: runtime\data\sessions.json must not point to OldRuntimeFolder
    $sessionsPath = Join-Path $script:Root 'runtime\data\sessions.json'
    if ($plan.OldRuntimeFolder -and (Test-Path -LiteralPath $sessionsPath -PathType Leaf)) {
      $sessTxt = Read-Text $sessionsPath
      if (Test-ContainsPathReference $sessTxt @($plan.OldRuntimeFolder)) {
        Add-Blocker 'runtime\data\sessions.json still references OldRuntimeFolder (F2 workspace check failed)'
      }
    }
  } catch { Add-Failure $_ 'bundle-clearance' }

  # 7. Cross-volume check, external delete targets, artifact preservation, and legacy tasks
  try {
    foreach ($m in @($plan.QuarantineItems)) {
      if ((Test-Present $m.From) -and -not (Test-SameVolume $m.From $m.To)) {
        Add-Blocker ('cross-volume move not permitted for ' + $m.Label + '; keep QuarantineRoot on the same volume')
      }
    }
    if ($null -ne $plan.ArchiveData -and -not (Test-SameVolume $plan.ArchiveData.From $plan.ArchiveData.To)) {
      Add-Blocker 'cross-volume move not permitted for data archive; keep ArchiveRoot on the same volume'
    }
    $extDel = [Collections.Generic.List[string]]::new()
    foreach ($ext in @($plan.OldRuntimeFolder, $plan.OldRelayFolder, $plan.OldOpsFolder)) {
      if ($ext -and (Test-Present $ext)) { $extDel.Add($ext) }
    }
    $plan.ExternalDeleteFolders = @($extDel)

    # Scan only ArchiveRoot and BackupDestination (*.zip only) — NEVER open live runtime memory*.db!
    $knownHashes = Get-KnownBackupAndArchiveHashes $plan.BackupDestination $plan.ArchiveRoot
    $sources = [Collections.Generic.List[object]]::new()
    foreach ($m in @($plan.QuarantineItems)) { $sources.Add([pscustomobject]@{ Path = $m.From; Label = $m.Label }) }
    foreach ($ext in @($plan.ExternalDeleteFolders)) { $sources.Add([pscustomobject]@{ Path = $ext; Label = (Split-Path -Leaf $ext) }) }
    if (Test-Present $plan.QuarantineRoot) { $sources.Add([pscustomobject]@{ Path = $plan.QuarantineRoot; Label = 'quarantine-existing' }) }
    $plan.UniqueArtifactsToArchive = Collect-UniqueArtifacts @($sources) $knownHashes

    # Scheduled legacy tasks check (uniform helper)
    $taskTargets = [Collections.Generic.List[object]]::new()
    $allTasks = @(Get-ScheduledTask -TaskPath '\' -ErrorAction Stop)
    $selectedNames = if ($Rehearsal) { Get-LegacyTaskList } else { @($allTasks | Where-Object { Test-LegacyTaskName $_.TaskName } | ForEach-Object { $_.TaskName }) }
    foreach ($name in $selectedNames) {
      $matches = @($allTasks | Where-Object { [string]::Equals($_.TaskName, $name, [StringComparison]::Ordinal) })
      if ($matches.Count -ne 1) { continue }
      $t = $matches[0]
      $enabled = [bool]$t.Settings.Enabled
      $state = [string]$t.State
      if ($enabled -or $state -eq 'Running') {
        Add-Blocker ('legacy task ' + $name + ' is still enabled or running (Enabled=' + $enabled + ', State=' + $state + ')')
      }
      $taskTargets.Add([pscustomobject]@{ Name = $name; Enabled = $enabled; State = $state })
    }
    $plan.LegacyTasks = @($taskTargets)
  } catch { Add-Failure $_ 'targets-and-tasks' }

  return $plan
}

# ---------- modes ----------
function Invoke-Inventory {
  $plan = Get-CleanupPlan
  $copy = [ordered]@{}
  foreach ($key in @($plan.Keys)) { $copy[$key] = $plan[$key] }
  $copy['Blockers'] = @($script:Blockers)
  $projection = Edit-ProjectionStrings (($copy | ConvertTo-Json -Depth 100) | ConvertFrom-Json)
  $escaped = '\' + 'u003cprofile' + '\' + 'u003e'
  $json = ($projection | ConvertTo-Json -Depth 100).Replace($escaped, '<profile>')
  Write-Utf8 (Join-Path $script:Evidence 'inventory.json') $json
  Write-Step ('INVENTORY: ' + $script:Blockers.Count + ' blockers; details in ' + (Join-Path $script:Evidence 'inventory.json'))
  if ($script:Blockers.Count -gt 0) { return 1 }
  return 0
}

function Save-State {
  $script:State.UpdatedAt = [DateTime]::UtcNow.ToString('o')
  $tmp = $script:StatePath + '.tmp'
  Write-JsonFile $tmp $script:State
  Move-Item -LiteralPath $tmp -Destination $script:StatePath -Force
}

function Assert-TreePrivateAcl([string]$TargetPath, [string]$What) {
  $walk = Walk-NoFollow $TargetPath
  if ($walk.StartIsLink) { Stop-Failed ($What + ' is itself a junction or link') }
  $sid = [Security.Principal.WindowsIdentity]::GetCurrent().User.Value
  foreach ($d in $walk.Dirs) {
    $acl = Get-Acl -LiteralPath $d.FullName
    if (-not $acl.AreAccessRulesProtected) { Stop-Failed ($What + ' directory still inherits access: ' + $d.FullName) }
    $foreign = @($acl.Access | Where-Object { @($sid, 'S-1-5-18', 'S-1-5-32-544') -notcontains $_.IdentityReference.Translate([Security.Principal.SecurityIdentifier]).Value })
    if ($foreign.Count -gt 0) { Stop-Failed ($What + ' directory grants access to another account: ' + $d.FullName) }
  }
  foreach ($f in $walk.Files) {
    $acl = Get-Acl -LiteralPath $f.FullName
    if (-not $acl.AreAccessRulesProtected) { Stop-Failed ($What + ' file still inherits access: ' + $f.FullName) }
    $foreign = @($acl.Access | Where-Object { @($sid, 'S-1-5-18', 'S-1-5-32-544') -notcontains $_.IdentityReference.Translate([Security.Principal.SecurityIdentifier]).Value })
    if ($foreign.Count -gt 0) { Stop-Failed ($What + ' file grants access to another account: ' + $f.FullName) }
  }
}
function Test-SinglePathSegment([string]$Segment) {
  if ([string]::IsNullOrWhiteSpace($Segment)) { return $false }
  if ($Segment -eq '.' -or $Segment -eq '..') { return $false }
  if ($Segment.EndsWith(' ') -or $Segment.EndsWith('.')) { return $false }
  if ($Segment.IndexOfAny([IO.Path]::GetInvalidFileNameChars()) -ge 0) { return $false }
  return ($Segment -ceq [IO.Path]::GetFileName($Segment))
}
function Assert-MoveMappings([object[]]$Moves, [string]$QuarantineRoot, [string]$ArchiveRoot, [string]$InstallRoot, [string]$DshHome) {
  $qRootNorm = Resolve-NormalPath $QuarantineRoot
  $aRootNorm = Resolve-NormalPath $ArchiveRoot
  $installNorm = Resolve-NormalPath $InstallRoot
  $dshNorm = Resolve-NormalPath $DshHome
  $bridgeFromNorm = Resolve-NormalPath (Join-Path $installNorm 'qq-bridge')
  foreach ($m in @($Moves)) {
    $kind = [string]$m.Kind
    $toRaw = [string]$m.To
    $fromRaw = [string]$m.From
    $label = [string]$m.Label
    if (-not (Test-SinglePathSegment $label)) { Stop-Failed ('recorded move has invalid label component: ' + $label) }
    if (-not $fromRaw) { Stop-Failed ('recorded move lacks source path for ' + $label) }
    if (-not $toRaw) { Stop-Failed ('recorded move lacks destination path for ' + $label) }
    $from = Resolve-NormalPath $fromRaw
    $to = Resolve-NormalPath $toRaw
    $expectedFrom = ''
    $expectedTo = ''
    if ($kind.Equals('archive', [StringComparison]::Ordinal) -and (Test-SamePath $label 'data')) {
      if (-not (Test-Within $to $aRootNorm) -or (Test-SamePath $to $aRootNorm)) {
        Stop-Failed ('recorded archive destination lies outside ArchiveRoot: ' + $to)
      }
      $expectedFrom = Resolve-NormalPath (Join-Path $installNorm 'data')
      $expectedTo = Resolve-NormalPath (Join-Path $aRootNorm 'data')
    } elseif ($kind.Equals('quarantine', [StringComparison]::Ordinal)) {
      if ((Test-SamePath $label 'data') -or (Test-KeepTopLevelName $label)) { Stop-Failed ('protected move label: ' + $label) }
      if (-not (Test-Within $to $qRootNorm) -or (Test-SamePath $to $qRootNorm)) {
        Stop-Failed ('recorded quarantine destination lies outside QuarantineRoot: ' + $to)
      }
      if ((Test-SamePath $from $bridgeFromNorm) -and (Test-SamePath $label 'qq-bridge')) {
        $expectedFrom = $bridgeFromNorm
        $expectedTo = Resolve-NormalPath (Join-Path $qRootNorm 'qq-bridge')
      } elseif ((Test-SamePath $from $dshNorm) -and (Test-SamePath $label 'profile-dsh')) {
        $expectedFrom = $dshNorm
        $expectedTo = Resolve-NormalPath (Join-Path $qRootNorm 'profile-dsh')
      } else {
        $expectedFrom = Resolve-NormalPath (Join-Path $installNorm $label)
        $expectedTo = Resolve-NormalPath (Join-Path (Join-Path $qRootNorm 'root') $label)
      }
    } else {
      Stop-Failed ('unexpected move kind/label in state.json: ' + $kind + '/' + $label)
    }
    if (-not (Test-SamePath $from $expectedFrom)) {
      Stop-Failed ('recorded source does not match expected mapping for ' + $label + ': ' + $from)
    }
    if (-not (Test-SamePath $to $expectedTo)) {
      Stop-Failed ('recorded destination does not match expected mapping for ' + $label + ': ' + $to)
    }
  }
}
function Confirm-QuarantineDestinations([object[]]$Moves, [string]$QuarantineRoot, [string]$ArchiveRoot, [string]$InstallRoot, [string]$DshHome) {
  Assert-MoveMappings $Moves $QuarantineRoot $ArchiveRoot $InstallRoot $DshHome
  foreach ($m in @($Moves)) {
    $label = [string]$m.Label
    $to = Resolve-NormalPath ([string]$m.To)
    Assert-NoLinkAbove $to ('recorded destination ' + $label)
    if (-not (Test-Present $to)) { Stop-Failed ('recorded destination is missing before completion: ' + $to) }
    Protect-TreeDescendants $to ('verified ' + $label)
    Assert-TreePrivateAcl $to ('verified ' + $label)
  }
}
function New-QuarantineState($Plan, $Attempts, $Planned, $Moves, $Preserved) {
  return [ordered]@{
    v = 1; Root = $Plan.Root; QuarantineRoot = $Plan.QuarantineRoot; ArchiveRoot = $Plan.ArchiveRoot
    DshHome = $Plan.DshHome; Rehearsal = $Plan.Rehearsal; BackupDestination = $Plan.BackupDestination
    OldRuntimeFolder = $Plan.OldRuntimeFolder; OldRelayFolder = $Plan.OldRelayFolder; OldOpsFolder = $Plan.OldOpsFolder
    ExternalDeleteTargets = @($Plan.ExternalDeleteFolders); AttemptDeleteFolders = @($Attempts)
    QuarantineComplete = $false; PlannedMoves = @($Planned); Moves = @($Moves); Preserved = @($Preserved); UpdatedAt = ''
  }
}
function Invoke-Quarantine {
  $priorMoves = @()
  $priorPreserved = @()
  $priorPlanned = @()
  $priorState = $null
  if ($StateFile) {
    $resumePath = Resolve-NormalPath $StateFile
    Assert-RehearsalPath $resumePath
    Assert-NoLinkAbove $resumePath 'the resume state file'
    if (-not (Test-Path -LiteralPath $resumePath -PathType Leaf)) { Stop-Refused 'the -StateFile passed to Quarantine does not exist' }
    $priorState = Read-Json $resumePath
    $priorMoves = @($priorState.Moves)
    $priorPreserved = @($priorState.Preserved)
    $priorPlanned = @($priorState.PlannedMoves)
  }

  $plan = Get-CleanupPlan
  if ($StateFile -and -not (Test-SavedStateMatches $priorState $plan)) {
    Stop-Refused 'the -StateFile passed to Quarantine does not match these roots'
  }
  if (-not $StateFile -and (Test-Present $plan.QuarantineRoot)) {
    $existingQ = [IO.DirectoryInfo]::new($plan.QuarantineRoot).GetFileSystemInfos()
    if (@($existingQ).Count -gt 0) {
      Stop-Refused 'QuarantineRoot already exists and is non-empty; pass -StateFile from the prior Quarantine run to resume, or use an empty QuarantineRoot'
    }
  }

  Assert-MoveMappings ($priorMoves + $priorPlanned) $plan.QuarantineRoot $plan.ArchiveRoot $plan.Root $plan.DshHome
  # Reconcile any PlannedMoves that moved on disk before Save-State completed in an interrupted run.
  $reconciledMoves = [Collections.Generic.List[object]]::new()
  $recordedDestSet = [Collections.Generic.Dictionary[string,bool]]::new([StringComparer]::OrdinalIgnoreCase)
  foreach ($m in $priorMoves) {
    $reconciledMoves.Add($m)
    if ($m.To) { $recordedDestSet[(Resolve-NormalPath ([string]$m.To)).ToLowerInvariant()] = $true }
  }
  foreach ($pm in $priorPlanned) {
    $pmFrom = Resolve-NormalPath ([string]$pm.From)
    $pmTo = Resolve-NormalPath ([string]$pm.To)
    $k = $pmTo.ToLowerInvariant()
    if ($recordedDestSet.ContainsKey($k)) {
      if (-not (Test-Present $pmTo)) { Stop-Refused ('recorded move destination is missing on resume: ' + $pmTo) }
      continue
    }
    $fromExists = Test-Present $pmFrom
    $toExists = Test-Present $pmTo
    if (-not $fromExists -and $toExists) {
      $reconciledMoves.Add($pm)
      $recordedDestSet[$k] = $true
    } elseif ($fromExists) {
      if ($toExists) { Stop-Refused ('planned destination already exists: ' + $pmTo) }
      $pending = @($plan.QuarantineItems) + @($plan.ArchiveData)
      if (-not ($pending | Where-Object { Test-SamePath $_.To $pmTo })) {
        Stop-Refused ('planned move no longer eligible: ' + $pmFrom)
      }
    } else {
      Stop-Refused ('planned move source and destination are both missing on resume: ' + $pmFrom)
    }
  }

  $nothingLeft = (@($plan.QuarantineItems).Count -eq 0 -and $null -eq $plan.ArchiveData -and $plan.UniqueArtifactsToArchive.Count -eq 0)
  if ($nothingLeft) {
    if ($StateFile -and $reconciledMoves.Count -gt 0) {
      Write-Step ('Quarantine resume plan: verify ' + $reconciledMoves.Count + ' recorded destinations')
      Confirm-Owner 'QUARANTINE' ('Confirm verifying and finalizing ' + $reconciledMoves.Count + ' quarantined/archived destinations.')
      $script:StatePath = Join-Path $script:Evidence 'state.json'
      $script:State = New-QuarantineState $plan @($priorState.AttemptDeleteFolders) $priorPlanned @($reconciledMoves) $priorPreserved
      Save-State
      $script:MutationStarted = $true
      Confirm-QuarantineDestinations @($reconciledMoves) $plan.QuarantineRoot $plan.ArchiveRoot $plan.Root $plan.DshHome
      $script:State.QuarantineComplete = $true
      Save-State
      Write-Step ('QUARANTINE DONE (finalized resumed state); state file ' + $script:StatePath)
      return 0
    }
    if (-not $StateFile -and $plan.ExternalDeleteFolders.Count -eq 0 -and $plan.LegacyTasks.Count -eq 0) {
      Stop-Refused 'nothing to quarantine or delete; refusing to certify an empty state file'
    }
    $script:StatePath = Join-Path $script:Evidence 'state.json'
    $script:State = New-QuarantineState $plan @($plan.AttemptDeleteFolders) @() @() @()
    $script:State.QuarantineComplete = $true
    Save-State
    Write-Step ('QUARANTINE DONE (external/task cleanup only); state file ' + $script:StatePath)
    return 0
  }

  # Dry-run listing before confirmation
  Write-Step ('Quarantine plan: ' + $plan.UniqueArtifactsToArchive.Count + ' unique artifacts, ' + $(if ($null -ne $plan.ArchiveData) { '1 data archive, ' } else { '' }) + @($plan.QuarantineItems).Count + ' quarantine moves')
  foreach ($art in $plan.UniqueArtifactsToArchive) { Write-Step ('  preserve ' + $art.Kind + ': ' + $art.SourceLabel + '\' + $art.RelativePath) }
  if ($null -ne $plan.ArchiveData) { Write-Step ('  archive data: ' + $plan.ArchiveData.From + ' -> ' + $plan.ArchiveData.To) }
  foreach ($m in @($plan.QuarantineItems)) { Write-Step ('  quarantine ' + $m.Label + ': ' + $m.From + ' -> ' + $m.To) }

  Confirm-Owner 'QUARANTINE' ('Confirm archiving data and moving ' + @($plan.QuarantineItems).Count + ' legacy items into quarantine. Nothing is deleted.')

  $plannedList = [Collections.Generic.List[object]]::new()
  foreach ($p in $reconciledMoves) { $plannedList.Add($p) }
  if ($null -ne $plan.ArchiveData) {
    $plannedList.Add([ordered]@{ Label = 'data'; From = $plan.ArchiveData.From; To = $plan.ArchiveData.To; Kind = 'archive' })
  }
  foreach ($m in @($plan.QuarantineItems)) {
    $plannedList.Add([ordered]@{ Label = $m.Label; From = $m.From; To = $m.To; Kind = 'quarantine' })
  }

  $mergedAttempts = [Collections.Generic.List[string]]::new()
  if ($null -ne $priorState) {
    foreach ($a in @($priorState.AttemptDeleteFolders)) { if ($a -and -not $mergedAttempts.Contains([string]$a)) { $mergedAttempts.Add([string]$a) } }
  }
  foreach ($a in @($plan.AttemptDeleteFolders)) { if ($a -and -not $mergedAttempts.Contains([string]$a)) { $mergedAttempts.Add([string]$a) } }

  $script:StatePath = Join-Path $script:Evidence 'state.json'
  $script:State = New-QuarantineState $plan @($mergedAttempts) @($plannedList) @($reconciledMoves) $priorPreserved
  Save-State

  $script:MutationStarted = $true
  [void][IO.Directory]::CreateDirectory($plan.ArchiveRoot)
  Protect-Folder $plan.ArchiveRoot 'the archive root'
  if (-not (Test-Present $plan.QuarantineRoot)) {
    [void][IO.Directory]::CreateDirectory($plan.QuarantineRoot)
    Protect-Folder $plan.QuarantineRoot 'the quarantine root'
  } else {
    $qExistingWalk = Walk-NoFollow $plan.QuarantineRoot
    if ($qExistingWalk.StartIsLink) { Stop-Failed 'the quarantine root is a junction or link' }
    $sid = [Security.Principal.WindowsIdentity]::GetCurrent().User.Value
    Set-PathPrivateAcl $plan.QuarantineRoot $sid $true
  }

  # 1. Preserve any unique memory*.db (+ sidecars) and *.zip backup archives without overwriting earlier distinct versions
  foreach ($art in $plan.UniqueArtifactsToArchive) {
    $dest = Resolve-ArchiveCopyTarget $plan.ArchiveRoot $art.SourceLabel $art.RelativePath $art.Sha256
    if (-not $dest) {
      Write-Step ('already preserved identical ' + $art.Kind + ': ' + $art.SourceLabel + '\' + $art.RelativePath)
      continue
    }
    [void][IO.Directory]::CreateDirectory((Split-Path -Parent $dest))
    [IO.File]::Copy($art.FullPath, $dest, $false)
    if ((Get-FileSha $dest) -cne $art.Sha256) { Stop-Failed ('preserved artifact hash mismatch: ' + $art.RelativePath) }
    Protect-TreeDescendants $dest ('preserved ' + $art.RelativePath)
    $script:State.Preserved += [ordered]@{ Source = $art.FullPath; Archive = $dest; Sha256 = $art.Sha256; Kind = $art.Kind }
    Save-State
    Write-Step ('archived unique ' + $art.Kind + ' artifact: ' + $art.SourceLabel + '\' + $art.RelativePath)
  }

  # 2. Archive <root>\data outside <quarantine>
  if ($null -ne $plan.ArchiveData) {
    $from = $plan.ArchiveData.From
    $to = $plan.ArchiveData.To
    if (Test-Present $to) { Stop-Failed ('archive data target already exists: ' + $to) }
    [void][IO.Directory]::CreateDirectory((Split-Path -Parent $to))
    [IO.Directory]::Move($from, $to)
    $script:State.Moves += [ordered]@{ Label = 'data'; From = $from; To = $to; Kind = 'archive' }
    Save-State
    Protect-TreeDescendants $to 'archived data folder'
    Write-Step 'archived <root>\data outside quarantine'
  }

  # 3. Move qq-bridge and profile-dsh (plus other non-keep items) to quarantine, hardening all moved trees
  $bridgeItem = @($plan.QuarantineItems | Where-Object { Test-SamePath $_.Label 'qq-bridge' })
  $dshFromNorm = Resolve-NormalPath $plan.DshHome
  $dshItem = @($plan.QuarantineItems | Where-Object { Test-SamePath (Resolve-NormalPath $_.From) $dshFromNorm })
  $others = @($plan.QuarantineItems | Where-Object { -not (Test-SamePath $_.Label 'qq-bridge') -and -not (Test-SamePath (Resolve-NormalPath $_.From) $dshFromNorm) })
  $ordered = @($bridgeItem) + @($dshItem) + @($others)

  foreach ($item in $ordered) {
    if (Test-Present $item.To) { Stop-Failed ('quarantine destination already exists: ' + $item.To) }
    [void][IO.Directory]::CreateDirectory((Split-Path -Parent $item.To))
    Assert-NoLinkAbove (Split-Path -Parent $item.To) ('quarantine destination parent for ' + $item.Label)
    if ($item.IsDir) { [IO.Directory]::Move($item.From, $item.To) } else { [IO.File]::Move($item.From, $item.To) }
    $script:State.Moves += [ordered]@{ Label = $item.Label; From = $item.From; To = $item.To; Kind = 'quarantine' }
    Save-State
    Protect-TreeDescendants $item.To ('quarantined ' + $item.Label)
    Write-Step ('quarantined ' + $item.Label)
    if ($item.Label -ieq 'qq-bridge' -and $RehearsalAbortAfter -eq 'AfterQqBridgeMove') {
      Write-Step 'REHEARSAL ABORT after AfterQqBridgeMove'
      throw 'REHEARSAL-ABORT'
    }
  }

  # Final destination presence, ancestor, and ACL verification before certifying completion
  Confirm-QuarantineDestinations @($script:State.Moves) $plan.QuarantineRoot $plan.ArchiveRoot $plan.Root $plan.DshHome

  $script:State.QuarantineComplete = $true
  Save-State
  Write-Step ('QUARANTINE DONE; state file ' + $script:StatePath)
  return 0
}

function Get-DeletePlan {
  if (-not $StateFile) { Stop-Refused '-StateFile from a completed Quarantine run is required for Delete' }
  $statePath = Resolve-NormalPath $StateFile
  Assert-RehearsalPath $statePath
  Assert-NoLinkAbove $statePath 'the state file'
  if (-not (Test-Path -LiteralPath $statePath -PathType Leaf)) { Stop-Refused 'the state file does not exist' }
  $saved = Read-Json $statePath
  if ($saved.QuarantineComplete -isnot [bool] -or -not $saved.QuarantineComplete) {
    Stop-Refused 'the quarantine run did not complete (QuarantineComplete is false); finish Quarantine first'
  }

  $plan = Get-CleanupPlan
  if (-not (Test-SavedStateMatches $saved $plan)) {
    Stop-Refused 'the state file roots or external targets do not match this Delete invocation'
  }
  if ((Test-Present (Join-Path $plan.Root 'qq-bridge')) -or (Test-Present $plan.DshHome) -or (Test-Present (Join-Path $plan.Root 'data'))) {
    Stop-Refused 'InstallRoot or profile .dsh still holds unquarantined items; run Quarantine again first'
  }
  if (@($plan.AttemptDeleteFolders).Count -gt 0) {
    Stop-Refused 'InstallRoot still holds an unquarantined move-67-attempt-* folder; run Quarantine first'
  }

  # Enforce strict parity against Quarantine-time ExternalDeleteTargets; verify every recorded archive move still exists
  $savedExt = @($saved.ExternalDeleteTargets | Where-Object { $_ } | ForEach-Object { (Resolve-NormalPath ([string]$_)).ToLowerInvariant() })
  foreach ($curExt in @($plan.ExternalDeleteFolders)) {
    $curNorm = (Resolve-NormalPath $curExt).ToLowerInvariant()
    if ([Array]::IndexOf([string[]]$savedExt, $curNorm) -lt 0) {
      Stop-Refused ('external target was not present in completed Quarantine plan: ' + $curExt)
    }
  }

  # Delete ONLY the recorded quarantine move destinations (plus current eligible external targets validated against state)
  Assert-MoveMappings @($saved.Moves) $plan.QuarantineRoot $plan.ArchiveRoot $plan.Root $plan.DshHome
  $recordedQuarantineTargets = [Collections.Generic.List[string]]::new()
  $recordedIndex = [Collections.Generic.HashSet[string]]::new([StringComparer]::OrdinalIgnoreCase)
  foreach ($mv in @($saved.Moves)) {
    $mvKind = [string]$mv.Kind
    if ($mvKind.Equals('archive', [StringComparison]::Ordinal) -and $mv.To) {
      $archTo = Resolve-NormalPath ([string]$mv.To)
      Assert-NoLinkAbove $archTo 'an archived destination'
      if (-not (Test-Present $archTo)) { Stop-Refused ('archived destination from Quarantine is missing: ' + $archTo) }
    } elseif ($mvKind.Equals('quarantine', [StringComparison]::Ordinal) -and $mv.To) {
      $normTo = Resolve-NormalPath ([string]$mv.To)
      Assert-NoLinkAbove $normTo 'a quarantined destination'
      if (-not $recordedIndex.Add($normTo)) { Stop-Refused 'duplicate quarantine destination' }
      if (Test-Present $normTo) { $recordedQuarantineTargets.Add($normTo) }
    }
  }
  if (Test-Present $plan.QuarantineRoot) {
    $qTopWalk = Walk-NoFollow $plan.QuarantineRoot
    if ($qTopWalk.StartIsLink) { Stop-Refused 'QuarantineRoot is itself a junction or link' }
    $container = Join-Path $plan.QuarantineRoot 'root'
    foreach ($item in (@($qTopWalk.Files) + @($qTopWalk.Links) + @($qTopWalk.Dirs))) {
      if (Test-SamePath $item.FullName $plan.QuarantineRoot) { continue }
      if ((Test-SamePath $item.FullName $container) -and $item -is [IO.DirectoryInfo] -and
          -not ($item.Attributes -band [IO.FileAttributes]::ReparsePoint)) { continue }
      $parent = [IO.Path]::GetDirectoryName($item.FullName)
      if ((Test-SamePath $parent $plan.QuarantineRoot) -or (Test-SamePath $parent $container)) {
        if (-not $recordedIndex.Contains($item.FullName)) {
          Stop-Refused ('QuarantineRoot holds an unrecorded file, folder or link: ' + $item.FullName)
        }
      }
    }
  }

  $deleteTargets = [Collections.Generic.List[string]]::new()
  foreach ($qt in $recordedQuarantineTargets) { $deleteTargets.Add($qt) }
  foreach ($curExt in @($plan.ExternalDeleteFolders)) {
    $normExt = Resolve-NormalPath $curExt
    if (-not $deleteTargets.Contains($normExt)) { $deleteTargets.Add($normExt) }
  }

  foreach ($d in $deleteTargets) {
    Assert-NoLinkAbove $d 'a delete target'
    Assert-RehearsalPath $d
    if (-not (Test-Disjoint $d $ProtectedOpsRoot)) { Stop-Refused ('delete target overlaps protected ops folder: ' + $d) }
    if (-not (Test-Disjoint $d $plan.ArchiveRoot)) { Stop-Refused ('delete target overlaps archive root: ' + $d) }
    if (-not (Test-Disjoint $d $plan.BackupDestination)) { Stop-Refused ('delete target overlaps backup destination: ' + $d) }
    if (-not (Test-Disjoint $d (Join-Path $plan.Root 'runtime'))) { Stop-Refused ('delete target overlaps live runtime: ' + $d) }
    foreach ($keep in @('current', 'last-good', 'releases', 'deps', 'ops', 'herupdate.exe')) {
      $kp = Join-Path $plan.Root $keep
      if (-not (Test-Disjoint $d $kp)) { Stop-Refused ('delete target overlaps keep path: ' + $kp) }
    }
  }

  if ($plan.UniqueArtifactsToArchive.Count -gt 0) {
    Stop-Refused 'unarchived memory DB or backup archive in delete plan; run Quarantine -StateFile first'
  }
  $plan.DeleteTargets = @($deleteTargets)
  return $plan
}
function Invoke-Delete {
  $plan = Get-DeletePlan
  $deleteTargets = $plan.DeleteTargets
  Write-Step ('Delete plan: ' + $deleteTargets.Count + ' paths, ' + @($plan.LegacyTasks).Count + ' legacy tasks')
  foreach ($d in $deleteTargets) { Write-Step ('  delete path: ' + $d) }
  foreach ($t in @($plan.LegacyTasks)) { Write-Step ('  unregister task: ' + $t.Name) }

  Confirm-Owner 'DELETE' ('Ready to permanently delete ' + $deleteTargets.Count + ' recorded quarantine/legacy targets and unregister ' + @($plan.LegacyTasks).Count + ' disabled legacy tasks.')

  # The confirmation can take arbitrarily long. Recheck cutover, task states, paths
  # and preservation before allowing any irreversible action on the listed set.
  $fresh = Get-DeletePlan
  if (-not [string]::Equals(($fresh.DeleteTargets -join "`n"), ($deleteTargets -join "`n"), [StringComparison]::Ordinal) -or
      -not [string]::Equals(($fresh.LegacyTasks.Name -join "`n"), ($plan.LegacyTasks.Name -join "`n"), [StringComparison]::Ordinal)) {
    Stop-Refused 'delete targets changed during confirmation; review a new inventory'
  }
  $script:StatePath = Join-Path $script:Evidence 'delete-state.json'
  $script:State = [ordered]@{ v = 1; Deleted = @(); UnregisteredTasks = @(); UpdatedAt = '' }
  Save-State

  $script:MutationStarted = $true
  $knownHashes = Get-KnownBackupAndArchiveHashes $plan.BackupDestination $plan.ArchiveRoot
  foreach ($d in $deleteTargets) {
    Assert-NoLinkAbove $d 'a delete target'
    foreach ($art in (Find-ProtectedArtifacts $d (Split-Path -Leaf $d))) {
      if (-not $knownHashes.ContainsKey($art.Sha256)) { Stop-Failed ('unarchived memory DB or backup archive in ' + $d) }
    }
    Remove-TreeSafely $d
    $script:State.Deleted += $d
    Save-State
    Write-Step ('deleted reparse-safely: ' + $d)
  }
  if (Test-Present $plan.QuarantineRoot) {
    $qCheck = Walk-NoFollow $plan.QuarantineRoot
    if (-not $qCheck.StartIsLink -and $qCheck.Files.Count -eq 0 -and $qCheck.Links.Count -eq 0) {
      $container = Join-Path $plan.QuarantineRoot 'root'
      if (Test-Present $container) { [IO.Directory]::Delete($container) }
      [IO.Directory]::Delete($plan.QuarantineRoot)
      $script:State.Deleted += $plan.QuarantineRoot
      Save-State
      Write-Step ('removed empty quarantine root: ' + $plan.QuarantineRoot)
    }
  }
  if (Test-Present $plan.QuarantineRoot) { Stop-Failed 'quarantine is not empty after deleting recorded targets' }
  foreach ($t in @($plan.LegacyTasks)) {
    if (-not (Test-LegacyTaskName $t.Name)) { Stop-Failed ('refusing to unregister unexpected task ' + $t.Name) }
    $current = @(Get-ScheduledTask -TaskPath '\' -ErrorAction Stop | Where-Object { [string]::Equals($_.TaskName, $t.Name, [StringComparison]::Ordinal) })
    if ($current.Count -ne 1 -or $current[0].Settings.Enabled -or $current[0].State -ne 'Disabled') {
      Stop-Failed ('legacy task changed before removal: ' + $t.Name)
    }
    Unregister-ScheduledTask -InputObject $current[0] -Confirm:$false -ErrorAction Stop
    $script:State.UnregisteredTasks += $t.Name
    Save-State
    Write-Step ('unregistered legacy task: ' + $t.Name)
  }
  Write-Step 'DELETE DONE'
  return 0
}

# ---------- self-test ----------
function Assert-SelfTest([bool]$Condition, [string]$Label) {
  $script:SelfChecks++
  if (-not $Condition) { throw ('FAILED: SelfTest failed: ' + $Label) }
}
function Invoke-SelfTest {
  $script:SelfChecks = 0
  foreach ($name in @('current', 'last-good', 'releases', 'runtime', 'deps', 'backups', 'ops', 'herupdate.exe', '.current-previous', '.last-good-previous', '.current-next', '.last-good-next', 'update-starts.json', 'update-alert.json')) {
    Assert-SelfTest (Test-KeepTopLevelName $name) ('keep name: ' + $name)
  }
  Assert-SelfTest (-not (Test-KeepTopLevelName 'qq-bridge')) 'qq-bridge is not kept'
  Assert-SelfTest (-not (Test-KeepTopLevelName 'SnowLuma')) 'SnowLuma is not kept'
  Assert-SelfTest (-not (Test-KeepTopLevelName 'data')) 'data is not kept'
  Assert-SelfTest (-not (Test-KeepTopLevelName 'move-67-attempt-1')) 'move-67-attempt is not kept'

  Assert-SelfTest (Test-Disjoint 'C:\qqbot-archive' 'C:\qqbot-quarantine') 'disjoint siblings'
  Assert-SelfTest (-not (Test-Disjoint 'C:\qqbot-quarantine' 'C:\qqbot-quarantine\archive')) 'archive inside quarantine rejected'
  Assert-SelfTest (-not (Test-Disjoint 'C:\qqbot-quarantine\sub' 'C:\qqbot-quarantine')) 'parent/child reversed rejected'
  Assert-SelfTest (-not (Test-Disjoint 'C:\qqbot-archive' 'C:\qqbot-archive')) 'identical rejected'
  Assert-SelfTest (Test-Disjoint 'C:\qqbot' 'C:\qqbot-rust') 'sibling prefix qqbot vs qqbot-rust is disjoint'
  Assert-SelfTest (-not (Test-Disjoint 'C:\her-orch' $ProtectedOpsRoot)) 'parent of protected ops rejected'

  Assert-SelfTest ((Resolve-BackupDestination 'C:\qqbot' 'backups') -ieq 'C:\qqbot\backups') 'relative backup.dir resolves against install root'
  Assert-SelfTest ((Resolve-BackupDestination 'C:\qqbot' 'custom-backups\daily') -ieq 'C:\qqbot\custom-backups\daily') 'nested relative backup.dir resolves against install root'
  Assert-SelfTest ((Resolve-BackupDestination 'C:\qqbot' '\qqbot\snapshots') -ieq 'C:\qqbot\snapshots') 'drive-rooted backup.dir resolves like Rust Path::join'
  $rootedOutsideRefused = $false
  try { $null = Resolve-BackupDestination 'C:\qqbot' '\other\snapshots' } catch { $rootedOutsideRefused = $true }
  Assert-SelfTest $rootedOutsideRefused 'drive-rooted backup.dir outside install root refused'
  Assert-SelfTest ((Format-ArchiveCopyPath 'C:\qqbot-archive' 'old' 'runtime\memory.db' 1) -ieq 'C:\qqbot-archive\preserved\old\runtime\memory.db') 'first preserved version keeps original filename'
  Assert-SelfTest ((Format-ArchiveCopyPath 'C:\qqbot-archive' 'old' 'runtime\memory.db' 2) -ieq 'C:\qqbot-archive\preserved\old-v2\runtime\memory.db') 'second preserved version uses -v2 label'

  $rEmpty = Parse-BundleReferences ''
  $rCrlf = Parse-BundleReferences "`r`n"
  Assert-SelfTest ($rEmpty.Count -eq 0) 'empty string -> 0 bundle refs'
  Assert-SelfTest ($rCrlf.Count -eq 0) 'trailing CRLF only -> 0 bundle refs'
  $parsedRefs = Parse-BundleReferences "state\fixture-index.json`r`nplugins\extra.json`r`n"
  Assert-SelfTest ($parsedRefs.Count -eq 2 -and $parsedRefs[0] -eq 'state\fixture-index.json') 'populated bundle refs parsed'

  Assert-SelfTest (Test-ResolvedDisposition 'settled') 'settled disposition allowed'
  Assert-SelfTest (Test-ResolvedDisposition 'migrated') 'migrated disposition allowed'
  Assert-SelfTest (-not (Test-ResolvedDisposition 'pending')) 'pending disposition refused'

  Assert-SelfTest (Test-SameVolume 'C:\qqbot\data' 'C:\qqbot-archive\data') 'same volume C:'
  Assert-SelfTest (-not (Test-SameVolume 'C:\qqbot\data' 'D:\qqbot-archive\data')) 'cross volume C: vs D:'

  Assert-SelfTest (-not (Test-LegacyTaskName 'HER')) 'HER never treated as legacy'
  Assert-SelfTest (-not (Test-LegacyTaskName 'HER-Elevated-Test')) 'HER-Elevated-Test never treated as legacy'
  Assert-SelfTest (Test-LegacyTaskName 'QQBot-StartAll') 'QQBot-* recognized in prod'
  Assert-SelfTest (-not (Test-LegacyTaskName ('HER-' + [char]0xAD + 'Relay'))) 'different task names remain distinct'
  Assert-SelfTest (-not (Test-OwnerGoLine @(('DEL' + [char]0xAD + 'ETE')) 'DELETE')) 'exact confirmation required'
  Assert-SelfTest (Test-LegacyTaskName 'HER-Relay') 'HER-Relay recognized in prod'

  Assert-SelfTest (Test-OwnerGoLine @('QUARANTINE') 'QUARANTINE') 'go line QUARANTINE'
  Assert-SelfTest (Test-OwnerGoLine @('DELETE') 'DELETE') 'go line DELETE'
  Assert-SelfTest (-not (Test-OwnerGoLine @('DELETE') 'QUARANTINE')) 'wrong go word refused'
  Assert-SelfTest (-not (Test-OwnerGoLine @('DELETE', 'extra') 'DELETE')) 'two-line go file refused'
  $now = [DateTime]::new(2026, 12, 9, 12, 0, 0, [DateTimeKind]::Utc)
  Assert-SelfTest (Test-GoAge ($now.AddMinutes(-119)) $now) 'go file within 2h accepted'
  Assert-SelfTest (-not (Test-GoAge ($now.AddMinutes(-121)) $now)) 'go file >2h refused'
  Assert-SelfTest (-not (Test-GoAge ($now.AddMinutes(6)) $now)) 'go file >5m future refused'

  Assert-SelfTest (Test-ContainsLegacyReference 'path: C:/qqbot/qq-bridge/x' @()) 'qq-bridge forward slash detected'
  Assert-SelfTest (Test-ContainsLegacyReference '{"p":"C:\\qqbot-rust\\r"}' @('C:\qqbot-rust')) 'escaped json legacy path detected'
  Assert-SelfTest (-not (Test-ContainsLegacyReference 'C:\qqbot\runtime\user\dsh\bundles\b' @('C:\qqbot-rust'))) 'new layout clean'

  Assert-SelfTest (Test-SinglePathSegment ' legacy') 'preserve leading spaces on valid names'
  Assert-SelfTest (-not (Test-SinglePathSegment 'legacy ')) 'reject trailing spaces'
  Assert-SelfTest (-not (Test-SinglePathSegment 'legacy.')) 'reject trailing dots'
  Assert-SelfTest (Test-SinglePathSegment 'SnowLuma') 'single path segment accepted'
  Assert-SelfTest (-not (Test-SinglePathSegment '..\escape')) 'parent traversal label rejected'
  Assert-SelfTest (-not (Test-SinglePathSegment 'a\b')) 'multi-segment label rejected'
  Assert-SelfTest (-not (Test-SinglePathSegment '..')) 'dot-dot label rejected'

  foreach ($invalid in @(
    @{ Runtime = ('C:\qqbot-' + [char]0xAD + 'rust'); Relay = 'C:\her-orch\relay'; Ops = '' },
    @{ Runtime = 'C:\unexpected'; Relay = 'C:\her-orch\relay'; Ops = '' },
    @{ Runtime = 'C:\qqbot-rust'; Relay = 'C:\unexpected'; Ops = '' },
    @{ Runtime = 'C:\qqbot-rust'; Relay = 'C:\her-orch\relay'; Ops = 'C:\extra' }
  )) {
    $refused = $false
    try { Assert-ProductionTargets @invalid } catch { $refused = $_.Exception.Message.StartsWith('REFUSED: production cleanup allows only') }
    Assert-SelfTest $refused 'reject arbitrary external originals'
  }
  $profilePlan = @{ Root = 'C:\root'; QuarantineRoot = 'C:\q'; ArchiveRoot = 'C:\a'; DshHome = 'C:\profile\.dsh'
    OldRuntimeFolder = ''; OldRelayFolder = ''; OldOpsFolder = ''; BackupDestination = 'C:\root\backups'; Rehearsal = $true }
  $profileState = $profilePlan.Clone()
  Assert-SelfTest (Test-SavedStateMatches $profileState $profilePlan) 'matching saved roots accepted'
  $profileState.DshHome = 'C:\other\.dsh'
  Assert-SelfTest (-not (Test-SavedStateMatches $profileState $profilePlan)) 'profile path must match the journal'
  $travRefused = $false
  try {
    Assert-MoveMappings @([pscustomobject]@{ Kind = 'quarantine'; Label = '..\escape'; From = 'C:\qqbot\SnowLuma'; To = 'C:\escape' }) 'C:\qqbot-quarantine' 'C:\qqbot-archive' 'C:\qqbot' 'C:\profile\.dsh'
  } catch { $travRefused = $_.Exception.Message.StartsWith('FAILED: recorded move has invalid label component:') }
  Assert-SelfTest $travRefused 'malformed traversal label refused by destination verifier'

  $outsideRefused = $false
  try {
    Assert-MoveMappings @([pscustomobject]@{ Kind = 'quarantine'; Label = 'SnowLuma'; From = 'C:\qqbot\SnowLuma'; To = 'C:\outside\SnowLuma' }) 'C:\qqbot-quarantine' 'C:\qqbot-archive' 'C:\qqbot' 'C:\profile\.dsh'
  } catch { $outsideRefused = $_.Exception.Message.StartsWith('FAILED: recorded quarantine destination lies outside QuarantineRoot:') }
  Assert-SelfTest $outsideRefused 'outside QuarantineRoot destination refused by destination verifier'

  Write-Step ('PASS self-test: ' + $script:SelfChecks + ' checks')
}

# ---------- main ----------
$exitCode = 1
try {
  if ($Mode -eq 'SelfTest') {
    Invoke-SelfTest
    $exitCode = 0
  } else {
    Initialize-Run
    switch ($Mode) {
      'Inventory' { $exitCode = [int](@(Invoke-Inventory)[-1]) }
      'Quarantine' { $exitCode = [int](@(Invoke-Quarantine)[-1]) }
      'Delete' { $exitCode = [int](@(Invoke-Delete)[-1]) }
    }
  }
} catch {
  $message = [string]$_.Exception.Message
  if ($message -eq 'REHEARSAL-ABORT') {
    $exitCode = 4
  } else {
    Write-Log ('stopped: ' + $message)
    Write-Step ('STOPPED: ' + (Get-SafeMessage $message))
    if ($script:MutationStarted) { $exitCode = 2 } else { $exitCode = 1 }
  }
} finally {
  if ($null -ne $script:LockStream) { $script:LockStream.Dispose() }
  if ($null -ne $script:RunLockStream) { $script:RunLockStream.Dispose() }
}
Write-Step ('exit ' + $exitCode)
exit $exitCode
