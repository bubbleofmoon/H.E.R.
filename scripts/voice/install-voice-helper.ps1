# Install her-voice helper binary and SenseVoice-Small int8 (+ optional Silero VAD) into <install-root>/deps/voice/<version>/.
[CmdletBinding()]
param(
  [string]$InstallRoot = $(if ($env:HER_INSTALL_ROOT) { $env:HER_INSTALL_ROOT } else { 'C:\qqbot' }),
  [string]$Version = '0.1.0',
  [Parameter(Mandatory)][string]$BinaryPath,
  [string]$SherpaLibDir = '',
  [string]$ModelArchivePath = '',
  [string]$LicensePath = '',
  [string]$VadModelPath = '',
  [switch]$SkipVad
)

$ErrorActionPreference = 'Stop'

$SenseVoiceArchiveName = 'sherpa-onnx-sense-voice-zh-en-ja-ko-yue-int8-2024-07-17.tar.bz2'
$SenseVoiceUrl = "https://github.com/k2-fsa/sherpa-onnx/releases/download/asr-models/$SenseVoiceArchiveName"
$SenseVoiceSha256 = '7d1efa2138a65b0b488df37f8b89e3d91a60676e416f515b952358d83dfd347e'

$SenseVoiceLicenseUrl = 'https://raw.githubusercontent.com/FunAudioLLM/SenseVoice/main/LICENSE'
$SenseVoiceLicenseSha256 = '4bc3bffe14ebe38cc67309991e04f92866835eac1c5e2e1abd37163f67c6de5f'

$SileroVadName = 'silero_vad.onnx'
$SileroVadUrl = "https://github.com/k2-fsa/sherpa-onnx/releases/download/asr-models/$SileroVadName"
$SileroVadSha256 = '9e2449e1087496d8d4caba907f23e0bd3f78d91fa552479bb9c23ac09cbb1fd6'

if (-not $Version -or $Version -in @('.', '..') -or $Version -match '[/\\:]|\.\.|\s') {
  throw "Invalid -Version '$Version' (must be a single safe directory name)"
}
if (-not $InstallRoot -or -not [IO.Path]::IsPathRooted($InstallRoot)) {
  throw "InstallRoot must be an absolute path: '$InstallRoot'"
}
if (-not (Test-Path -LiteralPath $BinaryPath -PathType Leaf)) {
  throw "her-voice binary not found: '$BinaryPath'"
}

function Assert-Sha256([string]$Path, [string]$ExpectedHex, [string]$Label) {
  $actual = (Get-FileHash -LiteralPath $Path -Algorithm SHA256).Hash.ToLowerInvariant()
  if ($actual -ne $ExpectedHex.ToLowerInvariant()) {
    throw "SHA-256 mismatch for $Label ($Path): expected $ExpectedHex, got $actual"
  }
}

function Invoke-DownloadFile([string]$Url, [string]$DestPath) {
  & curl.exe -4 -sSL --fail --connect-timeout 20 --retry 3 -o $DestPath $Url
  if ($LASTEXITCODE -ne 0) {
    throw "Download failed ($LASTEXITCODE) for $Url"
  }
}

$voiceDepsRoot = Join-Path (Join-Path $InstallRoot 'deps') 'voice'
[IO.Directory]::CreateDirectory($voiceDepsRoot) | Out-Null

$targetDir = Join-Path $voiceDepsRoot $Version
$nonce = [guid]::NewGuid().ToString('N').Substring(0, 8)
$stageDir = Join-Path $voiceDepsRoot (".$Version.stage.$PID.$nonce")
$workTmp = Join-Path $voiceDepsRoot (".$Version.work.$PID.$nonce")
$backupDir = Join-Path $voiceDepsRoot (".$Version.old.$PID.$nonce")

