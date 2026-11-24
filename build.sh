#!/usr/bin/env bash
#
# Cross-platform build script for Rust Remote Desktop
#
# Usage:
#   ./build.sh                    # Build for current platform
#   ./build.sh --platform windows # Build for Windows (native)
#   ./build.sh --platform linux   # Build for Linux (via WSL2)
#   ./build.sh --platform linux --hw vaapi   # Specify encoder
#   ./build.sh --release          # Release build (default)
#   ./build.sh --debug            # Debug build
#   ./build.sh --run              # Build and run
#

set -e

PLATFORM="current"
BUILD_TYPE="release"
HW_ARG=""
RUN_AFTER=false
EXTRA_ARGS=""

while [[ $# -gt 0 ]]; do
    case $1 in
        --platform)
            shift
            PLATFORM="$1"
            ;;
        --hw)
            shift
            HW_ARG="--hw $1"
            ;;
        --release)
            BUILD_TYPE="release"
            ;;
        --debug)
            BUILD_TYPE="debug"
            ;;
        --run)
            RUN_AFTER=true
            ;;
        *)
            EXTRA_ARGS="$EXTRA_ARGS $1"
            ;;
    esac
    shift
done

# Detect current platform if not specified
if [ "$PLATFORM" == "current" ]; then
    if [[ "$OSTYPE" == "linux-gnu"* ]]; then
        PLATFORM="linux"
    elif [[ "$OSTYPE" == "darwin"* ]]; then
        PLATFORM="macos"
    else
        PLATFORM="windows"
    fi
fi

BUILD_FLAG=""
if [ "$BUILD_TYPE" == "release" ]; then
    BUILD_FLAG="--release"
fi

echo "========================================="
echo "  Rust Remote Desktop - Build"
echo "========================================="
echo "  Platform: $PLATFORM"
echo "  Build:    $BUILD_TYPE"
echo "  Encoder:  ${HW_ARG:-auto}"
echo "========================================="

case $PLATFORM in
    windows)
        echo "[build] Building for Windows (native)..."
        cargo build $BUILD_FLAG
        BINARY="target/$BUILD_TYPE/remote-desktop.exe"
        ;;
    linux)
        # Check if running on Windows with WSL2
        if [ -n "$WSL_DISTRO_NAME" ] || grep -qi microsoft /proc/version 2>/dev/null; then
            echo "[build] Building for Linux (native in WSL2)..."
            source "$HOME/.cargo/env" 2>/dev/null || true
            cargo build $BUILD_FLAG
            BINARY="target/$BUILD_TYPE/remote-desktop"
        elif command -v wsl &> /dev/null; then
            # Detect default WSL distro (supports Ubuntu 22.04, 24.04, 26.04, etc.)
            WSL_DISTRO=$(wsl -l -q 2>/dev/null | tr -d '\0' | grep -i ubuntu | head -1 | tr -d '[:space:]')
            if [ -z "$WSL_DISTRO" ]; then
                WSL_DISTRO=$(wsl -l -q 2>/dev/null | tr -d '\0' | head -1 | tr -d '[:space:]')
            fi
            echo "[build] Building for Linux (via WSL2: $WSL_DISTRO)..."
            wsl -d "$WSL_DISTRO" -- bash -c "
                source \$HOME/.cargo/env 2>/dev/null || true
                # wsl.exe inherits the current Windows directory (translated to /mnt/<drive>/...)
                cargo build $BUILD_FLAG
            "
            BINARY="target/$BUILD_TYPE/remote-desktop"
        else
            echo "[build] Building for Linux (native)..."
            cargo build $BUILD_FLAG
            BINARY="target/$BUILD_TYPE/remote-desktop"
        fi
        ;;
    macos)
        echo "[build] Building for macOS (native)..."
        cargo build $BUILD_FLAG
        BINARY="target/$BUILD_TYPE/remote-desktop"
        ;;
    *)
        echo "[error] Unknown platform: $PLATFORM"
        echo "  Available: windows, linux, macos"
        exit 1
        ;;
esac

echo ""
echo "[build] Build complete: $BINARY"

if $RUN_AFTER; then
    echo "[run] Starting remote-desktop..."
    if [ "$PLATFORM" == "linux" ] && command -v wsl &> /dev/null && [ -z "$WSL_DISTRO_NAME" ]; then
        WSL_DISTRO=$(wsl -l -q 2>/dev/null | tr -d '\0' | grep -i ubuntu | head -1 | tr -d '[:space:]')
        [ -z "$WSL_DISTRO" ] && WSL_DISTRO=$(wsl -l -q 2>/dev/null | tr -d '\0' | head -1 | tr -d '[:space:]')
        wsl -d "$WSL_DISTRO" -- bash -c "
            source \$HOME/.cargo/env 2>/dev/null || true
            # wsl.exe inherits the current Windows directory (translated to /mnt/<drive>/...)
            ./target/$BUILD_TYPE/remote-desktop $HW_ARG $EXTRA_ARGS
        "
    else
        ./$BINARY $HW_ARG $EXTRA_ARGS
    fi
fi
