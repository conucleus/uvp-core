#!/usr/bin/env sh
# Package uvp-core release tarballs for versioned consumption without git submodules.
# Usage:
#   scripts/package-release.sh <target> <out-dir> [--with-node] [--with-wasm] [--with-fixtures]
# Example targets: darwin-arm64, linux-x86_64-gnu, linux-x86_64-musl
set -eu

if [ "$#" -lt 2 ]; then
	echo "usage: $0 <target> <out-dir> [--with-node] [--with-wasm] [--with-fixtures]" >&2
	exit 1
fi

TARGET="$1"
OUT_DIR="$2"
shift 2

WITH_NODE=0
WITH_WASM=0
WITH_FIXTURES=0
while [ "$#" -gt 0 ]; do
	case "$1" in
		--with-node) WITH_NODE=1 ;;
		--with-wasm) WITH_WASM=1 ;;
		--with-fixtures) WITH_FIXTURES=1 ;;
		*)
			echo "unknown option: $1" >&2
			exit 1
			;;
	esac
	shift
done

SCRIPT_DIR=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
UVP_CORE_DIR=$(CDPATH= cd -- "$SCRIPT_DIR/.." && pwd)
mkdir -p "$OUT_DIR"
ABS_OUT=$(CDPATH= cd -- "$OUT_DIR" && pwd)

WORK_DIR=$(mktemp -d "${TMPDIR:-/tmp}/uvp-core-pkg.XXXXXX")
trap 'rm -rf "$WORK_DIR"' EXIT

reject_degraded_fingerprint() {
	artifact="$1"
	if [ -f "$artifact" ] && grep -aq "no-git-" "$artifact"; then
		echo "package-release: refusing to package $artifact with degraded no-git-* fingerprint (set UVP_FFI_GIT_REV)" >&2
		exit 1
	fi
}

# 1. Build & package FFI (libuvp_ffi + uvp_core.h + uvp-mc)
FFI_STAGE="$WORK_DIR/ffi"
"$SCRIPT_DIR/stage-ffi.sh" "$FFI_STAGE"
for dylib in "$FFI_STAGE/lib"/libuvp_ffi.so "$FFI_STAGE/lib"/libuvp_ffi.dylib; do
	reject_degraded_fingerprint "$dylib"
done
cargo build --release --manifest-path "$UVP_CORE_DIR/Cargo.toml" -p uvp-mc
mkdir -p "$FFI_STAGE/bin"
cp "$UVP_CORE_DIR/target/release/uvp-mc" "$FFI_STAGE/bin/uvp-mc"
chmod +x "$FFI_STAGE/bin/uvp-mc"

# Extract portable metadata (no machine-specific absolute paths in tarball)
. "$FFI_STAGE/ffi.env"
printf '%s\n' "$UVP_CORE_VERSION" > "$FFI_STAGE/VERSION"
printf '%s\n' "$UVP_CORE_DYLIB_SHA256" > "$FFI_STAGE/DYLIB_SHA256"
rm -f "$FFI_STAGE/ffi.env"

tar -C "$FFI_STAGE" -czf "$ABS_OUT/uvp-ffi-$TARGET.tar.gz" include lib bin VERSION DYLIB_SHA256
echo "packaged $ABS_OUT/uvp-ffi-$TARGET.tar.gz"

# 2. Optional Node native package
if [ "$WITH_NODE" -eq 1 ]; then
	(cd "$UVP_CORE_DIR/crates/uvp-node" && node ./scripts/build-native.mjs --release)
	NODE_STAGE="$WORK_DIR/node"
	mkdir -p "$NODE_STAGE"
	cp \
		"$UVP_CORE_DIR/crates/uvp-node/package.json" \
		"$UVP_CORE_DIR/crates/uvp-node/index.js" \
		"$UVP_CORE_DIR/crates/uvp-node/index.cjs" \
		"$UVP_CORE_DIR/crates/uvp-node/index.d.ts" \
		"$UVP_CORE_DIR/crates/uvp-node/uvp_node.node" \
		"$NODE_STAGE/"
	reject_degraded_fingerprint "$NODE_STAGE/uvp_node.node"
	tar -C "$NODE_STAGE" -czf "$ABS_OUT/uvp-node-$TARGET.tar.gz" .
	echo "packaged $ABS_OUT/uvp-node-$TARGET.tar.gz"
fi

# 3. Optional WASM package
if [ "$WITH_WASM" -eq 1 ]; then
	WASM_STAGE="$WORK_DIR/wasm"
	mkdir -p "$WASM_STAGE"
	wasm-pack build "$UVP_CORE_DIR/crates/uvp-wasm" --target web --out-dir "$WASM_STAGE"
	reject_degraded_fingerprint "$WASM_STAGE/uvp_wasm_bg.wasm"
	rm -f "$WASM_STAGE/.gitignore" "$WASM_STAGE/package.json" "$WASM_STAGE/README.md"
	tar -C "$WASM_STAGE" -czf "$ABS_OUT/uvp-wasm.tar.gz" .
	echo "packaged $ABS_OUT/uvp-wasm.tar.gz"
fi

# 4. Optional fixtures & protocol bundle
if [ "$WITH_FIXTURES" -eq 1 ]; then
	tar -C "$UVP_CORE_DIR" -czf "$ABS_OUT/uvp-core-fixtures.tar.gz" fixtures protocol
	echo "packaged $ABS_OUT/uvp-core-fixtures.tar.gz"
fi
