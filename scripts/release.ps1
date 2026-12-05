[CmdletBinding()]
param(
  [Parameter(Mandatory = $true)]
  [ValidateSet('Stage', 'Approve', 'Publish')]
  [string]$Action,

  [Parameter(Mandatory = $true)]
  [ValidatePattern('^v(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)$')]
  [string]$Tag,

  [string]$RunId,
  [string]$ArtifactDir,
  [string]$CertThumbprint = $env:HER_SIGN_THUMBPRINT,
  [string]$TimestampUrl = 'http://timestamp.digicert.com',
  [string]$MinisignKey = $(if ($env:HER_MINISIGN_KEY) { $env:HER_MINISIGN_KEY } else { 'C:\her-keys\minisign\primary.key' }),
  [string]$MinisignPath,
  [string]$NotesFile,
  [string]$SmokeEvidence,
  [string]$SecurityReview,
  [string]$RepoSlug = 'bubbleofmoon/H.E.R.',
  [string]$VaultRoot = 'C:\her-vault',
  [string]$OrchRoot = 'C:\her-orch\release',
  [switch]$ReplaceDraft,
  [switch]$DryRun
)

$ErrorActionPreference = 'Stop'
$RepoRoot = [IO.Path]::GetFullPath((Join-Path $PSScriptRoot '..'))
$Verifier = Join-Path $RepoRoot 'scripts\ci\verify-release-build.py'
$PipelinePy = Join-Path $RepoRoot 'scripts\release_pipeline.py'
$ScanPublicPy = Join-Path $RepoRoot 'scripts\scan-public.py'
$Utf8NoBom = [Text.UTF8Encoding]::new($false)

function Find-Signtool {
  $cmd = Get-Command signtool.exe -ErrorAction SilentlyContinue
  if ($cmd) { return $cmd.Source }
  $kits = 'C:\Program Files (x86)\Windows Kits\10\bin'
  if (Test-Path -LiteralPath $kits) {
    $found = @(Get-ChildItem -Path $kits -Recurse -Filter signtool.exe -ErrorAction SilentlyContinue |
      Where-Object { $_.Directory.Name -eq 'x64' } |
      Sort-Object FullName -Descending)
    if ($found.Count -gt 0) { return $found[0].FullName }
  }
  throw 'signtool.exe not found on PATH or under Windows Kits 10 bin\*\x64.'
}

function Find-Minisign {
  if ($MinisignPath) {
    if (-not (Test-Path -LiteralPath $MinisignPath)) { throw "Minisign not found: $MinisignPath" }
    return $MinisignPath
  }
  $cmd = Get-Command minisign.exe -ErrorAction SilentlyContinue
  if ($cmd) { return $cmd.Source }
  $rsign = Get-Command rsign.exe -ErrorAction SilentlyContinue
  if ($rsign) { return $rsign.Source }
  $fallback = 'C:\her-keys\tools\minisign.exe'
  if (Test-Path -LiteralPath $fallback) { return $fallback }
  throw 'minisign.exe not found on PATH or at C:\her-keys\tools\minisign.exe.'
}

function Invoke-PythonJson([string[]]$PyArgs) {
  $out = & python -I @PyArgs
  if ($LASTEXITCODE -ne 0) {
    throw "Python step failed ($LASTEXITCODE): $($PyArgs -join ' ')"
  }
  return ($out | Out-String | ConvertFrom-Json)
}

function Invoke-PythonStdin([string]$InputText, [string[]]$PyArgs) {
  $prevEncoding = $OutputEncoding
  $OutputEncoding = $Utf8NoBom
  try {
    $out = $InputText | & python -I @PyArgs
    $code = $LASTEXITCODE
  } finally {
    $OutputEncoding = $prevEncoding
  }
  if ($code -ne 0) {
    throw "Python stdin step failed ($code): $($PyArgs -join ' ')"
  }
  return ($out | Out-String)
}

function Get-GitHubReleaseState([string]$ReleaseTag) {
  $prevEap = $ErrorActionPreference
  $ErrorActionPreference = 'Continue'
  try {
    $raw = & gh release view $ReleaseTag --repo $RepoSlug --json tagName,isDraft,isPrerelease,targetCommitish,assets 2>&1
    $code = $LASTEXITCODE
  } finally {
    $ErrorActionPreference = $prevEap
  }
  if ($code -ne 0) {
    $text = ($raw | Out-String)
    if ($text -match 'release not found|Not Found') { return $null }
    throw "gh release view failed for ${ReleaseTag}: $text"
  }
  return ($raw | Out-String | ConvertFrom-Json)
}

