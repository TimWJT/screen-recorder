# Releases a new version: sets the version, runs the tests, commits, tags and pushes.
# GitHub then builds the portable exe and attaches it to a DRAFT release (about 5 minutes).
#
#   powershell -File tools\release.ps1 1.0.1

param([Parameter(Mandatory)][string]$Version)

$ErrorActionPreference = 'Stop'
Set-Location (Split-Path $PSScriptRoot)

if ($Version -notmatch '^\d+\.\d+\.\d+$') { throw "Use a version like 1.0.1, not '$Version'." }
if (git status --porcelain) { throw 'There are uncommitted changes. Commit them first, then release.' }
if ((git branch --show-current) -ne 'master') { throw 'Release from the master branch.' }

git pull --ff-only
if ($LASTEXITCODE -ne 0) { throw 'Could not update from GitHub.' }
git fetch --tags --quiet
if (git tag --list "v$Version") { throw "v$Version is already released." }

$toml = 'Cargo.toml'
$text = [IO.File]::ReadAllText((Resolve-Path $toml))
$current = [regex]::Match($text, '(?m)^version = "([^"]+)"').Groups[1].Value
if ([version]$Version -lt [version]$current) { throw "$Version is lower than the current version $current." }
if ($Version -ne $current) {
    $re = [regex]'(?m)^version = "[^"]+"'
    [IO.File]::WriteAllText((Resolve-Path $toml), $re.Replace($text, "version = `"$Version`"", 1))
}

# Also updates Cargo.lock's entry for this crate.
cargo test --release
if ($LASTEXITCODE -ne 0) { git checkout -- Cargo.toml Cargo.lock; throw 'Tests failed, so nothing was released.' }

if ($Version -ne $current) {
    git commit -am "Screen Recorder $Version"
    if ($LASTEXITCODE -ne 0) { throw 'Commit failed.' }
}
git tag "v$Version"
git push origin master "v$Version"
if ($LASTEXITCODE -ne 0) { throw 'Push failed. The tag exists locally; fix the problem and run: git push origin master v' + $Version }

Write-Host ""
Write-Host "Tagged v$Version. GitHub is building the draft release (about 5 minutes):"
Write-Host "  https://github.com/TimWJT/screen-recorder/actions"
Write-Host "Then publish it: gh release edit v$Version --draft=false"
