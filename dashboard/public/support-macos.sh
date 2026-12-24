#!/bin/sh
# Runs the MeshRMM support program on this Mac, for help from a technician,
# and removes it afterwards. The server's /support page shows the command:
#
#   { echo CODE=123456789
#     curl -fsSL https://rmm.example.com/support-macos.sh; } |
#     /bin/sh -s -- https://rmm.example.com
#
# It downloads the server's Agent, which the server signs with the company's
# Developer ID when it's set up to, checks its code signature, and starts it
# as a support program. Nothing is installed. The code comes in front of this
# script: every user can read a program's arguments.
set -eu

if [ "$#" -ne 1 ]; then
    echo "Usage: support-macos.sh <server URL>" >&2
    exit 2
fi
ORIGIN=${1%/}
CODE=${CODE:-}
case "$ORIGIN" in
    https://*) ;;
    *) echo "The server URL must use HTTPS." >&2; exit 2 ;;
esac
if [ "$(id -u)" -eq 0 ]; then
    echo "Run the support program without sudo." >&2
    exit 1
fi

IDENTIFIER=com.meshrmm.agent
# Not the temporary folder: macOS doesn't look up apps there, so its prompts
# would name the program's file, and tccutil below wouldn't find it.
BASE="$HOME/Library/Caches"
mkdir -p "$BASE"
BASE=$(cd "$BASE" && pwd -P)
# What a Mac that lost power in the middle of a support session still has.
find "$BASE" -maxdepth 1 -name 'meshrmm-support-????????' -mtime +1 -exec rm -rf -- {} + || true
WORK=$(mktemp -d "$BASE/meshrmm-support-XXXXXXXX")
APP="$WORK/MeshRMM Agent.app"

clean_up() {
    trap '' INT TERM
    # Ctrl+C ends `open`, not the program it waits for.
    if pkill -TERM -f "^$APP/"; then
        WAITED=0
        while pgrep -f "^$APP/" >/dev/null && [ "$WAITED" -lt 10 ]; do
            sleep 1
            WAITED=$((WAITED + 1))
        done
        pkill -KILL -f "^$APP/" || true
    fi
    # What macOS kept for the program, unless an installed Agent uses it.
    # tccutil knows the program only while its files are there.
    if [ ! -e "/Library/Application Support/MeshRMM/MeshRMM Agent.app" ]; then
        tccutil reset All "$IDENTIFIER" >/dev/null 2>&1 || true
        defaults delete "$IDENTIFIER" >/dev/null 2>&1 || true
        rm -rf -- "$HOME/Library/Caches/$IDENTIFIER" \
            "$HOME/Library/Saved Application State/$IDENTIFIER.savedState"
    fi
    rm -rf -- "$WORK"
    echo "The support program was removed."
}
trap clean_up EXIT
trap 'exit 130' INT
trap 'exit 143' TERM
# Closing the Terminal window must not leave the program behind.
trap '' HUP

echo "Downloading the support program..."
STATUS=$(curl -sSL --proto '=https' -o "$WORK/agent.zip" -w '%{http_code}' \
    "$ORIGIN/downloads/meshrmm-agent-macos.zip")
if [ "$STATUS" != 200 ]; then
    # The server explains itself in {"error": "..."}.
    REASON=$(plutil -extract error raw -o - "$WORK/agent.zip" 2>/dev/null || true)
    echo "The server didn't provide the support program (HTTP $STATUS). $REASON" >&2
    exit 1
fi
ditto -x -k "$WORK/agent.zip" "$WORK"
rm -f -- "$WORK/agent.zip"
if ! codesign --verify --strict --deep "$APP"; then
    echo "The downloaded program's code signature is invalid." >&2
    exit 1
fi
echo "The support program is open. It is removed when you close its window."
# In a folder only this user can enter.
printf '%s' "$CODE" >"$WORK/code"
# Through `open`, so that macOS asks for the program's permissions, not
# Terminal's.
open -n -W "$APP" --args --quick-support "$WORK" "$ORIGIN"
# The program starts over once macOS allowed what it needs, which `open` may
# take for its end.
while pgrep -f "^$APP/" >/dev/null; do
    sleep 1
done