function Assert-ValidSignedImages([string]$Dir, [string]$Signtool, [switch]$AllowSelfSigned) {
  foreach ($name in @('her.exe', 'her-cli.exe', 'herupdate.exe')) {
    $exe = Join-Path $Dir $name
    if (-not (Test-Path -LiteralPath $exe)) { throw "Missing executable: $exe" }
    if ($AllowSelfSigned) {
      $sig = Get-AuthenticodeSignature -FilePath $exe
      if ($null -eq $sig.SignerCertificate -or $sig.Status -in @('NotSigned', 'HashMismatch', 'NotSupportedFileFormat')) {
        throw "Authenticode signature invalid or missing on $exe (status=$($sig.Status))"
      }
    } else {
      & $Signtool verify /pa /v $exe | Out-Null
      if ($LASTEXITCODE -ne 0) {
        throw "signtool verify /pa failed for $exe"
      }
    }
  }
}

function Invoke-Stage {
  if ($ArtifactDir -and -not $DryRun) {
    throw '-ArtifactDir is restricted to -DryRun rehearsals; real releases must pass -RunId from release-build.yml.'
  }
  if (-not $DryRun -and -not $RunId) {
    throw 'Real Stage requires -RunId <workflow run id> from .github/workflows/release-build.yml.'
  }
  if (-not $DryRun -and -not $NotesFile) {
    throw 'Real Stage requires -NotesFile <markdown path> for scanned release notes.'
  }
  if ($DryRun -and -not $CertThumbprint) {
    $dryThumb = 'C:\her-keys\authenticode-dryrun\thumbprint.txt'
    if (Test-Path -LiteralPath $dryThumb) {
      $CertThumbprint = ([IO.File]::ReadAllText($dryThumb, $Utf8NoBom)).Trim()
    }
  }
  if (-not $CertThumbprint) {
    throw 'Authenticode certificate thumbprint is required (-CertThumbprint or $env:HER_SIGN_THUMBPRINT).'
  }
  if (-not (Test-Path -LiteralPath $MinisignKey)) {
    throw "Minisign secret key not found: $MinisignKey"
  }

  $signtool = Find-Signtool
  $minisign = Find-Minisign

  if (-not $DryRun) {
    $existing = Get-GitHubReleaseState $Tag
    if ($null -ne $existing) {
      if (-not $existing.isDraft) {
        throw "Release $Tag is already published and immutable; roll forward to the next vX.Y.Z tag."
      }
      if (-not $ReplaceDraft) {
        throw "Draft release $Tag already exists; pass -ReplaceDraft to overwrite it."
      }
    }
    if (-not (Test-Path -LiteralPath $NotesFile)) {
      throw "NotesFile not found: $NotesFile"
    }
    $notesText = [IO.File]::ReadAllText($NotesFile, $Utf8NoBom)
    if ([string]::IsNullOrWhiteSpace($notesText)) {
      throw "NotesFile is empty: $NotesFile"
    }
    $null = Invoke-PythonStdin $notesText @($ScanPublicPy, '--stdin')
  }

  $stageName = if ($DryRun) { "$Tag-dryrun" } else { $Tag }
  $stageDir = Join-Path $OrchRoot $stageName
  $workDir = Join-Path $stageDir 'assets'
  if (Test-Path -LiteralPath $workDir) { Remove-Item -LiteralPath $workDir -Recurse -Force }
  New-Item -ItemType Directory -Force -Path $workDir | Out-Null

  if ($RunId) {
    $runViewRaw = & gh run view $RunId --repo $RepoSlug --json workflowName,status,conclusion,headSha,headBranch
    if ($LASTEXITCODE -ne 0) { throw "gh run view $RunId failed" }
    $runInfo = $runViewRaw | Out-String | ConvertFrom-Json
    if ($runInfo.workflowName -ne 'release-build' -or $runInfo.status -ne 'completed' -or $runInfo.conclusion -ne 'success') {
      throw "Run $RunId is not a completed successful release-build run (workflow=$($runInfo.workflowName) status=$($runInfo.status) conclusion=$($runInfo.conclusion))"
    }
    if (-not $DryRun -and $runInfo.headBranch -ne 'main') {
      throw "Run $RunId headBranch ($($runInfo.headBranch)) must be 'main' for non-DryRun Stage"
    }
    $dlDir = Join-Path $stageDir 'artifact-download'
    if (Test-Path -LiteralPath $dlDir) { Remove-Item -LiteralPath $dlDir -Recurse -Force }
    New-Item -ItemType Directory -Force -Path $dlDir | Out-Null
    & gh run download $RunId --repo $RepoSlug --dir $dlDir
    if ($LASTEXITCODE -ne 0) { throw "gh run download $RunId failed" }
    $manifestHit = @(Get-ChildItem -Path $dlDir -Recurse -Filter 'build-manifest.json')
    if ($manifestHit.Count -ne 1) {
      throw "Expected exactly one build-manifest.json in run $RunId artifact"
    }
    $sourceDir = $manifestHit[0].DirectoryName
  } else {
    if (-not (Test-Path -LiteralPath $ArtifactDir)) {
      throw "ArtifactDir not found: $ArtifactDir"
    }
    $sourceDir = [IO.Path]::GetFullPath($ArtifactDir)
  }

  $manifestPath = Join-Path $sourceDir 'build-manifest.json'
  if (-not (Test-Path -LiteralPath $manifestPath)) {
    throw "Missing build-manifest.json in $sourceDir"
  }
  $manifest = ([IO.File]::ReadAllText($manifestPath, $Utf8NoBom)) | ConvertFrom-Json
  if ($manifest.tag -ne $Tag) {
    throw "build-manifest.json tag ($($manifest.tag)) does not match $Tag"
  }
  if (-not $DryRun -and $manifest.dryRun) {
    throw 'Refusing dry-run build-manifest.json for non-DryRun Stage'
  }
  $commitSha = [string]$manifest.commitSha
  $checksUrl = [string]$manifest.checksUrl

  $srcMeta = Invoke-PythonJson @($Verifier, 'validate-source', '--repo', $RepoRoot, '--tag', $Tag)
  if ([int]$manifest.trustGeneration -ne [int]$srcMeta.trustGeneration -or (@($manifest.keys) -join ',') -ne (@($srcMeta.keys) -join ',')) {
    throw 'build-manifest.json keys/trustGeneration do not match local her/release-signing/'
  }
  if (-not $DryRun) {
    $checksMeta = Invoke-PythonJson @($Verifier, 'verify-checks', '--repo-slug', $RepoSlug, '--sha', $commitSha)
    if ($checksUrl -ne [string]$checksMeta.checksUrl) {
      throw "build-manifest.json checksUrl ($checksUrl) does not match verified checks.yml run ($($checksMeta.checksUrl))"
    }
  }

  foreach ($name in @('her.exe', 'her-cli.exe', 'herupdate.exe')) {
    $srcExe = Join-Path $sourceDir $name
    if (-not (Test-Path -LiteralPath $srcExe)) { throw "Missing artifact binary: $srcExe" }
    $expectedHash = [string]$manifest.binaries.$name.sha256
    $actualHash = (Get-FileHash -Algorithm SHA256 -LiteralPath $srcExe).Hash.ToLowerInvariant()
    if ($actualHash -ne $expectedHash) {
      throw "Unsigned artifact SHA-256 mismatch for ${name}: expected $expectedHash, got $actualHash"
    }
    $dstExe = Join-Path $workDir $name
    Copy-Item -LiteralPath $srcExe -Destination $dstExe -Force
    if ($DryRun) {
      & $signtool sign /fd SHA256 /sha1 $CertThumbprint $dstExe
    } else {
      & $signtool sign /fd SHA256 /tr $TimestampUrl /td SHA256 /sha1 $CertThumbprint $dstExe
    }
    if ($LASTEXITCODE -ne 0) { throw "signtool sign failed for $dstExe" }
  }

  Assert-ValidSignedImages -Dir $workDir -Signtool $signtool -AllowSelfSigned:$DryRun

  $sumsPath = Join-Path $workDir 'SHA256SUMS'
  $sigPath = Join-Path $workDir 'SHA256SUMS.minisig'
  $sumsInfo = Invoke-PythonJson @($PipelinePy, 'build-sums', '--repo', $RepoRoot, '--tag', $Tag, '--bin-dir', $workDir, '--out', $sumsPath)
  $gen = [string]$sumsInfo.trustGeneration
  $sumsSha = [string]$sumsInfo.sumsSha256

  & $minisign -S -s $MinisignKey -m $sumsPath -x $sigPath -t "HER release $Tag gen $gen"
  if ($LASTEXITCODE -ne 0) { throw "minisign signing failed for $sumsPath" }

  $null = Invoke-PythonJson @($PipelinePy, 'verify-manifest', '--repo', $RepoRoot, '--tag', $Tag, '--dir', $workDir, '--minisign', $minisign)

  if (-not $DryRun) {
    $prevReleaseRaw = & gh release list --repo $RepoSlug --exclude-drafts --exclude-pre-releases --limit 100 --json tagName
    if ($LASTEXITCODE -ne 0) {
      throw "gh release list failed; cannot verify rotation compatibility against prior published releases"
    }
    $latestInfo = (Invoke-PythonStdin ($prevReleaseRaw | Out-String) @($PipelinePy, 'latest-published-tag')) | ConvertFrom-Json
    if ($null -ne $latestInfo.tag -and -not [string]::IsNullOrWhiteSpace([string]$latestInfo.tag)) {
      $prevTag = [string]$latestInfo.tag
      $prevDir = Join-Path $stageDir 'prev-release'
      if (Test-Path -LiteralPath $prevDir) { Remove-Item -LiteralPath $prevDir -Recurse -Force }
      New-Item -ItemType Directory -Force -Path $prevDir | Out-Null
      & gh release download $prevTag --repo $RepoSlug --pattern 'SHA256SUMS' --dir $prevDir
      if ($LASTEXITCODE -ne 0) { throw "Failed to download SHA256SUMS from previous published release $prevTag" }
      $null = Invoke-PythonJson @($PipelinePy, 'check-rotation', '--repo', $RepoRoot, '--dir', $workDir, '--prev-sums', (Join-Path $prevDir 'SHA256SUMS'), '--minisign', $minisign)
    }
  }

  $rehearsal = Invoke-PythonJson @($PipelinePy, 'rehearse-feed', '--dir', $workDir, '--tag', $Tag)
  if ($rehearsal.positiveInstall -ne 'ok' -or $rehearsal.negativeTamperedSignature -ne 'refused') {
    throw 'Loopback feed rehearsal did not return expected pass/refuse results'
  }

  $receipt = [ordered]@{
    tag             = $Tag
    commitSha       = $commitSha
    checksUrl       = $checksUrl
    trustGeneration = [int]$gen
    sumsSha256      = $sumsSha
    dryRun          = [bool]$DryRun
    assetsDir       = $workDir
    binaries        = $sumsInfo.binaries
    rehearsal       = $rehearsal
  }

  if ($DryRun) {
    $dryReceiptPath = Join-Path $stageDir 'dryrun-receipt.json'
    [IO.File]::WriteAllText($dryReceiptPath, (($receipt | ConvertTo-Json -Depth 6) -replace "`r`n", "`n") + "`n", $Utf8NoBom)
    Write-Host "PASS Stage -DryRun for $Tag ($commitSha). Receipt: $dryReceiptPath"
    return
  }

  if ($null -ne $existing -and $existing.isDraft -and $ReplaceDraft) {
    & gh release delete $Tag --repo $RepoSlug --yes
    if ($LASTEXITCODE -ne 0) { throw "Failed to delete existing draft release $Tag" }
  }

  $assetPaths = @(
    (Join-Path $workDir 'her.exe'),
    (Join-Path $workDir 'her-cli.exe'),
    (Join-Path $workDir 'herupdate.exe'),
    $sumsPath,
    $sigPath
  )
  & gh release create $Tag @assetPaths --repo $RepoSlug --draft --target $commitSha --title $Tag --notes-file $NotesFile
  if ($LASTEXITCODE -ne 0) { throw "gh release create draft failed for $Tag" }

  $receiptPath = Join-Path $stageDir 'stage-receipt.json'
  [IO.File]::WriteAllText($receiptPath, (($receipt | ConvertTo-Json -Depth 6) -replace "`r`n", "`n") + "`n", $Utf8NoBom)

  Write-Host "Staged DRAFT release $Tag ($commitSha)."
  Write-Host "Next steps:"
  Write-Host "  1. Run docs/release-smoke.md checks and save evidence under $VaultRoot"
  Write-Host "  2. Run: powershell -NoProfile -File scripts\release.ps1 -Action Approve -Tag $Tag -SmokeEvidence <vault-path>"
  Write-Host "  3. Commit the go-ahead files in $VaultRoot, then run:"
  Write-Host "     powershell -NoProfile -File scripts\release.ps1 -Action Publish -Tag $Tag"
}

