#!/usr/bin/env bash
# Build the Parseable server for the target platform.
# Defaults to VibeSWE/forge (via ./dev with --no-llvm-fallback) on supported
# native hosts (Linux x86_64/aarch64, macOS aarch64), and Cargo/LLVM for
# Windows MSVC, cross-targets, LLVM PGO passes, or PARSEABLE_BUILD_TOOL=cargo.
set -euo pipefail

script_root=$(cd "$(dirname "$0")/.." && pwd)
if [[ -f "$PWD/Cargo.toml" ]]; then
    repo_root="$PWD"
else
    repo_root="$script_root"
fi
export CARGO_TARGET_DIR="${CARGO_TARGET_DIR:-$repo_root/target}"

# Prefer rustup's ~/.cargo/bin if an unconfigured shim precedes it on PATH.
cargo_bin=${CARGO_HOME:-$HOME/.cargo}/bin
if [[ -x "$cargo_bin/rustup" && $(command -v rustc || true) != "$cargo_bin/rustc" ]] \
    && ! rustc --version >/dev/null 2>&1; then
    export PATH="$cargo_bin:$PATH"
fi

host=$(rustc --print host-tuple)
target=${CARGO_BUILD_TARGET:-$host}
cpu=${PARSEABLE_TARGET_CPU:-portable}
case "$target/$cpu" in
    x86_64-unknown-linux-gnu/portable) cpu=x86-64; cflag=-march=x86-64 ;;
    x86_64-unknown-linux-gnu/x86-64-v3) cflag=-march=x86-64-v3 ;;
    # Linux ARMv8.0 uses outlined atomics and selects LSE at runtime.
    aarch64-unknown-linux-gnu/portable) cpu=generic; cflag=-march=armv8-a ;;
    aarch64-unknown-linux-gnu/neoverse-n1) cflag=-mcpu=neoverse-n1 ;;
    aarch64-apple-darwin/portable|aarch64-apple-darwin/apple-m1) cpu=apple-m1; cflag=-mcpu=apple-m1 ;;
    x86_64-unknown-linux-gnu/native|aarch64-unknown-linux-gnu/native|aarch64-apple-darwin/native|x86_64-apple-darwin/native)
        if [[ "$target" != "$host" ]]; then
            echo "PARSEABLE_TARGET_CPU=native requires target ($target) to match host ($host)" >&2
            exit 1
        fi
        cpu=native
        cflag=-march=native
        ;;
    x86_64-pc-windows-msvc/portable) cflag='' ;;
    *) echo "Unsupported release target/CPU: $target/$cpu" >&2; exit 1 ;;
esac

pgo_generate=${PARSEABLE_PGO_GENERATE:-}
pgo_use=${PARSEABLE_PGO_USE:-}
if [[ -n "$pgo_generate" && -n "$pgo_use" ]]; then
    echo "PARSEABLE_PGO_GENERATE and PARSEABLE_PGO_USE are mutually exclusive" >&2
    exit 1
fi
if [[ -n "$pgo_use" && ! -s "$pgo_use" ]]; then
    echo "PARSEABLE_PGO_USE must point to an existing non-empty .profdata file: $pgo_use" >&2
    exit 1
fi

append_rustflag() {
    if [[ -n ${CARGO_ENCODED_RUSTFLAGS+x} ]]; then
        CARGO_ENCODED_RUSTFLAGS+=${CARGO_ENCODED_RUSTFLAGS:+$'\x1f'}
        export CARGO_ENCODED_RUSTFLAGS+="$1"
    else
        export RUSTFLAGS="${RUSTFLAGS:+$RUSTFLAGS }$1"
    fi
}

append_env_flag() {
    local var=$1 flag=$2
    case " ${!var:-} " in
        *" $flag "*) ;;
        *) export "$var=${!var:+${!var} }$flag" ;;
    esac
}

if [[ -n "$cflag" ]]; then
    append_rustflag "-Ctarget-cpu=$cpu"
    for flags in CFLAGS CXXFLAGS; do
        key="${flags}_${target//-/_}"
        append_env_flag "$key" "$cflag"
        if [[ "$target" == "$host" ]]; then
            append_env_flag "$flags" "$cflag"
        fi
    done
fi

resolve_target_linker_driver() {
    local target_upper driver_var driver
    target_upper=$(printf '%s' "$target" | tr '[:lower:]-' '[:upper:]_')
    driver_var="CARGO_TARGET_${target_upper}_LINKER"
    driver=${!driver_var:-}
    if [[ -n "$driver" ]]; then
        printf '%s\n' "$driver"
    elif [[ "$target" == "$host" ]]; then
        printf 'cc\n'
    fi
}

