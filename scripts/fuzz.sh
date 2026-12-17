#!/bin/sh
# Runs cargo-fuzz on the fuzz targets in fuzz/ (see docs/fuzzing.md). It
# builds them with the nightly Rust that libFuzzer's sanitizers need, pinned
# so that every run builds alike, and with the main workspace's Cargo.lock,
# so that the fuzzers test the dependency versions MeshRMM ships. Its
# arguments go to cargo fuzz:
#
#   scripts/fuzz.sh list
#   scripts/fuzz.sh run turn_server -- -max_total_time=600
#   scripts/fuzz.sh run turn_server fuzz/artifacts/turn_server/crash-...
#   scripts/fuzz.sh tmin turn_server fuzz/artifacts/turn_server/crash-...
#
# Needs rustup and cargo-fuzz (cargo install cargo-fuzz --locked).
set -eu

SCRIPT_DIR=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
ROOT_DIR=$(CDPATH= cd -- "$SCRIPT_DIR/.." && pwd)
NIGHTLY=nightly-2026-12-17

if ! command -v cargo-fuzz >/dev/null 2>&1; then
    echo "$0 needs cargo-fuzz: cargo install cargo-fuzz --locked" >&2
    exit 1
fi
if ! RUSTUP_AUTO_INSTALL=0 rustup run "$NIGHTLY" rustc --version >/dev/null 2>&1; then
    rustup toolchain install "$NIGHTLY" --profile minimal
fi
cp -- "$ROOT_DIR/Cargo.lock" "$ROOT_DIR/fuzz/Cargo.lock"
cd -- "$ROOT_DIR"
exec cargo "+$NIGHTLY" fuzz "$@"
