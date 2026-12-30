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

$targetRoot = if ($env:CARGO_TARGET_DIR -and $env:CARGO_TARGET_DIR.Trim()) {
    $env:CARGO_TARGET_DIR.Trim()
} else {
    Join-Path $rustDir "target"
}
$releaseDir = Join-Path $targetRoot "release"
$bins = @("antigravity-monitor.exe", "antigravity-monitor-cli.exe")

# Pre-validate BOTH release binaries exist before touching bin\ to prevent mixed-version deployment
foreach ($name in $bins) {
    $src = Join-Path $releaseDir $name
    if (-not (Test-Path -LiteralPath $src)) {
        throw "Expected build artifact missing before deploy: $src"
    }
}

$hotSwapped = $false
$deployed = @()
try {
    foreach ($name in $bins) {
        $src = Join-Path $releaseDir $name
        $dst = Join-Path $binDir $name
        $bak = "$dst.bak_stage"
        Remove-Item -LiteralPath $bak -Force -ErrorAction SilentlyContinue
        $hadPrev = Test-Path -LiteralPath $dst
        $movedOld = $false
        if ($hadPrev) {
            try {
                Copy-Item -LiteralPath $dst -Destination $bak -Force
            } catch {
                # Ignore backup copy error if locked; we will stage via rename below
            }
        }
        try {
            Copy-Item -LiteralPath $src -Destination $dst -Force
        } catch {
            # Windows allows renaming a running executable image even when overwrite is locked
            $oldDst = "$dst.old"
            Remove-Item -LiteralPath $oldDst -Force -ErrorAction SilentlyContinue
            Move-Item -LiteralPath $dst -Destination $oldDst -Force
            try {
                Copy-Item -LiteralPath $src -Destination $dst -Force
            } catch {
                # Restore renamed running binary if copy failed
                if (Test-Path -LiteralPath $oldDst) {
                    Move-Item -LiteralPath $oldDst -Destination $dst -Force -ErrorAction SilentlyContinue
                }
                throw
            }
            $movedOld = $true
            $hotSwapped = $true
            Write-Host "[build_rust] Running binary locked; staged old image to $oldDst"
        }
        $deployed += @{ Dst = $dst; Bak = $bak; Old = "$dst.old"; MovedOld = $movedOld; HadPrev = $hadPrev }
        $sizeKb = [math]::Round((Get-Item -LiteralPath $dst).Length / 1024, 1)
        Write-Host "[build_rust] Deployed $dst ($sizeKb KiB)"
    }
} catch {
    # Roll back any already-deployed binary so GUI + CLI never end up version-skewed
    foreach ($rec in $deployed) {
        if ($rec.MovedOld -and (Test-Path -LiteralPath $rec.Old)) {
            Remove-Item -LiteralPath $rec.Dst -Force -ErrorAction SilentlyContinue
            Move-Item -LiteralPath $rec.Old -Destination $rec.Dst -Force -ErrorAction SilentlyContinue
        } elseif ($rec.HadPrev -and (Test-Path -LiteralPath $rec.Bak)) {
            Copy-Item -LiteralPath $rec.Bak -Destination $rec.Dst -Force -ErrorAction SilentlyContinue
        }
    }
    throw
} finally {
    foreach ($name in $bins) {
        Remove-Item -LiteralPath (Join-Path $binDir "$name.bak_stage") -Force -ErrorAction SilentlyContinue
    }
}
if ($hotSwapped) {
    Write-Host "[build_rust] Done (note: restart running monitor to activate the newly built binary)."
} else {
    Write-Host "[build_rust] Done."
}
