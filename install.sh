#!/usr/bin/env bash
# v4live installer — Ubuntu/Debian, Fedora, Arch, openSUSE.
# Installs build+runtime deps, builds the release binary, and drops a binary
# and a .desktop launcher into a user prefix (no root needed for the install
# itself; only dep install and the video-group fix use sudo).
#
# Usage:
#   ./install.sh              build + install into ~/.local
#   ./install.sh --no-deps    skip the package-manager step (just build+install)
#   ./install.sh --uninstall  remove the installed binary and launcher
#
# Override the target prefix with PREFIX=/usr/local ./install.sh (uses sudo).
set -euo pipefail

APP=v4live
SRC_DIR="$(cd "$(dirname "$0")" && pwd)"
PREFIX="${PREFIX:-$HOME/.local}"
BIN_DIR="$PREFIX/bin"
DESKTOP_DIR="$PREFIX/share/applications"

# Use sudo for a system prefix we can't write to directly.
SUDO=""
if [ ! -w "$(dirname "$PREFIX")" ] && [ "$(id -u)" -ne 0 ]; then
    SUDO="sudo"
fi

ICON_DIR="$PREFIX/share/icons/hicolor"

uninstall() {
    $SUDO rm -f "$BIN_DIR/$APP" "$DESKTOP_DIR/$APP.desktop" \
        "$ICON_DIR/scalable/apps/$APP.svg" "$ICON_DIR/256x256/apps/$APP.png"
    echo "Removed $APP from $PREFIX."
    exit 0
}

install_deps() {
    echo ">> Installing dependencies ..."
    if command -v dnf >/dev/null 2>&1; then
        sudo dnf install -y cargo vulkan-loader mesa-vulkan-drivers alsa-lib-devel
    elif command -v apt-get >/dev/null 2>&1; then
        sudo apt-get update
        sudo apt-get install -y cargo libvulkan1 mesa-vulkan-drivers libasound2-dev
    elif command -v pacman >/dev/null 2>&1; then
        sudo pacman -S --needed --noconfirm rust vulkan-icd-loader alsa-lib
    elif command -v zypper >/dev/null 2>&1; then
        sudo zypper install -y cargo libvulkan1 Mesa-libva alsa-devel
    else
        echo "!! Unknown distro. Install manually: a Rust toolchain (cargo),"
        echo "   a Vulkan loader + driver, and ALSA dev headers."
    fi
}

main() {
    case "${1:-}" in
        --uninstall) uninstall ;;
        --no-deps) ;;
        "") install_deps ;;
        *) echo "unknown option: $1"; exit 1 ;;
    esac

    if ! command -v cargo >/dev/null 2>&1; then
        echo "!! cargo not found. Install Rust (https://rustup.rs) and re-run." >&2
        exit 1
    fi

    echo ">> Building release ..."
    cargo build --release --manifest-path "$SRC_DIR/Cargo.toml"

    echo ">> Installing into $PREFIX ..."
    $SUDO install -Dm755 "$SRC_DIR/target/release/$APP" "$BIN_DIR/$APP"
    $SUDO install -Dm644 "$SRC_DIR/assets/v4live.svg" "$ICON_DIR/scalable/apps/$APP.svg"
    $SUDO install -Dm644 "$SRC_DIR/assets/v4live-256.png" "$ICON_DIR/256x256/apps/$APP.png"
    $SUDO install -d "$DESKTOP_DIR"
    $SUDO tee "$DESKTOP_DIR/$APP.desktop" >/dev/null <<EOF
[Desktop Entry]
Type=Application
Name=v4live
Comment=Zero-latency V4L2 USB capture viewer
Exec=$BIN_DIR/$APP
Icon=v4live
Terminal=false
Categories=AudioVideo;Video;Player;
EOF
    command -v gtk-update-icon-cache >/dev/null 2>&1 &&
        $SUDO gtk-update-icon-cache -qtf "$ICON_DIR" 2>/dev/null || true

    # Capture devices live in the 'video' group; add the user if missing.
    if ! id -nG "$USER" | tr ' ' '\n' | grep -qx video; then
        echo ">> Adding $USER to the 'video' group (needs sudo; re-login to apply) ..."
        sudo usermod -aG video "$USER" || echo "   (skipped — add yourself to 'video' manually)"
    fi

    echo ""
    echo "Installed: $BIN_DIR/$APP"
    case ":$PATH:" in
        *":$BIN_DIR:"*) echo "Run it with: $APP" ;;
        *) echo "Note: $BIN_DIR is not on your PATH. Run it with: $BIN_DIR/$APP" ;;
    esac
}

main "$@"
