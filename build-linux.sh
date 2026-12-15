#!/bin/sh
set -eu
cd "$(dirname "$0")"
export SCB_WINDRES="${SCB_WINDRES:-x86_64-w64-mingw32-windres}"
export CARGO_TARGET_X86_64_PC_WINDOWS_GNU_LINKER="${CARGO_TARGET_X86_64_PC_WINDOWS_GNU_LINKER:-x86_64-w64-mingw32-gcc}"
target=x86_64-pc-windows-gnu

case "${1:-test}" in
  test)
    cargo fmt --all -- --check
    cargo test --locked --offline -p scb-core
    cargo test --locked --offline --workspace --lib --bins --no-run --target "$target"
    ;;
  release|package)
    target_dir="${CARGO_TARGET_DIR:-$PWD/target}"
    case "$target_dir" in /*) ;; *) target_dir="$PWD/$target_dir" ;; esac
    unset SCB_ENGINE_DLL SCB_SESSION_EXE
    # Preserve arguments containing spaces. Encoded flags take precedence over
    # the workspace's target configuration, so include its static CRT option.
    sep=$(printf '\037')
    flags="-C${sep}target-feature=+crt-static"
    if [ -n "${CARGO_ENCODED_RUSTFLAGS:-}" ]; then
      flags="$flags$sep$CARGO_ENCODED_RUSTFLAGS"
    elif [ -n "${RUSTFLAGS:-}" ]; then
      flags="$flags$sep$(printf '%s' "$RUSTFLAGS" | tr -s '[:space:]' "$sep")"
    fi
    sysroot=$(rustc --print sysroot)
    cargo_home="${CARGO_HOME:-$HOME/.cargo}"
    case "$cargo_home" in /*) ;; *) cargo_home="$PWD/$cargo_home" ;; esac
    for mapping in "$HOME=user" "$PWD=workspace" "$cargo_home=cargo" "$sysroot=rust" "$target_dir=target"; do
      flags="$flags$sep--remap-path-prefix=$mapping"
    done
    export CARGO_ENCODED_RUSTFLAGS="$flags"
    cargo build --locked --offline --release --target "$target" -p scb-engine
    export SCB_ENGINE_DLL="$target_dir/$target/release/scb_engine.dll"
    cargo build --locked --offline --release --target "$target" -p securecrt-bridge --bin securecrt-session
    export SCB_SESSION_EXE="$target_dir/$target/release/securecrt-session.exe"
    cargo build --locked --offline --release --target "$target" -p securecrt-bridge --bin securecrt-bridge --bin securecrt-diagnose
    if [ "$1" = package ]; then
      version=$(sed -n 's/^version = "\([^"]*\)"/\1/p' Cargo.toml)
      mkdir -p dist
      makensis -V3 -INPUTCHARSET UTF8 "-DVERSION=$version" \
        "-DPAYLOAD=$target_dir/$target/release/securecrt-bridge.exe" \
        "-DOUTPUT=$PWD/dist" installer/setup.nsi
      (cd dist && sha256sum "SecureCRTBridge-$version-Setup.exe" > "SHA256-$version.txt")
    fi
    ;;
  *) echo 'Usage: ./build-linux.sh test|release|package' >&2; exit 2 ;;
esac
