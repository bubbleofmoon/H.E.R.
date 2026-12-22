[CmdletBinding()]
param(
  [Parameter(Mandatory = $true)]
  [ValidateSet('Stage', 'Approve', 'Publish', 'Verify')]
  [string]$Action,

  [Parameter(Mandatory = $true)]
  [ValidatePattern('^v(0|[1-9]\d*)\.(0|[1-9]\d*)\.(0|[1-9]\d*)$')]
  [string]$Tag,

  [ValidatePattern('^[0-9]+$')]
  [string]$RunId,
  [string]$ArtifactDir,
  [string]$MinisignKey = $(if ($env:HER_MINISIGN_KEY) { $env:HER_MINISIGN_KEY } else { 'C:\her-keys\minisign\primary.key' }),
  [string]$MinisignPath,
  [string]$NotesFile,
  [string]$SmokeEvidence,
  [string]$SecurityReview,
  [string]$VaultRoot = 'C:\her-vault',
  [string]$OrchRoot = 'C:\her-orch\release',
  [switch]$ReplaceDraft,
  [switch]$DryRun
)

$ErrorActionPreference = 'Stop'
$RepoSlug = 'bubbleofmoon/H.E.R.'
$WorkflowPath = '.github/workflows/release-build.yml'
$Images = @('her.exe', 'her-cli.exe', 'herupdate.exe')
$AssetNames = $Images + @('SHA256SUMS', 'SHA256SUMS.minisig')
if ($env:GH_HOST -and $env:GH_HOST -ne 'github.com') { throw 'Release operations require github.com' }
$RepoRoot = [IO.Path]::GetFullPath((Join-Path $PSScriptRoot '..'))
$Verifier = Join-Path $RepoRoot 'scripts\ci\verify-release-build.py'
$PipelinePy = Join-Path $RepoRoot 'scripts\release_pipeline.py'
$ScanPublicPy = Join-Path $RepoRoot 'scripts\scan-public.py'
$Utf8NoBom = [Text.UTF8Encoding]::new($false)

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
  $prevEncoding = [Console]::OutputEncoding
  $ErrorActionPreference = 'Continue'
  try {
    # Windows PowerShell decodes native stdout using the console code page.
    [Console]::OutputEncoding = $Utf8NoBom
    $raw = & gh release view $ReleaseTag --repo $RepoSlug --json tagName,isDraft,isPrerelease,isImmutable,targetCommitish,assets,databaseId,body 2>&1
    $code = $LASTEXITCODE
  } finally {
    [Console]::OutputEncoding = $prevEncoding
    $ErrorActionPreference = $prevEap
  }
  if ($code -ne 0) {
    $text = ($raw | Out-String)
    if ($text -match 'release not found|Not Found') { return $null }
    throw "gh release view failed for ${ReleaseTag}: $text"
  }
  return ($raw | Out-String | ConvertFrom-Json)
}

function Get-RepositoryData([string]$Path) {
  $raw = & gh api "repos/$RepoSlug/$Path"
  if ($LASTEXITCODE -ne 0) { throw "GitHub API check failed for $Path" }
  return ($raw | Out-String | ConvertFrom-Json)
}

function Assert-ReleasePolicy {
  $policy = Get-RepositoryData 'immutable-releases'
  if ($policy.enabled -isnot [bool] -or -not $policy.enabled) {
    throw 'GitHub immutable releases must be enabled.'
  }
  # GitHub ignores target_commitish when a tag already exists.
  $refs = @(Get-RepositoryData "git/matching-refs/tags/$Tag")
  foreach ($item in $refs) {
    if ($item.ref -ceq "refs/tags/$Tag") { throw "Git tag already exists: $Tag" }
  }
}

