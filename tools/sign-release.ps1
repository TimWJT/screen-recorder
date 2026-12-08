# Signs each installer in a folder with the key from tools/make-signing-key.ps1, writing
# <installer>.sig next to it: the ECDSA P-256 signature of its SHA-256, as hex. The release
# workflow runs this; the key comes from the UPDATE_SIGNING_KEY secret.
#
#   $env:UPDATE_SIGNING_KEY = Get-Content $HOME\screen-recorder-update-signing-key.txt
#   pwsh -File tools/sign-release.ps1 dist

param([Parameter(Mandatory)][string]$Dir)

$ErrorActionPreference = 'Stop'
if (-not $env:UPDATE_SIGNING_KEY) {
    Write-Warning 'UPDATE_SIGNING_KEY is not set; skipping installer .sig generation (in-app auto-update will open the Releases page instead).'
    exit 0
}
$k = [Convert]::FromBase64String($env:UPDATE_SIGNING_KEY.Trim())
if ($k.Length -ne 96) { throw 'UPDATE_SIGNING_KEY is not a key from tools/make-signing-key.ps1.' }

$p = New-Object System.Security.Cryptography.ECParameters
$p.Curve = [System.Security.Cryptography.ECCurve+NamedCurves]::nistP256
$p.D = [byte[]]$k[0..31]
$q = New-Object System.Security.Cryptography.ECPoint
$q.X = [byte[]]$k[32..63]
$q.Y = [byte[]]$k[64..95]
$p.Q = $q
$ec = [System.Security.Cryptography.ECDsa]::Create($p)

$built = "$(Get-Content (Join-Path $PSScriptRoot '../assets/update-key.pub') -Raw)".Trim()
$mine = -join ($k[32..95] | ForEach-Object { $_.ToString('x2') })
if ($built -ne $mine) { throw 'UPDATE_SIGNING_KEY does not match assets/update-key.pub.' }

$sha = [System.Security.Cryptography.SHA256]::Create()
$found = $false
foreach ($file in Get-ChildItem (Join-Path $Dir '*-setup.exe')) {
    $hash = $sha.ComputeHash([IO.File]::ReadAllBytes($file.FullName))
    $sig = -join ($ec.SignHash($hash) | ForEach-Object { $_.ToString('x2') })
    [IO.File]::WriteAllText("$($file.FullName).sig", $sig)
    Write-Host "Signed $($file.Name)"
    $found = $true
}
if (-not $found) { throw "No installer in $Dir to sign." }
