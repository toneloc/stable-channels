#!/bin/bash
# Builds sc-force-close for the Android app: libsc_force_close.so for the ABIs ldk-node-android
# ships, into android/app/src/main/jniLibs, and its Kotlin bindings. Both are generated, not
# committed; run this before building the app.
#
# Needs Rust and the Android NDK (ANDROID_NDK_ROOT or ANDROID_NDK_HOME, otherwise the newest NDK of
# the Android SDK).
set -euo pipefail

cd "$(dirname "$0")/../.."
APP=android/app/src/main
TARGET_DIR="${CARGO_TARGET_DIR:-target}"

# The library reads the channel data that the app's ldk-node writes, so it must use the same LDK.
python3 mobile/force-close/check-ldk.py android
[ "${1:-}" = "--check-ldk" ] && exit 0

SDK="${ANDROID_HOME:-$HOME/Library/Android/sdk}"
NDK="${ANDROID_NDK_ROOT:-${ANDROID_NDK_HOME:-$(ls -d "$SDK"/ndk/* | sort -V | tail -1)}}"
case "$OSTYPE" in
    darwin*) HOST=darwin-x86_64 HOST_LIB=dylib ;;
    *) HOST=linux-x86_64 HOST_LIB=so ;;
esac
CLANG_DIR="$NDK/toolchains/llvm/prebuilt/$HOST/bin"

# Small, and 16 KB page aligned as Play requires, like ldk-node-android.
export CARGO_PROFILE_RELEASE_OPT_LEVEL=z
export CARGO_PROFILE_RELEASE_LTO=true
export CARGO_PROFILE_RELEASE_CODEGEN_UNITS=1
# Also applies to host proc-macro dylibs; keep them loadable on macOS 27.
export CARGO_PROFILE_RELEASE_STRIP=none

ANDROID_NDK_ROOT="$NDK" python3 mobile/stan/prepare.py android
rustup target add aarch64-linux-android armv7-linux-androideabi x86_64-linux-android
for abi_target in \
    arm64-v8a:aarch64-linux-android:aarch64-linux-android26-clang \
    armeabi-v7a:armv7-linux-androideabi:armv7a-linux-androideabi26-clang \
    x86_64:x86_64-linux-android:x86_64-linux-android26-clang; do
    IFS=: read -r abi target clang <<<"$abi_target"
    target_var=$(echo "$target" | tr 'a-z-' 'A-Z_')
    env "STAN_LLAMA_LIB_DIR=$PWD/target/stan/$target/lib" "CARGO_TARGET_${target_var}_LINKER=$CLANG_DIR/$clang" \
        "CARGO_TARGET_${target_var}_RUSTFLAGS=-C link-args=-Wl,-z,max-page-size=16384,-z,common-page-size=16384" \
        "CC_${target//-/_}=$CLANG_DIR/$clang" \
        "AR_${target//-/_}=$CLANG_DIR/llvm-ar" \
        cargo build -p sc-force-close --release --target "$target" --locked
    mkdir -p "$APP/jniLibs/$abi"
    # Keep the original with symbols for debugging. The NDK embeds DWARF
    # even in release CMake archives, so strip only the copy shipped to users.
    "$CLANG_DIR/llvm-strip" --strip-unneeded -o "$APP/jniLibs/$abi/libsc_force_close.so" \
        "$TARGET_DIR/$target/release/libsc_force_close.so"
done

# The bindings come from a host build, which keeps the metadata the release builds strip.
cargo build -p sc-force-close --locked
cargo run -p sc-force-close --features bindgen --bin uniffi-bindgen --locked -- generate \
    --library "$TARGET_DIR/debug/libsc_force_close.$HOST_LIB" --language kotlin --no-format \
    --out-dir "$APP/java"
