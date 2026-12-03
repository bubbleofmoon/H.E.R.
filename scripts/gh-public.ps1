# Launcher for scripts/gh-public.py (the public posting guard).
$ErrorActionPreference = 'Continue'
$root = if ($PSScriptRoot) { $PSScriptRoot } else { Split-Path -Parent $MyInvocation.MyCommand.Path }
$py = if (Get-Command python -ErrorAction SilentlyContinue) { 'python' } else { 'python3' }
$prevEncoding = $OutputEncoding
$OutputEncoding = New-Object Text.UTF8Encoding $false
try {
    $items = [string[]]@($args | ForEach-Object { [string]$_ })
    ConvertTo-Json -InputObject $items -Compress | & $py -I (Join-Path $root 'gh-public.py') --launcher ps1 --argv-json-stdin
    if ($null -eq $LASTEXITCODE) { exit 2 }
    exit $LASTEXITCODE
} finally {
    $OutputEncoding = $prevEncoding
}
