# Run the operator script against synthetic files and in-process command doubles.
param([Parameter(Mandatory = $true)][string]$Root)
$ErrorActionPreference = 'Stop'
$scriptPath = Join-Path $PSScriptRoot '..\release.ps1'
Import-Module "$PSHOME\Modules\Microsoft.PowerShell.Utility\Microsoft.PowerShell.Utility.psd1"
$env:PATH = $Root
$assets = Join-Path $Root 'fixture'
$images = @('her.exe', 'her-cli.exe', 'herupdate.exe')
$sha = 'a' * 40
$slug = 'bubbleofmoon/H.E.R.'
$workflow = '.github/workflows/release-build.yml'
$tag = 'v0.1.0'
$utf8 = [Text.UTF8Encoding]::new($false)
$log = [Collections.Generic.List[string]]::new()
$global:fixtureManifest = $null
$global:testCase = ''
$global:LASTEXITCODE = 0

function Write-Fixture($Path, $Value) {
  [IO.File]::WriteAllText($Path, $Value, $utf8)
}

function Get-FixtureHash($Path) {
  (Get-FileHash -LiteralPath $Path -Algorithm SHA256).Hash.ToLowerInvariant()
}

function New-Manifest {
  $files = @{}
  foreach ($name in $images) {
    $files[$name] = @{sha256 = Get-FixtureHash "$assets\$name"}
  }
  @{
    commitSha = $sha
    checksUrl = 'green'
    tag = $tag
    keys = @('one','two')
    trustGeneration = 1
    dryRun = $false
    binaries = $files
  }
}

# The real Python checks and key rotation have separate byte-level tests.
function python {
  $null = @($input)
  $global:LASTEXITCODE = 0
  switch ($args[2]) {
    '--stdin' { return }
    'validate-source' { return '{"trustGeneration":1,"keys":["one","two"]}' }
    'verify-checks' { return '{"checksUrl":"green"}' }
    'build-sums' {
      Copy-Item -LiteralPath "$assets\SHA256SUMS" -Destination $args[-1]
      return (@{trustGeneration = 1; sumsSha256 = $sumHash; binaries = $manifest.binaries} | ConvertTo-Json -Depth 5)
    }
    'latest-published-tag' { return '{"tag":null}' }
    'verify-go-ahead' { $log.Add('receipt'); return '{}' }
    'verify-manifest' { $log.Add('manifest'); return '{}' }
    'rehearse-feed' { $log.Add('rehearsal'); return '{"positiveInstall":"ok","negativeTamperedSignature":"refused"}' }
    default { throw "unexpected python $args" }
  }
}

function gh {
  $global:LASTEXITCODE = 0
  $cmd = "$($args[0]) $($args[1])"
  if ($args -contains '--help') { return }
  if ($args[0] -ne 'api' -and $args -cnotcontains $slug) { throw "wrong repository for $cmd" }
  switch ($cmd) {
    "api repos/$slug/immutable-releases" {
      $log.Add('immutable')
      if ($case -eq 'mutable') { return '{"enabled":false}' }
      return '{"enabled":true}'
    }
    "api repos/$slug/git/matching-refs/tags/$tag" {
      if ($case -eq 'existing tag') { return '[{"ref":"refs/tags/v0.1.0"}]' }
      return '[{"ref":"refs/tags/v0.1.00"}]'
    }
    "api repos/$slug/git/ref/tags/$tag" {
      return (@{object = @{type = 'commit'; sha = $sha}} | ConvertTo-Json)
    }
    "api repos/$slug/actions/runs/123" {
      $run = @{path = $workflow; event = 'workflow_dispatch'; head_sha = $sha; head_branch = 'main'; status = 'completed'; conclusion = 'success'}
      if ($case -eq 'branch') { $run.head_branch = 'other' }
      if ($case -eq 'workflow') { $run.path = '.github/workflows/other.yml' }
      if ($case -eq 'event') { $run.event = 'push' }
      if ($case -eq 'commit') { $run.head_sha = 'b' * 40 }
      return ($run | ConvertTo-Json)
    }
    'run download' {
      $log.Add('download')
      $dest = $args[[array]::IndexOf($args, '--dir') + 1]
      Copy-Item -Path "$assets\*.exe" -Destination $dest
      $downloadManifest = $global:fixtureManifest | ConvertTo-Json -Depth 5 | ConvertFrom-Json
      if ($global:testCase -eq 'wrong key') { $downloadManifest.keys = @('ONE', 'two') }
      Write-Fixture "$dest\build-manifest.json" ($downloadManifest | ConvertTo-Json -Depth 5)
      if ($case -eq 'bytes') { Write-Fixture "$dest\her.exe" 'changed' }
      return
    }
    'attestation verify' {
      $log.Add('provenance')
      $required = @{
        '--cert-identity' = "https://github.com/$slug/$workflow@refs/heads/main"
        '--source-digest' = $sha
        '--source-ref' = 'refs/heads/main'
      }
      foreach ($flag in $required.Keys) {
        if ($args -cnotcontains $flag -or $args[[array]::IndexOf($args, $flag)+1] -cne $required[$flag]) {
          throw "wrong $flag"
        }
      }
      if ($args -cnotcontains '--deny-self-hosted-runners') { throw 'hosted runners required' }
      if ($case -eq 'bad provenance') { $global:LASTEXITCODE = 1; return }
      $subjects = foreach ($name in $images) {
        $hash = Get-FixtureHash "$assets\$name"
        if ($case -eq 'different subject' -and $name -eq 'herupdate.exe') { $hash = 'c' * 64 }
        @{name = $name; digest = @{sha256 = $hash}}
      }
      return (ConvertTo-Json -Depth 8 -InputObject @(@{verificationResult = @{statement = @{subject = $subjects}}}))
    }
    'release list' { return '[]' }
    'release view' {
      if ($case -eq 'extra asset') { $extra = @{name='other.exe'} }
      if ($phase -eq 'Stage' -and -not $log.Contains('create')) {
        $global:LASTEXITCODE = 1
        return 'release not found'
      }
      $files = foreach ($name in ($images + @('SHA256SUMS','SHA256SUMS.minisig'))) {
        @{name = $name; digest = 'sha256:' + (Get-FixtureHash "$assets\$name")}
      }
      if ($extra) { $files += $extra }
      $published = $log.Contains('publish')
      $id = if ($case -eq 'replacement draft') { 8 } else { 7 }
      $body = if ($case -eq 'changed notes') { 'changed' } else { 'fixture' }
      return (@{tagName=$tag; name=$tag; body=$body; databaseId=$id; targetCommitish=$sha; isDraft=(-not $published); isPrerelease=$false; isImmutable=$published; assets=$files} | ConvertTo-Json -Depth 4)
    }
    'release create' {
      if ($args -cnotcontains '--draft' -or $args -cnotcontains $sha) { throw 'expected a draft for the selected commit' }
      $log.Add('create')
      return
    }
    'release download' {
      $log.Add('download')
      Copy-Item -Path "$assets\*" -Destination $args[[array]::IndexOf($args, '--dir')+1]
      return
    }
    'release edit' { $log.Add('publish'); return }
    'release verify' { $log.Add('verify'); return }
    'release verify-asset' {
      $log.Add('asset-' + [IO.Path]::GetFileName($args[3]))
      if ($case -eq 'post-check') { $global:LASTEXITCODE = 1 }
      return
    }
    default { throw "unexpected gh $args" }
  }
}

