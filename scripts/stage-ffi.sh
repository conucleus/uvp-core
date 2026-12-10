#!/usr/bin/env sh
# Single-source release FFI build and atomic staging script for uvp-core consumers.
# Builds uvp-ffi in release mode only, keeps target/release immutable for concurrent
# consumers, and atomically replaces each target artifact via same-dir temp + rename.
set -eu

if [ "$#" -lt 1 ]; then
	echo "usage: $0 <staging-dir>" >&2
	exit 1
fi

SCRIPT_DIR=$(CDPATH= cd -- "$(dirname -- "$0")" && pwd)
UVP_CORE_DIR=$(CDPATH= cd -- "$SCRIPT_DIR/.." && pwd)
DEST_DIR="$1"

cargo build --release --manifest-path "$UVP_CORE_DIR/Cargo.toml" -p uvp-ffi

mkdir -p "$DEST_DIR/include" "$DEST_DIR/lib"
header_src="$UVP_CORE_DIR/crates/uvp-ffi/include/uvp_core.h"
header_dest="$DEST_DIR/include/uvp_core.h"
if ! cmp -s "$header_src" "$header_dest" 2>/dev/null; then
	header_tmp="$DEST_DIR/include/.uvp_core.h.tmp.$$"
	cp "$header_src" "$header_tmp"
	mv -f "$header_tmp" "$header_dest"
fi

copied=0
os_name=$(uname -s)
for ext in so dylib dll a; do
	src="$UVP_CORE_DIR/target/release/libuvp_ffi.$ext"
	if [ ! -f "$src" ]; then
		continue
	fi
	dest="$DEST_DIR/lib/libuvp_ffi.$ext"
	tmp="$DEST_DIR/lib/.libuvp_ffi.$ext.tmp.$$"
	cp "$src" "$tmp"
	if [ "$os_name" = "Darwin" ] && [ "$ext" = "dylib" ]; then
		install_name_tool -id "@rpath/libuvp_ffi.dylib" "$tmp"
		codesign -f -s - "$tmp"
	fi
	if cmp -s "$tmp" "$dest" 2>/dev/null; then
		rm -f "$tmp"
	else
		mv -f "$tmp" "$dest"
	fi
	copied=$((copied + 1))
done

if [ "$copied" -eq 0 ]; then
	echo "stage-ffi: no release library artifacts under $UVP_CORE_DIR/target/release" >&2
	exit 1
fi

ABS_DEST=$(CDPATH= cd -- "$DEST_DIR" && pwd)
if [ "$os_name" = "Darwin" ]; then
	dylib_ext="dylib"
	rpath_flag="-Wl,-rpath,$ABS_DEST/lib"
	sha_cmd="shasum -a 256"
else
	dylib_ext="so"
	rpath_flag="-Wl,-rpath,$ABS_DEST/lib"
	sha_cmd="sha256sum"
fi

dylib_path="$ABS_DEST/lib/libuvp_ffi.$dylib_ext"
if [ ! -f "$dylib_path" ]; then
	echo "stage-ffi: expected dylib not found at $dylib_path" >&2
	exit 1
fi
dylib_sha256=$($sha_cmd "$dylib_path" | awk '{print $1}')
if [ -z "$dylib_sha256" ]; then
	echo "stage-ffi: failed to compute sha256 for $dylib_path" >&2
	exit 1
fi
core_version=$(sed -n 's/^version = "\([^"]*\)"/\1/p' "$UVP_CORE_DIR/Cargo.toml" | head -n 1)

env_tmp="$ABS_DEST/.ffi.env.tmp.$$"
cat > "$env_tmp" <<EOF
UVP_CORE_VERSION="$core_version"
UVP_CORE_DYLIB_SHA256="$dylib_sha256"
UVP_CORE_DYLIB_PATH="$dylib_path"
CGO_CFLAGS="-I$ABS_DEST/include"
CGO_LDFLAGS="-L$ABS_DEST/lib -luvp_ffi $rpath_flag"
EOF
if cmp -s "$env_tmp" "$ABS_DEST/ffi.env" 2>/dev/null; then
	rm -f "$env_tmp"
else
	mv -f "$env_tmp" "$ABS_DEST/ffi.env"
fi
