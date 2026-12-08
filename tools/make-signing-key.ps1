# Makes the key that releases are signed with. Installed copies only run an update whose
# signature matches the public half built in from assets/update-key.pub.
#
#   powershell -File tools\make-signing-key.ps1
#
# Then give the private half to the release workflow, and keep the file somewhere safe:
#
#   gh secret set UPDATE_SIGNING_KEY < $HOME\screen-recorder-update-signing-key.txt
#
# Only run this once. Copies already installed only trust the key they were built with.

param(
    [string]$Out = "$HOME\screen-recorder-update-signing-key.txt",
    [switch]$Force
)

$ErrorActionPreference = 'Stop'
$pub = Join-Path $PSScriptRoot '..\assets\update-key.pub'
$hasPub = (Test-Path $pub) -and ("$(Get-Content $pub -Raw)".Trim().Length -gt 0)
if (($hasPub -or (Test-Path $Out)) -and -not $Force) {
    throw "A signing key already exists ($pub or $Out). Replacing it stops installed copies from updating; use -Force if you really mean to."
}

$ec = [System.Security.Cryptography.ECDsa]::Create([System.Security.Cryptography.ECCurve+NamedCurves]::nistP256)
$p = $ec.ExportParameters($true)
$hex = -join (($p.Q.X + $p.Q.Y) | ForEach-Object { $_.ToString('x2') })

# Private: D, X and Y, base64. Public: X and Y, hex.
[IO.File]::WriteAllText($Out, [Convert]::ToBase64String($p.D + $p.Q.X + $p.Q.Y))
[IO.File]::WriteAllText((Resolve-Path (Split-Path $pub)).Path + '\update-key.pub', "$hex`n")

Write-Host "Public key written to assets\update-key.pub (commit it)."
Write-Host "Private key written to $Out. Back it up somewhere safe, then run:"
Write-Host "  gh secret set UPDATE_SIGNING_KEY < `"$Out`""