function Test-ReleaseCase($phase, $case, $expected, $pattern = '') {
  $log.Clear()
  $global:testCase = $case
  $options = @{
    Tag = $tag
    Action = $phase
    OrchRoot = "$Root\orch"
    VaultRoot = $Root
    MinisignPath = "$Root\minisign.ps1"
  }
  if ($phase -eq 'Stage') {
    $options.RunId = '123'
    $options.NotesFile = "$Root\notes.md"
    $options.MinisignKey = "$Root\dummy"
  }
  $global:fixtureManifest['dryRun'] = $case -eq 'dry manifest'
  if ($case -eq 'wrong key') { $global:fixtureManifest['keys'] = @('ONE', 'two') } else { $global:fixtureManifest['keys'] = @('one','two') }
  if ($case -eq 'dry run') { $options.DryRun = $true }
  $failure = ''
  try { & $scriptPath @options | Out-Null } catch { $failure = $_.Exception.Message }
  if (($pattern -and $failure -notmatch $pattern) -or (-not $pattern -and $failure) -or ($log -join ',') -cne $expected) {
    throw "Unexpected $phase/$case events [$log], error [$failure], expected [$expected] matching [$pattern]"
  }
}

[void][IO.Directory]::CreateDirectory($assets)
[void][IO.Directory]::CreateDirectory("$Root\releases\$tag")
foreach ($name in ($images + @('SHA256SUMS','SHA256SUMS.minisig'))) { Write-Fixture "$assets\$name" $name }
$manifest = New-Manifest
$global:fixtureManifest = $manifest
$sumHash = Get-FixtureHash "$assets\SHA256SUMS"
Write-Fixture "$Root\notes.md" 'fixture'
Write-Fixture "$Root\dummy" 'fixture'
Write-Fixture "$Root\minisign.ps1" '$log.Add("sign"); $global:LASTEXITCODE = 0; Copy-Item -LiteralPath "$assets\SHA256SUMS.minisig" -Destination $args[[array]::IndexOf($args, "-x")+1]'

Test-ReleaseCase Stage mutable 'immutable' 'immutable'
Test-ReleaseCase Stage 'existing tag' 'immutable' 'tag already exists'
foreach ($name in @('branch','event','workflow')) { Test-ReleaseCase Stage $name 'immutable' 'release-build' }
Test-ReleaseCase Stage commit 'immutable,download' 'commitSha'
Test-ReleaseCase Stage 'dry manifest' 'immutable,download' 'dry-run'
Test-ReleaseCase Stage 'wrong key' 'immutable,download' 'keys/trustGeneration'
Test-ReleaseCase Stage bytes 'immutable,download' 'SHA-256 mismatch'
Test-ReleaseCase Stage 'dry run' 'download'
Test-ReleaseCase Stage 'bad provenance' 'immutable,download,provenance' 'provenance'
Test-ReleaseCase Stage 'different subject' 'immutable,download,provenance' 'provenance'
Test-ReleaseCase Stage success 'immutable,download,provenance,sign,manifest,rehearsal,create'

Copy-Item -LiteralPath "$Root\orch\$tag\stage-receipt.json" -Destination "$Root\releases\$tag\go-ahead.json"
$verified = 'receipt,download,manifest,provenance'
Test-ReleaseCase Publish 'extra asset' '' 'five-asset'
Test-ReleaseCase Publish 'replacement draft' '' 'draft'
Test-ReleaseCase Publish 'changed notes' '' 'notes'
Test-ReleaseCase Publish 'bad provenance' $verified 'provenance'
Test-ReleaseCase Publish mutable "$verified,immutable" 'immutable'
Test-ReleaseCase Publish 'existing tag' "$verified,immutable" 'tag already exists'
Test-ReleaseCase Publish 'post-check' "$verified,immutable,publish,verify,asset-her.exe" 'already published'
Test-ReleaseCase Publish success "$verified,immutable,publish,verify,asset-her.exe,asset-her-cli.exe,asset-herupdate.exe,asset-SHA256SUMS,asset-SHA256SUMS.minisig"
