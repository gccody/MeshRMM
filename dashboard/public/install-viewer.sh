#!/bin/sh
# Installs MeshRMM Remote, the viewer, for the current user of this Mac or
# Linux computer, without administrator rights. The website's "Remote app"
# menu shows the command that runs it:
#
#   curl -fsSL https://rmm.example.com/install-viewer.sh |
#     sh -s -- https://rmm.example.com
#
# It downloads the server's viewer for this computer, which installs itself.
# A browser's download can't do that in one step: Linux browsers save it
# without the right to run, and macOS blocks an app that isn't notarized. It's
# plain POSIX sh, so it runs under dash and BusyBox too.
set -eu

fail() {
    echo "$1" >&2
    exit 1
}

# Saves the server's file $1 as $2.
download() {
    if command -v curl >/dev/null 2>&1; then
        STATUS=$(curl -sSL --proto '=https' -o "$2" -w '%{http_code}' "$ORIGIN/downloads/$1") ||
            fail "The viewer could not be downloaded."
        if [ "$STATUS" != 200 ]; then
            # The server explains itself in {"error": "..."}.
            REASON=$(LC_ALL=C sed -n 's/.*"error" *: *"\([^"]*\)".*/\1/p' "$2" 2>/dev/null || true)
            fail "The server didn't provide the viewer (HTTP $STATUS). $REASON"
        fi
    elif command -v wget >/dev/null 2>&1; then
        wget -q -O "$2" "$ORIGIN/downloads/$1" || fail "The server didn't provide the viewer."
    else
        fail "Install curl or wget, then run the installer again."
    fi
}

install_linux() {
    case "$(uname -m)" in
        x86_64 | amd64) ARCH=x64 ;;
        aarch64 | arm64) ARCH=arm64 ;;
        *) fail "MeshRMM Remote doesn't support $(uname -m) computers." ;;
    esac
    # /tmp is mounted noexec on some computers, and the download has to run.
    WORK=$(mktemp -d /var/tmp/meshrmm-viewer-install.XXXXXX)
    download "meshrmm-remote-linux-$ARCH" "$WORK/meshrmm-remote"
    chmod 755 "$WORK/meshrmm-remote"
    "$WORK/meshrmm-remote" --install
}

install_macos() {
    # Not `uname -m`, which says x86_64 in a Terminal that runs under Rosetta.
    [ "$(sysctl -n hw.optional.arm64 2>/dev/null || true)" = 1 ] ||
        fail "MeshRMM Remote needs a Mac with Apple silicon."
    WORK=$(mktemp -d /tmp/meshrmm-viewer-install.XXXXXX)
    download meshrmm-remote-macos-arm64.zip "$WORK/viewer.zip"
    ditto -x -k "$WORK/viewer.zip" "$WORK"
    APP="$WORK/MeshRMM Remote.app"
    codesign --verify --strict --deep "$APP" ||
        fail "The downloaded viewer's code signature is invalid."
    "$APP/Contents/MacOS/meshrmm-remote" --install
}

# Called on the last line, so a download of this script that was cut short
# does nothing.
main() {
    if [ "$#" -ne 1 ]; then
        echo "Usage: install-viewer.sh <server URL>" >&2
        exit 2
    fi
    ORIGIN=${1%/}
    case "$ORIGIN" in
        https://*) ;;
        *) echo "The server URL must use HTTPS." >&2; exit 2 ;;
    esac
    # The viewer is installed in the home folder of the user who runs this.
    [ "$(id -u)" -ne 0 ] || fail "Run the installer without sudo."
    WORK=
    trap '[ -z "$WORK" ] || rm -rf -- "$WORK"' EXIT
    trap 'exit 130' INT
    trap 'exit 143' TERM
    echo "Downloading MeshRMM Remote..."
    case "$(uname -s)" in
        Linux) install_linux ;;
        Darwin) install_macos ;;
        *) fail "MeshRMM Remote doesn't support $(uname -s) computers." ;;
    esac
}

main "$@"