function Assert-BuildProvenance([string]$Dir, [string]$CommitSha) {
  if ($CommitSha -cnotmatch '^[a-f0-9]{40}$') { throw 'Invalid release commitSha' }
  $identity = "https://github.com/$RepoSlug/$WorkflowPath@refs/heads/main"
  $image = Join-Path $Dir $Images[0]
  $raw = & gh attestation verify $image --repo $RepoSlug --cert-identity $identity `
    --source-ref refs/heads/main --source-digest $CommitSha --deny-self-hosted-runners --format json
  if ($LASTEXITCODE -ne 0) { throw "GitHub build provenance verification failed for $CommitSha" }

  # All three names and hashes must occur together in one verified statement.
  $expected = foreach ($name in $Images) {
    $digest = (Get-FileHash -Algorithm SHA256 -LiteralPath (Join-Path $Dir $name)).Hash.ToLowerInvariant()
    "$name=$digest"
  }
  foreach ($result in ($raw | Out-String | ConvertFrom-Json)) {
    $subjects = @($result.verificationResult.statement.subject)
    if ($subjects.Count -ne $Images.Count) { continue }
    $actual = @($subjects | ForEach-Object { "$($_.name)=$($_.digest.sha256)" })
    if (-not (Compare-Object -ReferenceObject $expected -DifferenceObject $actual -CaseSensitive)) { return }
  }
  throw 'No verified GitHub build provenance covers these three release images.'
}

function Get-NotesDigest([string]$Text) {
  $stream = [IO.MemoryStream]::new($Utf8NoBom.GetBytes($Text))
  try {
    return (Get-FileHash -InputStream $stream -Algorithm SHA256).Hash.ToLowerInvariant()
  } finally {
    $stream.Dispose()
  }
}

function Assert-ReleaseIdentity($Release, $Receipt) {
  if ($Release.tagName -cne $Tag -or $Release.targetCommitish -cne $Receipt.commitSha -or $Release.isPrerelease) {
    $CommitSha = $Receipt.commitSha
    throw "Release $Tag must target $CommitSha and must not be a prerelease."
  }
  if ($Receipt.releaseId -cnotmatch '\A[1-9][0-9]*\z' -or [string]$Release.databaseId -cne $Receipt.releaseId) {
    throw 'The release no longer matches the staged draft.'
  }
  if ($null -eq $Release.body -or (Get-NotesDigest $Release.body) -cne $Receipt.notesSha256) {
    throw 'The release notes no longer match the scanned text.'
  }
  $names = @($Release.assets | ForEach-Object { [string]$_.name })
  if ($names.Count -ne $AssetNames.Count -or (Compare-Object $AssetNames $names -CaseSensitive)) {
    throw "Release $Tag does not match the exact five-asset manifest"
  }
}

function Assert-AssetDigests($Release, [string]$Dir) {
  foreach ($asset in $Release.assets) {
    $hash = (Get-FileHash -LiteralPath (Join-Path $Dir $asset.name) -Algorithm SHA256).Hash.ToLowerInvariant()
    if ($asset.digest -cne "sha256:$hash") { throw "GitHub digest mismatch for $($asset.name)" }
  }
}

function Assert-PublishedRelease([string]$Dir, $Receipt) {
  $CommitSha = $Receipt.commitSha
  $published = Get-GitHubReleaseState $Tag
  if (-not $published.isImmutable -or $published.isDraft) { throw "Release $Tag is not immutable" }
  Assert-ReleaseIdentity $published $Receipt
  Assert-AssetDigests $published $Dir
  $ref = Get-RepositoryData "git/ref/tags/$Tag"
  if ($ref.object.type -cne 'commit' -or $ref.object.sha -cne $CommitSha) {
    throw "Published tag $Tag does not point to $CommitSha"
  }
  & gh release verify $Tag --repo $RepoSlug
  if ($LASTEXITCODE -ne 0) { throw 'GitHub release verification failed' }
  foreach ($name in $AssetNames) {
    & gh release verify-asset $Tag (Join-Path $Dir $name) --repo $RepoSlug
    if ($LASTEXITCODE -ne 0) { throw "Release verification failed for $name" }
  }
}

function Assert-KeyRotation([string]$workDir, [string]$attemptDir, [string]$minisign) {

  $prevReleaseRaw = & gh release list --repo $RepoSlug --exclude-drafts --exclude-pre-releases --limit 100 --json tagName
  if ($LASTEXITCODE -ne 0) { throw 'Cannot verify rotation compatibility against prior published releases' }
  $latestInfo = (Invoke-PythonStdin ($prevReleaseRaw | Out-String) @($PipelinePy, 'latest-published-tag')) | ConvertFrom-Json
  if ($latestInfo.tag) {
    $prevTag = [string]$latestInfo.tag
    $prevDir = Join-Path $attemptDir 'prev-release'
    New-Item -ItemType Directory -Path $prevDir | Out-Null
    & gh release download $prevTag --repo $RepoSlug --pattern 'SHA256SUMS' --dir $prevDir
    if ($LASTEXITCODE -ne 0) { throw "Failed to download SHA256SUMS from previous published release $prevTag" }
    $null = Invoke-PythonJson @($PipelinePy, 'check-rotation', '--repo', $RepoRoot, '--dir', $workDir, '--prev-sums', (Join-Path $prevDir 'SHA256SUMS'), '--minisign', $minisign)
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
  if (-not $DryRun) {
    Assert-ReleasePolicy
    if (-not (Test-Path -LiteralPath $MinisignKey -PathType Leaf)) { throw 'Minisign secret key not found' }
    $minisign = Find-Minisign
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
  New-Item -ItemType Directory -Force -Path $stageDir | Out-Null
  $attempt = New-Item -ItemType Directory -Path (Join-Path $stageDir ([guid]::NewGuid().ToString('N')))
  $keep = $false
  try {
    Invoke-StageAttempt $stageDir $attempt.FullName $existing $notesText $minisign
    $keep = -not $DryRun
  } finally {
    if (-not $keep) {
      Remove-Item -LiteralPath $attempt.FullName -Recurse -Force
    }
  }
}

function Invoke-StageAttempt([string]$stageDir, [string]$attemptDir, $existing, [string]$notesText, [string]$minisign) {
  $workDir = Join-Path $attemptDir 'assets'
  New-Item -ItemType Directory -Path $workDir | Out-Null

  if ($RunId) {
    $runInfo = Get-RepositoryData "actions/runs/$RunId"
    if ($runInfo.path -cne $WorkflowPath -or $runInfo.event -cne 'workflow_dispatch' -or
        $runInfo.status -cne 'completed' -or $runInfo.conclusion -cne 'success' -or
        (-not $DryRun -and $runInfo.head_branch -cne 'main')) {
      throw "Expected a successful release-build.yml dispatch on main for run $RunId"
    }
    $dlDir = Join-Path $attemptDir 'artifact-download'
    New-Item -ItemType Directory -Path $dlDir | Out-Null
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
  if (-not $DryRun -and ($manifest.dryRun -isnot [bool] -or $manifest.dryRun)) {
    throw 'Refusing dry-run build-manifest.json for non-DryRun Stage'
  }
  $commitSha = [string]$manifest.commitSha
  if (-not $DryRun -and $runInfo.head_sha -cne $commitSha) {
    throw "Run $RunId does not match build-manifest.json commitSha"
  }
  $checksUrl = [string]$manifest.checksUrl

  $srcMeta = Invoke-PythonJson @($Verifier, 'validate-source', '--repo', $RepoRoot, '--tag', $Tag)
  $actualKeys = @($manifest.keys)
  $expectedKeys = @($srcMeta.keys)
  $keysMatch = $actualKeys.Count -eq $expectedKeys.Count
  for ($i = 0; $keysMatch -and $i -lt $actualKeys.Count; $i++) {
    $keysMatch = [string]::Equals($actualKeys[$i], $expectedKeys[$i], [StringComparison]::Ordinal)
  }
  if (-not $keysMatch -or [int]$manifest.trustGeneration -ne [int]$srcMeta.trustGeneration) {
    throw 'build-manifest.json keys/trustGeneration do not match local her/release-signing/'
  }
  if (-not $DryRun) {
    $checksMeta = Invoke-PythonJson @($Verifier, 'verify-checks', '--repo-slug', $RepoSlug, '--sha', $commitSha)
    if ($checksUrl -ne [string]$checksMeta.checksUrl) {
      throw "build-manifest.json checksUrl ($checksUrl) does not match verified checks.yml run ($($checksMeta.checksUrl))"
    }
  }

  foreach ($name in $Images) {
    $dstExe = Join-Path $workDir $name
    Copy-Item -LiteralPath (Join-Path $sourceDir $name) -Destination $dstExe
    $actualHash = (Get-FileHash -Algorithm SHA256 -LiteralPath $dstExe).Hash.ToLowerInvariant()
    if ($actualHash -cne $manifest.binaries.$name.sha256) { throw "Artifact SHA-256 mismatch for $name" }
  }
  if ($DryRun) {
    Write-Host "PASS dry-run artifact integrity for $Tag ($commitSha). No signing, execution or upload."
    return
  }
  Assert-BuildProvenance $workDir $commitSha

  $sumsPath = Join-Path $workDir 'SHA256SUMS'
  $sigPath = Join-Path $workDir 'SHA256SUMS.minisig'
  $sumsInfo = Invoke-PythonJson @($PipelinePy, 'build-sums', '--repo', $RepoRoot, '--tag', $Tag, '--bin-dir', $workDir, '--out', $sumsPath)
  $gen = [string]$sumsInfo.trustGeneration
  $sumsSha = [string]$sumsInfo.sumsSha256

  & $minisign -S -s $MinisignKey -m $sumsPath -x $sigPath -t "HER release $Tag gen $gen"
  if ($LASTEXITCODE -ne 0) { throw "minisign signing failed for $sumsPath" }

  $null = Invoke-PythonJson @($PipelinePy, 'verify-manifest', '--repo', $RepoRoot, '--tag', $Tag, '--dir', $workDir, '--minisign', $minisign)
  Assert-KeyRotation $workDir $attemptDir $minisign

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
    dryRun          = $false
    runId           = $RunId
    assetsDir       = $workDir
    binaries        = $sumsInfo.binaries
    rehearsal       = $rehearsal
  }

  if ($existing -and $ReplaceDraft) {
    $current = Get-GitHubReleaseState $Tag
    $existingId = [string]$existing.databaseId
    if ($existingId -cnotmatch '\A[1-9][0-9]*\z' -or -not $current.isDraft -or [string]$current.databaseId -cne $existingId) {
      throw "Draft $Tag changed before replacement"
    }
    & gh api "repos/$RepoSlug/releases/$existingId" --method DELETE --silent
    if ($LASTEXITCODE -ne 0) { throw "Failed to delete existing draft release $Tag" }
  }

  $assetPaths = @($AssetNames | ForEach-Object { Join-Path $workDir $_ })
  $scannedNotes = Join-Path $attemptDir 'notes.md'
  [IO.File]::WriteAllText($scannedNotes, $notesText, $Utf8NoBom)
  & gh release create $Tag @assetPaths --repo $RepoSlug --draft --target $commitSha --title $Tag --notes-file $scannedNotes
  if ($LASTEXITCODE -ne 0) { throw "gh release create draft failed for $Tag" }

  $draft = Get-GitHubReleaseState $Tag
  if (-not $draft.isDraft) { throw "Failed to confirm draft $Tag" }
  $receipt.releaseId = [string]$draft.databaseId
  $receipt.notesSha256 = Get-NotesDigest $notesText
  Assert-ReleaseIdentity $draft $receipt
  Assert-AssetDigests $draft $workDir
  $receiptPath = Join-Path $stageDir 'stage-receipt.json'
  [IO.File]::WriteAllText($receiptPath, (($receipt | ConvertTo-Json -Depth 6) -replace "`r`n", "`n") + "`n", $Utf8NoBom)

  Write-Host "Staged DRAFT release $Tag ($commitSha)."
  Write-Host "Save smoke evidence in $VaultRoot and review the stage receipt under $OrchRoot."
  Write-Host "Use these roots with -Action Approve -Tag $Tag and -SmokeEvidence <vault-path>."
  Write-Host "Commit the approval in the vault. Publishing requires a separate owner decision."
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
  if ($stage.tag -cne $Tag -or $stage.releaseId -cnotmatch '\A[1-9][0-9]*\z' -or $stage.notesSha256 -cnotmatch '\A[0-9a-f]{64}\z') {
    throw "Missing or mismatched stage receipt identity for $Tag. Stage the draft again."
  }
  $smokeRel = Resolve-VaultChild $SmokeEvidence 'SmokeEvidence'

  $secRel = $null
  if ($Tag -eq 'v0.1.0' -or $SecurityReview) {
    $secInput = if ($SecurityReview) { $SecurityReview } else { 'security/pre-v0.1.0-review.md' }
    $secRel = Resolve-VaultChild $secInput 'SecurityReview'
  }

  Write-Host "Release go-ahead summary:"
  Write-Host "  Tag:             $Tag"
  Write-Host "  Commit SHA:      $($stage.commitSha)"
  Write-Host "  Draft ID:        $($stage.releaseId)"
  Write-Host "  Notes SHA-256:   $($stage.notesSha256)"
  Write-Host "  checks.yml URL:  $($stage.checksUrl)"
  Write-Host "  SHA256SUMS hash: $($stage.sumsSha256)"
  Write-Host "  Smoke evidence:  $smokeRel"
  if ($secRel) { Write-Host "  Security review: $secRel" }

  $typed = Read-Host "Type exact tag '$Tag' to record release go-ahead"
  if ($typed -cne $Tag) {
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
    releaseId       = [string]$stage.releaseId
    notesSha256     = [string]$stage.notesSha256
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
    "- **Draft ID:** ``$($stage.releaseId)``",
    "- **Notes SHA-256:** ``$($stage.notesSha256)``",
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

function Invoke-ReleaseCheck([bool]$Publish) {
  if ($DryRun) { throw '-DryRun is only supported with -Action Stage' }
  $minisign = Find-Minisign

  $release = Get-GitHubReleaseState $Tag
  if ($null -eq $release) { throw "Release $Tag does not exist on GitHub; run Stage first." }
  if ($Publish) {
    if (-not $release.isDraft) { throw "Release $Tag is already published and immutable." }
  } else {
    if ($release.isDraft) { throw "Release $Tag is still a draft. Nothing was published." }
  }
  if ($release.isPrerelease) { throw "Release $Tag must not be marked prerelease." }

  $receiptPath = Join-Path $VaultRoot "releases\$Tag\go-ahead.json"
  if (-not (Test-Path -LiteralPath $receiptPath)) {
    throw "Missing vault Release go-ahead receipt: $receiptPath"
  }
  $receipt = ([IO.File]::ReadAllText($receiptPath, $Utf8NoBom)) | ConvertFrom-Json
  $commitSha = [string]$receipt.commitSha
  $expectedSumsSha = [string]$receipt.sumsSha256
  Assert-ReleaseIdentity $release $receipt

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
    if ($LASTEXITCODE -ne 0) { throw "Failed to download assets for $Tag" }

    $actualSumsSha = (Get-FileHash -Algorithm SHA256 -LiteralPath (Join-Path $dlDir 'SHA256SUMS')).Hash.ToLowerInvariant()
    if ($actualSumsSha -ne $expectedSumsSha.ToLowerInvariant()) {
      throw "SHA256SUMS hash ($actualSumsSha) does not match go-ahead receipt ($expectedSumsSha)"
    }

    Assert-AssetDigests $release $dlDir
    $null = Invoke-PythonJson @($PipelinePy, 'verify-manifest', '--repo', $RepoRoot, '--tag', $Tag, '--dir', $dlDir, '--minisign', $minisign)

    Assert-BuildProvenance $dlDir $commitSha
    foreach ($command in @('verify','verify-asset')) {
      & gh release $command --help | Out-Null
      if ($LASTEXITCODE -ne 0) { throw "GitHub CLI must support gh release $command" }
    }

    if ($Publish) {
      Assert-KeyRotation $dlDir $dlDir $minisign
      Assert-ReleasePolicy

      $current = Get-GitHubReleaseState $Tag
      if ($null -eq $current -or -not $current.isDraft) {
        throw "Release $Tag draft state changed during verification. Run read-only Verify before retrying."
      }
      Assert-ReleaseIdentity $current $receipt
      Assert-AssetDigests $current $dlDir

      & gh api "repos/$RepoSlug/releases/$($receipt.releaseId)" --method PATCH -F draft=false --silent
      if ($LASTEXITCODE -ne 0) {
        throw "Publication status unknown for $Tag. Run read-only Verify before retrying."
      }
      try {
        Assert-PublishedRelease $dlDir $receipt
      } catch {
        throw "$Tag is already published. Run read-only Verify before use. $($_.Exception.Message)"
      }
    } else {
      Assert-PublishedRelease $dlDir $receipt
    }

    Write-Host "Verified immutable release $Tag ($commitSha) and all five assets."
  } finally {
    if (Test-Path -LiteralPath $dlDir) { Remove-Item -LiteralPath $dlDir -Recurse -Force }
  }
}

switch ($Action) {
  'Stage' { Invoke-Stage }
  'Approve' { Invoke-Approve }
  'Publish' { Invoke-ReleaseCheck $true }
  'Verify' { Invoke-ReleaseCheck $false }
}
