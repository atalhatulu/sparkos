#!/usr/bin/env bash
# Reproducibly build SparkOS Ring-3 SDK example ELFs, verify ELF layout, and
# stage them into fixtures/ for kernel regression tests.
set -euo pipefail

REPO_ROOT="$(cd "$(dirname "${BASH_SOURCE[0]}")/.." && pwd)"
LINKER_SCRIPT="$REPO_ROOT/sdk/linker/app.ld"
FIXTURES_DIR="$REPO_ROOT/fixtures"
TARGET_BASE="${SDK_TARGET_BASE:-/tmp/sparkos_sdk_apps}"
MAX_SIZE_BYTES=65536

build_and_verify() {
    local example="$1"
    local out_name="$2"
    local manifest="$REPO_ROOT/sdk/examples/$example/Cargo.toml"
    local target_dir="$TARGET_BASE/$example"
    local built_elf="$target_dir/x86_64-unknown-none/release/$example"
    local dest_elf="$FIXTURES_DIR/$out_name"

    echo "==> Building sdk/examples/$example -> $out_name"
    CARGO_PROFILE_RELEASE_OPT_LEVEL=s \
    CARGO_PROFILE_RELEASE_PANIC=abort \
    CARGO_PROFILE_RELEASE_LTO=true \
    CARGO_PROFILE_RELEASE_STRIP=symbols \
    cargo rustc \
        --manifest-path "$manifest" \
        --release \
        --target x86_64-unknown-none \
        --target-dir "$target_dir" \
        -- -C relocation-model=static -C "link-arg=-T$LINKER_SCRIPT"

    if [ ! -f "$built_elf" ]; then
        echo "ERROR: expected ELF not found at $built_elf" >&2
        exit 1
    fi

    readelf -h -l "$built_elf" >/dev/null
    if ! readelf -h "$built_elf" | grep -Eq 'Entry point address:[[:space:]]*0x40000000'; then
        echo "ERROR: $built_elf entry point is not 0x40000000" >&2
        readelf -h "$built_elf" >&2
        exit 1
    fi
    if readelf -l "$built_elf" | grep -Eq '(^|[[:space:]])RWE([[:space:]]|$)'; then
        echo "ERROR: $built_elf contains an RWX (RWE) PT_LOAD segment" >&2
        readelf -l "$built_elf" >&2
        exit 1
    fi

    local size_bytes
    size_bytes="$(wc -c < "$built_elf")"
    if [ "$size_bytes" -ge "$MAX_SIZE_BYTES" ]; then
        echo "ERROR: $built_elf size ($size_bytes bytes) >= $MAX_SIZE_BYTES bytes" >&2
        exit 1
    fi

    cp "$built_elf" "$dest_elf"
    echo "==> OK: $dest_elf ($size_bytes bytes, entry 0x40000000, zero RWE)"
}

build_and_verify "hello" "sdk_hello.elf"
build_and_verify "echo" "sdk_echo.elf"
build_and_verify "cat" "sdk_cat.elf"
build_and_verify "ls" "sdk_ls.elf"
build_and_verify "terminal" "sdk_terminal.elf"
build_and_verify "ipc_fs_slice" "sdk_ipc_fs_slice.elf"
build_and_verify "ipc_echo_server" "sdk_ipc_server.elf"
build_and_verify "ipc_echo_client" "sdk_ipc_client.elf"
