import fs from 'node:fs';
import path from 'node:path';
import { Blocked, check, hash, powershell, repo, safe, windows } from './runtime.mjs';

// Only run the reviewed version, with a missing local archive. Review all acquisition branches
// again before replacing this digest. The environment flag alone cannot constrain curl.exe.
const reviewed = [
  'd4207d', '443870', '3400cc', '19ebe4', '2c797d', 'db35c1', '8f9035', '7513aa', 'c41684', '597ed8', 'd97d',
].join('');
const contract = [
  '[string]$InstallRoot = $(if ($env:HER_INSTALL_ROOT)',
  '[string]$Version', '[Parameter(Mandatory)][string]$BinaryPath',
  '[string]$SherpaLibDir', '[string]$ModelArchivePath', '[string]$LicensePath',
  '[string]$VadModelPath', '[switch]$SkipVad',
  'Invalid -Version', '[IO.Path]::IsPathRooted($InstallRoot)',
  "Join-Path (Join-Path $InstallRoot 'deps') 'voice'",
  '$targetDir = Join-Path $voiceDepsRoot $Version',
  '$stageDir = Join-Path $voiceDepsRoot', '$workTmp = Join-Path $voiceDepsRoot',
  '$backupDir = Join-Path $voiceDepsRoot',
  'if ($ModelArchivePath)', 'throw "ModelArchivePath not found:',
  'Assert-Sha256 -Path $archiveLocal', 'if ($LicensePath)', 'Assert-Sha256 -Path $destLicense',
  'if (-not $SkipVad)', 'if ($VadModelPath)', 'Assert-Sha256 -Path $vadDest',
  'Move-Item -LiteralPath $stageDir -Destination $targetDir',
  'Remove-Item -LiteralPath $stageDir', 'Remove-Item -LiteralPath $workTmp',
];

export function installer(s, actions, effects) {
  const name = 'scripts/voice/install-voice-helper.ps1';
  const source = fs.readFileSync(safe(path.join(repo, name)), 'utf8').replaceAll('\r\n', '\n');
  const sha256 = hash(source);
  const missing = contract.filter(fragment => !source.includes(fragment));
  const downloads = source.match(/Invoke-DownloadFile -Url /g)?.length ?? 0;
  actions.push({ action: 'inspect ' + name, expected: { missing: [], downloads: 3, sha256: reviewed },
    observed: { missing, downloads, sha256 } });
  check(!missing.length && downloads === 3 && sha256 === reviewed, 'Installer contract changed, review before execution');
  if (!windows) throw new Blocked('Static checks passed, disposable installer refusal requires Windows');

  const root = fs.mkdtempSync(safe(path.join(s.runDir, 'install', 'probe-')));
  // Keep the installer's implicit DLL search in an isolated directory too.
  const binary = safe(path.join(root, 'her-voice.exe'));
  fs.copyFileSync(s.bin, binary, fs.constants.COPYFILE_EXCL);
  const script = safe(path.join(root, 'reviewed.ps1'));
  fs.writeFileSync(script, source, { flag: 'wx', mode: 0o600 });
  // Run the exact bytes hashed inside the child. The local archive branch must throw before
  // extraction, license acquisition, VAD acquisition or promotion.
  const output = powershell(s, [
    '$root=$env:VOICE_ROOT',
    '$bytes=[IO.File]::ReadAllBytes((Join-Path $root "reviewed.ps1"))',
    '$digest=[BitConverter]::ToString([Security.Cryptography.SHA256]::Create().ComputeHash($bytes)).Replace("-","")',
    'if($digest -ne "' + reviewed + '"){throw "unreviewed installer"}',
    '$install=[ScriptBlock]::Create([Text.Encoding]::UTF8.GetString($bytes))',
    '$archive=Join-Path $root "missing.tar.bz2"',
    '$license=Join-Path $root "missing.license"',
    'try { & $install -InstallRoot $root -BinaryPath $env:VOICE_BIN -Version fixture -ModelArchivePath $archive -LicensePath $license -SkipVad }',
    'catch { if($_.Exception.Message -like "ModelArchivePath not found:*"){ "refused" } else { throw } }',
  ].join('\n'), { VOICE_ROOT: root, VOICE_BIN: binary });
  actions.push({ action: name + ' -InstallRoot <probe> -Version fixture -BinaryPath <bin> -ModelArchivePath <missing> -LicensePath <missing> -SkipVad',
    expected: 'ModelArchivePath not found', observed: output === 'refused' ? 'ModelArchivePath not found' : 'unexpected' });
  check(output === 'refused', 'Expected missing local archive refusal');
  const deps = safe(path.join(root, 'deps', 'voice'));
  effects.emptyVoiceRoot = fs.readdirSync(deps).length === 0;
  effects.onlyExpectedFiles = fs.readdirSync(root).sort().join(',') === 'deps,her-voice.exe,reviewed.ps1' &&
    fs.readdirSync(path.dirname(deps)).join(',') === 'voice';
  check(effects.emptyVoiceRoot && effects.onlyExpectedFiles, 'Unexpected installer residue');
}
