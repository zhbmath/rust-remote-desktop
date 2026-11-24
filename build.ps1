# Cross-platform build script for Rust Remote Desktop
#
# Usage:
#   .\build.ps1                          # Build for Windows (current platform)
#   .\build.ps1 -Platform windows        # Build for Windows
#   .\build.ps1 -Platform linux          # Build for Linux (via WSL2)
#   .\build.ps1 -Platform linux -Hw vaapi
#   .\build.ps1 -Debug                   # Debug build
#   .\build.ps1 -Run                     # Build and run

param(
    [ValidateSet("windows", "linux", "macos", "current")]
    [string]$Platform = "current",

    [ValidateSet("release", "debug")]
    [string]$BuildType = "release",

    [string]$Hw = "",

    [switch]$Run = $false
)

if ($Platform -eq "current") {
    $Platform = "windows"
}

$BuildFlag = if ($BuildType -eq "release") { "--release" } else { "" }
$HwFlag = if ($Hw) { "--hw $Hw" } else { "" }

Write-Host "========================================="
Write-Host "  Rust Remote Desktop - Build"
Write-Host "========================================="
Write-Host "  Platform: $Platform"
Write-Host "  Build:    $BuildType"
Write-Host "  Encoder:  $(if ($Hw) { $Hw } else { 'auto' })"
Write-Host "========================================="

switch ($Platform) {
    "windows" {
        Write-Host "[build] Building for Windows (native)..."
        cargo build $BuildFlag
        $Binary = "target/$BuildType/remote-desktop.exe"
    }
    "linux" {
        Write-Host "[build] Building for Linux (via WSL2)..."
        $ProjectPath = (Get-Location).Path
        $WslPath = $ProjectPath -replace '\\', '/' -replace '^([A-Za-z]):', '/mnt/$1'
        wsl -d Ubuntu-22.04 -- bash -c @"
            source `"`$HOME/.cargo/env`" 2>/dev/null || true
            cd $WslPath
            cargo build $BuildFlag
"@
        $Binary = "target/$BuildType/remote-desktop"
    }
    "macos" {
        Write-Host "[error] macOS cross-compilation from Windows is not supported."
        Write-Host "  Please build natively on macOS."
        exit 1
    }
}

Write-Host ""
Write-Host "[build] Build complete: $Binary"

if ($Run) {
    Write-Host "[run] Starting remote-desktop..."
    if ($Platform -eq "linux") {
        $ProjectPath = (Get-Location).Path
        $WslPath = $ProjectPath -replace '\\', '/' -replace '^([A-Za-z]):', '/mnt/$1'
        wsl -d Ubuntu-22.04 -- bash -c @"
            source `"`$HOME/.cargo/env`" 2>/dev/null || true
            cd $WslPath
            ./target/$BuildType/remote-desktop $HwFlag
"@
    } else {
        & ".\$Binary" $HwFlag
    }
}