cc_supports_linker() {
    local name=$1
    local driver
    driver=$(resolve_target_linker_driver)
    [[ -n "$driver" ]] || return 1
    command -v "$driver" >/dev/null 2>&1 || return 1
    printf 'int main(void) { return 0; }\n' \
        | "$driver" -fuse-ld="$name" -x c - -o /dev/null >/dev/null 2>&1
}

# Select build tool: default to Forge on supported native hosts (unless LLVM PGO
# flags are explicitly requested).
build_tool=${PARSEABLE_BUILD_TOOL:-}
if [[ -z "$build_tool" ]]; then
    if [[ -n "$pgo_generate" || -n "$pgo_use" || "$target" != "$host" ]]; then
        build_tool=cargo
    else
        case "$host" in
            x86_64-unknown-linux-gnu|aarch64-unknown-linux-gnu|aarch64-apple-darwin)
                build_tool=forge ;;
            *)
                build_tool=cargo ;;
        esac
    fi
fi
case "$build_tool" in
    forge|cargo) ;;
    *) echo "Unsupported PARSEABLE_BUILD_TOOL: $build_tool (expected forge or cargo)" >&2; exit 1 ;;
esac

linker=${PARSEABLE_LINKER:-}
if [[ -z "$linker" && "${PARSEABLE_USE_LLD:-0}" == "1" ]]; then
    linker=lld
elif [[ -z "$linker" && "$target" == *-unknown-linux-gnu ]]; then
    # Default to lld when available on Linux GNU for safe ICF + hot/cold text prefixing.
    if command -v ld.lld >/dev/null 2>&1 && cc_supports_linker lld; then
        linker=lld
    fi
fi

using_lld=0
case "$linker" in
    ''|default) ;;
    mold)
        if ! command -v mold >/dev/null 2>&1; then
            echo "PARSEABLE_LINKER=mold requested, but mold was not found on PATH" >&2
            exit 1
        fi
        if ! cc_supports_linker mold; then
            echo "PARSEABLE_LINKER=mold requested, but the C linker driver rejected -fuse-ld=mold" >&2
            exit 1
        fi
        append_rustflag "-Clink-arg=-fuse-ld=mold"
        ;;
    lld)
        append_rustflag "-Clink-arg=-fuse-ld=lld"
        using_lld=1
        ;;
    auto)
        if [[ "$target" == *-unknown-linux-* ]]; then
            if command -v ld.lld >/dev/null 2>&1 && cc_supports_linker lld; then
                append_rustflag "-Clink-arg=-fuse-ld=lld"
                using_lld=1
            elif command -v mold >/dev/null 2>&1 && cc_supports_linker mold; then
                append_rustflag "-Clink-arg=-fuse-ld=mold"
            fi
        fi
        ;;
    *)
        echo "Unsupported PARSEABLE_LINKER value: $linker (expected mold, lld, auto, or default)" >&2
        exit 1
        ;;
esac

# Linux GNU ELF linker hygiene: section GC, safe ICF, optional RELR, and
# hot/cold .text prefix preservation for smaller RssFile working sets.
if [[ "$target" == *-unknown-linux-gnu ]]; then
    append_rustflag "-Clink-arg=-Wl,--gc-sections"
    if [[ "$using_lld" == "1" ]]; then
        append_rustflag "-Clink-arg=-Wl,--icf=safe"
        append_rustflag "-Clink-arg=-Wl,-z,keep-text-section-prefix"
        if [[ "${PARSEABLE_USE_RELR:-0}" == "1" ]]; then
            append_rustflag "-Clink-arg=-Wl,-z,pack-relative-relocs"
        fi
    fi
fi

if [[ "${PARSEABLE_EMIT_RELOCS:-0}" == "1" ]]; then
    append_rustflag "-Clink-arg=-Wl,--emit-relocs"
fi

if [[ -n "$pgo_generate" ]]; then
    mkdir -p "$pgo_generate"
    append_rustflag "-Cprofile-generate=$pgo_generate"
elif [[ -n "$pgo_use" ]]; then
    append_rustflag "-Cprofile-use=$pgo_use"
    append_rustflag "-Cllvm-args=-pgo-warn-missing-function"
    if [[ "$target" == *-linux-* && "$using_lld" == "1" ]]; then
        append_rustflag "-Clink-arg=-Wl,--call-graph-profile-sort=cdsort"
    fi
fi

profile="${RELEASE_PROFILE:-release-lto}"
if [[ "$build_tool" == "forge" ]]; then
    # Use VibeSWE/forge via ./dev with strict --no-llvm-fallback.
    export PARSEABLE_DEV_TOOL=forge
    exec "$script_root/dev" build --locked --bin parseable --target "$target" --profile "$profile" --no-llvm-fallback "$@"
fi

exec cargo build --locked --bin parseable --target "$target" --profile "$profile" "$@"
