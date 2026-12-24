#!/usr/bin/env bash
#
# Checks to run before pushing.
#
#   scripts/check.sh          everything below, in parallel
#   scripts/check.sh native   format, clippy and tests on this system
#   scripts/check.sh cross    from an Apple Silicon Mac: clippy for Windows and
#                             Intel Macs, and the tests on Windows (under Wine)
#   scripts/check.sh repo     lint the workflows and shell scripts
#
# CI runs `native` on macOS and on Windows. `cross` finds most Windows failures
# before they get there. It cannot start the app itself, because Wine has no
# WebView2.
#
# One-time setup for `cross` and `repo`:
#   brew install llvm actionlint shellcheck
#   cargo install --locked cargo-xwin
#   rustup target add x86_64-apple-darwin {x86_64,aarch64}-pc-windows-msvc
#   Docker (OrbStack or Docker Desktop), running
#
# cargo-xwin downloads Microsoft's CRT and Windows SDK on first use. Using it
# means accepting their license terms.

set -euo pipefail
cd "$(dirname "$0")/../src-tauri"

readonly WINE_IMAGE=pouch-wine

native() {
    cargo fmt --check
    cargo clippy --locked --all-targets -- -D warnings
    cargo test --locked
}

cross() {
    # Own target directory, so that `native` can run at the same time.
    export CARGO_TARGET_DIR="$PWD/target/cross"

    cargo clippy --locked --all-targets --target x86_64-apple-darwin -- -D warnings

    PATH="$(brew --prefix llvm)/bin:$PATH"
    cargo xwin clippy --locked --all-targets --target x86_64-pc-windows-msvc -- -D warnings

    # Test the ARM64 build: Wine then runs natively. x86_64 Wine crashes under
    # Rosetta. `ring` needs the plain clang driver for this target.
    docker build --quiet --tag "$WINE_IMAGE" - <<'DOCKERFILE'
FROM debian:stable-slim
RUN apt-get update \
 && apt-get install --yes --no-install-recommends wine wine64 \
 && rm -rf /var/lib/apt/lists/*
DOCKERFILE
    CARGO_TARGET_AARCH64_PC_WINDOWS_MSVC_RUNNER="../scripts/check.sh wine" \
        cargo xwin test --cross-compiler clang --locked --target aarch64-pc-windows-msvc
}

# Runs one Windows executable for `cross`. The repository is mounted at its own
# path, so paths baked in at compile time stay valid.
wine() {
    local repo
    repo="$(cd .. && pwd)"
    docker run --rm --network none --volume "$repo:$repo:ro" --workdir /tmp \
        --env WINEDEBUG=-all "$WINE_IMAGE" wine "$@"
}

repo() {
    cd ..
    actionlint
    shellcheck scripts/*.sh
}

all() {
    local groups=(native cross repo) pids=() logs failed=0 i
    logs="$(mktemp -d)"
    for i in "${!groups[@]}"; do
        ../scripts/check.sh "${groups[$i]}" >"$logs/${groups[$i]}.log" 2>&1 &
        pids+=($!)
    done
    for i in "${!groups[@]}"; do
        if wait "${pids[$i]}"; then
            echo "ok      ${groups[$i]}"
        else
            echo "FAILED  ${groups[$i]} (full log: $logs/${groups[$i]}.log)"
            tail -n 40 "$logs/${groups[$i]}.log"
            failed=1
        fi
    done
    return "$failed"
}

case "${1:-all}" in
    all | native | cross | repo) "${1:-all}" ;;
    wine) "$@" ;;
    *)
        sed -n '3,/^$/{s/^# \{0,1\}//p;}' "../scripts/check.sh" >&2
        exit 2
        ;;
esac
