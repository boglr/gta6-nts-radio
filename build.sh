#!/usr/bin/env bash
# Build nts_radio.asi (Windows x64 DLL) from Linux via MinGW.
# Usage: ./build.sh [crate_dir] [out_dir]
# Proven 2026-12-18 on Ubuntu 24.04 with rustc 1.97.0, gcc-mingw-w64-x86-64 13.2.0-6ubuntu1+26.1.
set -euo pipefail

CRATE_DIR="${1:-$(cd "$(dirname "$0")" && pwd)}"
OUT_DIR="${2:-$CRATE_DIR/dist}"
TARGET=x86_64-pc-windows-gnu
CRATE_NAME="$(grep -m1 '^name' "$CRATE_DIR/Cargo.toml" | sed -E 's/.*"(.*)".*/\1/')"
DLL_NAME="${CRATE_NAME//-/_}.dll"      # cargo turns dashes into underscores
ASI_NAME="${ASI_NAME:-nts_radio.asi}"

# 1. Toolchain (idempotent)
if ! command -v rustup >/dev/null; then
  curl --proto '=https' --tlsv1.2 -sSf https://sh.rustup.rs | sh -s -- -y --profile minimal
  # shellcheck disable=SC1091
  . "$HOME/.cargo/env"
fi
rustup target add "$TARGET"
if ! command -v x86_64-w64-mingw32-gcc >/dev/null; then
  sudo apt-get update -qq
  sudo DEBIAN_FRONTEND=noninteractive apt-get install -y -qq gcc-mingw-w64-x86-64 binutils-mingw-w64-x86-64
fi

# 2. Linker config (only if the crate does not ship one)
mkdir -p "$CRATE_DIR/.cargo"
if [ ! -f "$CRATE_DIR/.cargo/config.toml" ]; then
  cat > "$CRATE_DIR/.cargo/config.toml" <<'EOF'
[target.x86_64-pc-windows-gnu]
linker = "x86_64-w64-mingw32-gcc"
ar = "x86_64-w64-mingw32-ar"
EOF
fi

# 3. Build
( cd "$CRATE_DIR" && cargo build --release --target "$TARGET" )

# 4. Rename + verify
mkdir -p "$OUT_DIR"
cp "$CRATE_DIR/target/$TARGET/release/$DLL_NAME" "$OUT_DIR/$ASI_NAME"
file "$OUT_DIR/$ASI_NAME" | grep 'PE32+ executable (DLL)' >/dev/null || { echo "not a PE32+ DLL"; exit 1; }
# capture once: grep -q + pipefail would turn objdump's SIGPIPE into a failure
PE_INFO="$(x86_64-w64-mingw32-objdump -p "$OUT_DIR/$ASI_NAME")"
grep 'ViceHookOnLoad' <<<"$PE_INFO" >/dev/null || { echo "ViceHookOnLoad export missing"; exit 1; }
if grep -E 'DLL Name: lib(gcc|stdc\+\+|winpthread)' <<<"$PE_INFO" >/dev/null; then
  echo "ERROR: binary imports a MinGW runtime DLL (would need shipping next to the game)"; exit 1
fi
ls -l "$OUT_DIR/$ASI_NAME"
sha256sum "$OUT_DIR/$ASI_NAME"
echo "Exports:"; sed -n '/Ordinal\/Name Pointer/,/^$/p' <<<"$PE_INFO"
echo "Imports:"; grep 'DLL Name' <<<"$PE_INFO"