try {
  [IO.Directory]::CreateDirectory($stageDir) | Out-Null
  [IO.Directory]::CreateDirectory($workTmp) | Out-Null
  $stageModelDir = Join-Path $stageDir 'model'
  [IO.Directory]::CreateDirectory($stageModelDir) | Out-Null

  # 1. Copy her-voice.exe and any sherpa-onnx/onnxruntime shared DLLs beside it.
  $destExe = Join-Path $stageDir 'her-voice.exe'
  Copy-Item -LiteralPath $BinaryPath -Destination $destExe -Force

  $dllSearchDirs = @((Split-Path -Parent ([IO.Path]::GetFullPath($BinaryPath))))
  if ($SherpaLibDir) {
    if (-not (Test-Path -LiteralPath $SherpaLibDir -PathType Container)) {
      throw "SherpaLibDir not found: '$SherpaLibDir'"
    }
    $dllSearchDirs = @($SherpaLibDir) + $dllSearchDirs
  }
  foreach ($dir in $dllSearchDirs) {
    $dlls = @(Get-ChildItem -LiteralPath $dir -Filter '*.dll' -File -ErrorAction SilentlyContinue |
      Where-Object { $_.Name -like 'sherpa-onnx*.dll' -or $_.Name -like 'onnxruntime*.dll' })
    foreach ($dll in $dlls) {
      $destDll = Join-Path $stageDir $dll.Name
      if (-not (Test-Path -LiteralPath $destDll)) {
        Copy-Item -LiteralPath $dll.FullName -Destination $destDll -Force
      }
    }
  }

  # 2. Acquire and verify SenseVoice-Small int8 archive.
  $archiveLocal = Join-Path $workTmp $SenseVoiceArchiveName
  if ($ModelArchivePath) {
    if (-not (Test-Path -LiteralPath $ModelArchivePath -PathType Leaf)) {
      throw "ModelArchivePath not found: '$ModelArchivePath'"
    }
    Copy-Item -LiteralPath $ModelArchivePath -Destination $archiveLocal -Force
  } else {
    Invoke-DownloadFile -Url $SenseVoiceUrl -DestPath $archiveLocal
  }
  Assert-Sha256 -Path $archiveLocal -ExpectedHex $SenseVoiceSha256 -Label $SenseVoiceArchiveName

  $extractDir = Join-Path $workTmp 'extracted'
  [IO.Directory]::CreateDirectory($extractDir) | Out-Null
  & tar.exe -xjf $archiveLocal -C $extractDir
  if ($LASTEXITCODE -ne 0) {
    throw "tar extraction failed ($LASTEXITCODE) for $archiveLocal"
  }

  $modelFiles = @(Get-ChildItem -LiteralPath $extractDir -Recurse -File -Filter 'model.int8.onnx')
  if ($modelFiles.Count -ne 1) {
    throw "Expected exactly one model.int8.onnx in archive, found $($modelFiles.Count)"
  }
  $tokensFiles = @(Get-ChildItem -LiteralPath $extractDir -Recurse -File -Filter 'tokens.txt')
  if ($tokensFiles.Count -ne 1) {
    throw "Expected exactly one tokens.txt in archive, found $($tokensFiles.Count)"
  }

  Copy-Item -LiteralPath $modelFiles[0].FullName -Destination (Join-Path $stageModelDir 'model.int8.onnx') -Force
  Copy-Item -LiteralPath $tokensFiles[0].FullName -Destination (Join-Path $stageModelDir 'tokens.txt') -Force

  $destLicense = Join-Path $stageModelDir 'LICENSE'
  if ($LicensePath) {
    if (-not (Test-Path -LiteralPath $LicensePath -PathType Leaf)) {
      throw "LicensePath not found: '$LicensePath'"
    }
    Copy-Item -LiteralPath $LicensePath -Destination $destLicense -Force
    Assert-Sha256 -Path $destLicense -ExpectedHex $SenseVoiceLicenseSha256 -Label 'SenseVoice LICENSE'
  } else {
    $licenseFiles = @(Get-ChildItem -LiteralPath $extractDir -Recurse -File | Where-Object { $_.Name -like 'LICENSE*' })
    if ($licenseFiles.Count -ge 1 -and $licenseFiles[0].Length -ge 200) {
      Copy-Item -LiteralPath $licenseFiles[0].FullName -Destination $destLicense -Force
    } else {
      Invoke-DownloadFile -Url $SenseVoiceLicenseUrl -DestPath $destLicense
      Assert-Sha256 -Path $destLicense -ExpectedHex $SenseVoiceLicenseSha256 -Label 'SenseVoice LICENSE'
    }
  }

  # 3. Acquire and verify optional Silero VAD model.
  $hasVad = $false
  if (-not $SkipVad) {
    $vadDest = Join-Path $stageModelDir $SileroVadName
    if ($VadModelPath) {
      if (-not (Test-Path -LiteralPath $VadModelPath -PathType Leaf)) {
        throw "VadModelPath not found: '$VadModelPath'"
      }
      Copy-Item -LiteralPath $VadModelPath -Destination $vadDest -Force
    } else {
      Invoke-DownloadFile -Url $SileroVadUrl -DestPath $vadDest
    }
    Assert-Sha256 -Path $vadDest -ExpectedHex $SileroVadSha256 -Label $SileroVadName
    $hasVad = $true
  }

  # 4. Record verified SHA-256 manifest in UTF-8 without BOM.
  $manifestObj = [ordered]@{
    version = $Version
    archiveSha256 = $SenseVoiceSha256
    modelSha256 = (Get-FileHash -LiteralPath (Join-Path $stageModelDir 'model.int8.onnx') -Algorithm SHA256).Hash.ToLowerInvariant()
    tokensSha256 = (Get-FileHash -LiteralPath (Join-Path $stageModelDir 'tokens.txt') -Algorithm SHA256).Hash.ToLowerInvariant()
    licenseSha256 = (Get-FileHash -LiteralPath $destLicense -Algorithm SHA256).Hash.ToLowerInvariant()
    vadInstalled = $hasVad
  }
  if ($hasVad) {
    $manifestObj.vadSha256 = $SileroVadSha256
  }
  $manifestJson = ($manifestObj | ConvertTo-Json -Depth 3) + "`n"
  [IO.File]::WriteAllText((Join-Path $stageDir 'manifest.json'), $manifestJson, [Text.UTF8Encoding]::new($false))

  # 5. Promote staged directory atomically.
  if (Test-Path -LiteralPath $targetDir) {
    Move-Item -LiteralPath $targetDir -Destination $backupDir
  }
  Move-Item -LiteralPath $stageDir -Destination $targetDir
  if (Test-Path -LiteralPath $backupDir) {
    Remove-Item -LiteralPath $backupDir -Recurse -Force -ErrorAction SilentlyContinue
  }

  Write-Output "INSTALLED_DIR=$targetDir"
  Write-Output "HELPER_EXE=$(Join-Path $targetDir 'her-voice.exe')"
  Write-Output "MODEL_DIR=$(Join-Path $targetDir 'model')"
} finally {
  if (Test-Path -LiteralPath $stageDir) {
    Remove-Item -LiteralPath $stageDir -Recurse -Force -ErrorAction SilentlyContinue
  }
  if (Test-Path -LiteralPath $workTmp) {
    Remove-Item -LiteralPath $workTmp -Recurse -Force -ErrorAction SilentlyContinue
  }
}
