<#
.SYNOPSIS
Build Antigravity Monitor native Rust binaries (GUI + CLI) and deploy to bin\.
Uses CARGO_BUILD_JOBS=4 by default to keep peak RAM bounded.
#>
param(
    [switch]$Offline,
    [int]$Jobs = 4
)
$ErrorActionPreference = 'Stop'
$repoRoot = Split-Path -Parent (Split-Path -Parent $MyInvocation.MyCommand.Path)
$rustDir = Join-Path $repoRoot "rust"
$binDir = Join-Path $repoRoot "bin"

if ($Jobs -lt 1) {
    throw "Jobs must be >= 1 (got $Jobs)"
}
if (-not (Test-Path -LiteralPath (Join-Path $rustDir "Cargo.toml"))) {
    throw "Cargo workspace not found at $rustDir"
}

$env:CARGO_BUILD_JOBS = "$Jobs"
$cargoArgs = @("build", "--release", "-j", "$Jobs")
if ($Offline) {
    $cargoArgs += "--offline"
}

Write-Host "[build_rust] Running: cargo $($cargoArgs -join ' ') in $rustDir"
Push-Location -LiteralPath $rustDir
try {
    # Windows PowerShell 5.1 treats native command stderr progress lines ("Compiling ...") as terminating errors under Stop
    $prevEap = $ErrorActionPreference
    $ErrorActionPreference = 'Continue'
    try {
        & cargo @cargoArgs
        $cargoExit = $LASTEXITCODE
    } finally {
        $ErrorActionPreference = $prevEap
    }
    if ($cargoExit -ne 0) {
        throw "cargo build failed with exit code $cargoExit"
    }
} finally {
    Pop-Location
}

New-Item -ItemType Directory -Path $binDir -Force | Out-Null
# Best-effort cleanup of stale .old files from earlier hot-replacements
Get-ChildItem -LiteralPath $binDir -Filter "*.old" -ErrorAction SilentlyContinue | ForEach-Object {
    Remove-Item -LiteralPath $_.FullName -Force -ErrorAction SilentlyContinue
}

$releaseDir = Join-Path $rustDir "target\release"
$hotSwapped = $false
foreach ($name in @("antigravity-monitor.exe", "antigravity-monitor-cli.exe")) {
    $src = Join-Path $releaseDir $name
    $dst = Join-Path $binDir $name
    if (-not (Test-Path -LiteralPath $src)) {
        throw "Expected build artifact missing: $src"
    }
    try {
        Copy-Item -LiteralPath $src -Destination $dst -Force
    } catch {
        # Windows allows renaming a running executable image even when overwrite is locked
        $oldDst = "$dst.old"
        Remove-Item -LiteralPath $oldDst -Force -ErrorAction SilentlyContinue
        Move-Item -LiteralPath $dst -Destination $oldDst -Force
        Copy-Item -LiteralPath $src -Destination $dst -Force
        $hotSwapped = $true
        Write-Host "[build_rust] Running binary locked; staged old image to $oldDst"
    }
    $sizeKb = [math]::Round((Get-Item -LiteralPath $dst).Length / 1024, 1)
    Write-Host "[build_rust] Deployed $dst ($sizeKb KiB)"
}
if ($hotSwapped) {
    Write-Host "[build_rust] Done (note: restart running monitor to activate the newly built binary)."
} else {
    Write-Host "[build_rust] Done."
}
