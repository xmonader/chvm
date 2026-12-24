#!/bin/bash
#
# package-release.sh - Build the release tarball and its checksum
#
# Usage: bash scripts/package-release.sh [output-dir]     (default: dist)
#
# Produces chvm-<version>-x86_64-linux-musl.tar.gz and SHA256SUMS.
#

set -euo pipefail

cd "$(dirname "${BASH_SOURCE[0]}")/.."

OUT_DIR="${1:-dist}"
TARGET=x86_64-unknown-linux-musl
BIN_DIR="${CARGO_TARGET_DIR:-target}/${TARGET}/release"

VERSION="$(cargo metadata --locked --no-deps --format-version 1 \
    | jq -er '.packages[] | select(.name == "chvm-cli") | .version')"
NAME="chvm-${VERSION}-x86_64-linux-musl"

# Keep the builder's directories out of the panic messages in the binaries.
SYSROOT="$(rustc --print sysroot)"
export RUSTFLAGS="${RUSTFLAGS:-} --remap-path-prefix=${CARGO_HOME:-$HOME/.cargo}=/cargo --remap-path-prefix=${SYSROOT}=/rust --remap-path-prefix=${PWD}=/chvm"
cargo build --workspace --release --locked --target "$TARGET"

mkdir -p "$OUT_DIR"
STAGE="$(mktemp -d "$OUT_DIR/.stage.XXXXXX")"
trap 'rm -rf "$STAGE"' EXIT

mkdir -p "$STAGE/$NAME/completions"
install -m 0755 "$BIN_DIR/chvm" "$BIN_DIR/chvm-init" "$STAGE/$NAME/"
install -m 0644 LICENSE README.md "$STAGE/$NAME/"
# The scripts call back into `chvm` under the name it was started with.
declare -A COMPLETIONS=([bash]=chvm.bash [zsh]=_chvm [fish]=chvm.fish)
for shell in "${!COMPLETIONS[@]}"; do
    PATH="$STAGE/$NAME:$PATH" COMPLETE="$shell" chvm \
        > "$STAGE/$NAME/completions/${COMPLETIONS[$shell]}"
done

# Same inputs, same tarball: fixed order, owner and timestamps.
tar -C "$STAGE" --sort=name --mode=u+rw,go=rX --owner=0 --group=0 --numeric-owner \
    --mtime="@$(git log -1 --format=%ct)" -cf - "$NAME" | gzip -9n > "$OUT_DIR/$NAME.tar.gz"
(cd "$OUT_DIR" && sha256sum "$NAME.tar.gz" > SHA256SUMS)

echo "$OUT_DIR/$NAME.tar.gz"