function Resolve-VaultChild([string]$InputPath, [string]$Label) {
  if ([string]::IsNullOrWhiteSpace($InputPath)) { throw "$Label is required" }
  $vaultFull = [IO.Path]::GetFullPath($VaultRoot)
  $candidate = if ([IO.Path]::IsPathRooted($InputPath)) { $InputPath } else { Join-Path $vaultFull $InputPath }
  $full = [IO.Path]::GetFullPath($candidate)
  if (-not $full.StartsWith($vaultFull.TrimEnd('\') + '\', [StringComparison]::OrdinalIgnoreCase)) {
    throw "$Label must stay inside $vaultFull : $full"
  }
  if (-not (Test-Path -LiteralPath $full)) {
    throw "$Label file is missing: $full"
  }
  $item = Get-Item -LiteralPath $full
  if ($item.Length -eq 0) {
    throw "$Label file is empty: $full"
  }
  return $full.Substring($vaultFull.TrimEnd('\').Length + 1).Replace('\', '/')
}

function Invoke-Approve {
  if ($DryRun) { throw '-DryRun is only supported with -Action Stage' }
  $stageReceiptPath = Join-Path $OrchRoot "$Tag\stage-receipt.json"
  if (-not (Test-Path -LiteralPath $stageReceiptPath)) {
    throw "Missing stage receipt: $stageReceiptPath (run Stage first)"
  }
  $stage = ([IO.File]::ReadAllText($stageReceiptPath, $Utf8NoBom)) | ConvertFrom-Json
  if ($stage.dryRun) { throw 'Cannot approve a -DryRun receipt' }
  $smokeRel = Resolve-VaultChild $SmokeEvidence 'SmokeEvidence'

  $secRel = $null
  if ($Tag -eq 'v0.1.0' -or $SecurityReview) {
    $secInput = if ($SecurityReview) { $SecurityReview } else { 'security/pre-v0.1.0-review.md' }
    $secRel = Resolve-VaultChild $secInput 'SecurityReview'
  }

  Write-Host "Release go-ahead summary:"
  Write-Host "  Tag:             $Tag"
  Write-Host "  Commit SHA:      $($stage.commitSha)"
  Write-Host "  checks.yml URL:  $($stage.checksUrl)"
  Write-Host "  SHA256SUMS hash: $($stage.sumsSha256)"
  Write-Host "  Smoke evidence:  $smokeRel"
  if ($secRel) { Write-Host "  Security review: $secRel" }

  $typed = Read-Host "Type exact tag '$Tag' to record release go-ahead"
  if ($typed -ne $Tag) {
    throw "Confirmation mismatch ('$typed' != '$Tag'); aborted."
  }

  $approvedAt = (Get-Date).ToString('o')
  $relDir = Join-Path $VaultRoot "releases\$Tag"
  New-Item -ItemType Directory -Force -Path $relDir | Out-Null

  $goAhead = [ordered]@{
    tag             = $Tag
    commitSha       = [string]$stage.commitSha
    checksUrl       = [string]$stage.checksUrl
    trustGeneration = [int]$stage.trustGeneration
    sumsSha256      = [string]$stage.sumsSha256
    smokeEvidence   = $smokeRel
    securityReview  = $secRel
    approvedAt      = $approvedAt
  }
  $jsonPath = Join-Path $relDir 'go-ahead.json'
  [IO.File]::WriteAllText($jsonPath, (($goAhead | ConvertTo-Json -Depth 4) -replace "`r`n", "`n") + "`n", $Utf8NoBom)

  $mdLines = @(
    "# Release go-ahead: $Tag",
    "",
    "- **Tag:** ``$Tag``",
    "- **Commit SHA:** ``$($stage.commitSha)``",
    "- **checks.yml:** $($stage.checksUrl)",
    "- **Trust generation:** $($stage.trustGeneration)",
    "- **SHA256SUMS SHA-256:** ``$($stage.sumsSha256)``",
    "- **Smoke evidence:** ``$smokeRel``"
  )
  if ($secRel) { $mdLines += "- **Security review:** ``$secRel``" }
  $mdLines += "- **Approved at:** $approvedAt"
  $mdPath = Join-Path $relDir 'go-ahead.md'
  [IO.File]::WriteAllText($mdPath, ($mdLines -join "`n") + "`n", $Utf8NoBom)

  Write-Host "Recorded go-ahead at $jsonPath"
  Write-Host "Commit releases/$Tag/go-ahead.json and go-ahead.md in $VaultRoot before running Publish."
}

function Invoke-Publish {
  if ($DryRun) { throw '-DryRun is only supported with -Action Stage' }
  $signtool = Find-Signtool
  $minisign = Find-Minisign

  $release = Get-GitHubReleaseState $Tag
  if ($null -eq $release) { throw "Release $Tag does not exist on GitHub; run Stage first." }
  if (-not $release.isDraft) { throw "Release $Tag is already published and immutable." }
  if ($release.isPrerelease) { throw "Release $Tag must not be marked prerelease." }

  $expectedAssetNames = @('her-cli.exe', 'her.exe', 'herupdate.exe', 'SHA256SUMS', 'SHA256SUMS.minisig')
  $actualAssetNames = @($release.assets | ForEach-Object { [string]$_.name } | Sort-Object)
  if ($actualAssetNames.Count -ne 5 -or ($actualAssetNames -join ',') -ne (($expectedAssetNames | Sort-Object) -join ',')) {
    throw "Draft release $Tag assets ($($actualAssetNames -join ', ')) do not match the exact 5-asset manifest"
  }

  $receiptPath = Join-Path $VaultRoot "releases\$Tag\go-ahead.json"
  if (-not (Test-Path -LiteralPath $receiptPath)) {
    throw "Missing vault Release go-ahead receipt: $receiptPath"
  }
  $receipt = ([IO.File]::ReadAllText($receiptPath, $Utf8NoBom)) | ConvertFrom-Json
  $commitSha = [string]$receipt.commitSha
  $expectedSumsSha = [string]$receipt.sumsSha256
  if ($release.targetCommitish -ne $commitSha) {
    throw "Draft targetCommitish ($($release.targetCommitish)) does not match go-ahead commitSha ($commitSha)"
  }

  $null = Invoke-PythonJson @(
    $PipelinePy, 'verify-go-ahead',
    '--receipt', $receiptPath,
    '--tag', $Tag,
    '--sha', $commitSha,
    '--sums-sha256', $expectedSumsSha,
    '--vault-root', $VaultRoot
  )

  $dlDir = Join-Path $env:TEMP ("her-publish-verify-" + [guid]::NewGuid().ToString('N'))
  New-Item -ItemType Directory -Force -Path $dlDir | Out-Null
  try {
    & gh release download $Tag --repo $RepoSlug --dir $dlDir
    if ($LASTEXITCODE -ne 0) { throw "Failed to download draft assets for $Tag" }

    $actualSumsSha = (Get-FileHash -Algorithm SHA256 -LiteralPath (Join-Path $dlDir 'SHA256SUMS')).Hash.ToLowerInvariant()
    if ($actualSumsSha -ne $expectedSumsSha.ToLowerInvariant()) {
      throw "Draft SHA256SUMS hash ($actualSumsSha) does not match go-ahead receipt ($expectedSumsSha)"
    }

    Assert-ValidSignedImages -Dir $dlDir -Signtool $signtool
    $null = Invoke-PythonJson @($PipelinePy, 'verify-manifest', '--repo', $RepoRoot, '--tag', $Tag, '--dir', $dlDir, '--minisign', $minisign)

    & gh release edit $Tag --repo $RepoSlug --draft=false
    if ($LASTEXITCODE -ne 0) { throw "gh release edit --draft=false failed for $Tag" }
    Write-Host "Published release $Tag ($commitSha)."
  } finally {
    if (Test-Path -LiteralPath $dlDir) { Remove-Item -LiteralPath $dlDir -Recurse -Force }
  }
}

switch ($Action) {
  'Stage' { Invoke-Stage }
  'Approve' { Invoke-Approve }
  'Publish' { Invoke-Publish }
}
