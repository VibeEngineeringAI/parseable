#!/usr/bin/env bash
# Fast local Cargo wrapper: auto-enables sccache (when not conflicting with an
# explicit CARGO_INCREMENTAL=1), mold/lld on Linux when installed (without
# displacing caller RUSTFLAGS/CARGO_BUILD_RUSTFLAGS), and P_BUILD_NO_UI=1 for
# debug/test/check/clippy invocations.
#
# Usage:
#   ./scripts/cargo-fast.sh test --lib <filter>
#   ./scripts/cargo-fast.sh nextest run --lib
#   ./scripts/cargo-fast.sh build
#   eval "$(./scripts/cargo-fast.sh --print-env)"
set -euo pipefail

detect_host_triple() {
    rustc --print host-tuple 2>/dev/null || rustc -vV | awk '/^host:/ { print $2 }'
}

cc_supports_linker() {
    local name=$1
    local driver=${!linker_var:-cc}
    command -v "$driver" >/dev/null 2>&1 || return 1
    printf 'int main(void) { return 0; }\n' \
        | "$driver" -fuse-ld="$name" -x c - -o /dev/null >/dev/null 2>&1
}

host=$(detect_host_triple)
target_key=$(printf '%s' "$host" | tr '[:lower:]-' '[:upper:]_')
rustflags_var="CARGO_TARGET_${target_key}_RUSTFLAGS"
linker_var="CARGO_TARGET_${target_key}_LINKER"

# Prefer sccache when installed and not already overridden by the caller.
# Skip automatic selection if the caller explicitly enabled CARGO_INCREMENTAL
# (sccache rejects CARGO_INCREMENTAL=1 by default).
selected_wrapper=${RUSTC_WRAPPER-}
if [[ -z "${RUSTC_WRAPPER+x}" ]] \
    && [[ -z "${CARGO_INCREMENTAL:-}" || "${CARGO_INCREMENTAL}" == "0" ]] \
    && command -v sccache >/dev/null 2>&1; then
    selected_wrapper=sccache
fi

# On Linux, prefer mold when available; otherwise fall back to lld on targets
# that do not already default to rust-lld (e.g. aarch64-unknown-linux-gnu).
# Never set CARGO_TARGET_<TRIPLE>_RUSTFLAGS when caller build-level or global
# rustflags are present, since target rustflags would displace CARGO_BUILD_RUSTFLAGS
# and be ignored by RUSTFLAGS/CARGO_ENCODED_RUSTFLAGS.
linker_flag=''
if [[ "$host" == *-unknown-linux-* ]] \
    && [[ -z "${RUSTFLAGS:-}" ]] \
    && [[ -z "${CARGO_ENCODED_RUSTFLAGS:-}" ]] \
    && [[ -z "${CARGO_BUILD_RUSTFLAGS:-}" ]]; then
    if command -v mold >/dev/null 2>&1 && cc_supports_linker mold; then
        linker_flag='-C link-arg=-fuse-ld=mold'
    elif [[ "$host" != x86_64-unknown-linux-gnu ]] \
        && command -v ld.lld >/dev/null 2>&1 \
        && cc_supports_linker lld; then
        linker_flag='-C link-arg=-fuse-ld=lld'
    fi
fi

if [[ "${1:-}" == "--print-env" ]]; then
    if [[ -n "$selected_wrapper" ]]; then
        printf 'export RUSTC_WRAPPER=%q\n' "$selected_wrapper"
    fi
    if [[ -n "$linker_flag" ]]; then
        existing=${!rustflags_var:-}
        case " $existing " in
            *"$linker_flag"*) ;;
            *)
                merged="${existing:+$existing }$linker_flag"
                printf 'export %s=%q\n' "$rustflags_var" "$merged"
                ;;
        esac
    fi
    if [[ -z "${NEXT_ASSETS_PATH:-}" && -z "${P_BUILD_NO_UI+x}" ]]; then
        printf 'export P_BUILD_NO_UI=1\n'
    fi
    exit 0
fi

if [[ $# -eq 0 ]]; then
    echo "Usage: $0 [--print-env | <cargo-subcommand> [args...]]" >&2
    exit 2
fi

if [[ -n "$selected_wrapper" ]]; then
    export RUSTC_WRAPPER="$selected_wrapper"
fi

if [[ -n "$linker_flag" ]]; then
    existing=${!rustflags_var:-}
    case " $existing " in
        *"$linker_flag"*) ;;
        *) export "$rustflags_var=${existing:+$existing }$linker_flag" ;;
    esac
fi

# Determine whether the Cargo invocation targets a non-debug profile so we only
# default P_BUILD_NO_UI=1 for debug/test builds (stop at `--`, consume option
# values, and distinguish nextest's `--profile` from Cargo's `--cargo-profile`).
is_non_debug_profile() {
    local subcmd=''
    local i=1
    local argc=$#
    local args=("$@")
    while (( i <= argc )); do
        local arg="${args[$((i - 1))]}"
        if [[ "$arg" == "--" ]]; then
            break
        fi
        if [[ -z "$subcmd" && "$arg" != -* && "$arg" != +* ]]; then
            subcmd="$arg"
            ((i++))
            continue
        fi
        case "$arg" in
            -r|--release)
                return 0
                ;;
            --cargo-profile=*)
                local val="${arg#--cargo-profile=}"
                if [[ "$val" != "dev" && "$val" != "test" ]]; then
                    return 0
                fi
                ;;
            --cargo-profile)
                ((i++))
                if (( i <= argc )); then
                    local val="${args[$((i - 1))]}"
                    if [[ "$val" != "dev" && "$val" != "test" ]]; then
                        return 0
                    fi
                fi
                ;;
            --profile=*)
                if [[ "$subcmd" != "nextest" ]]; then
                    local val="${arg#--profile=}"
                    if [[ "$val" != "dev" && "$val" != "test" ]]; then
                        return 0
                    fi
                fi
                ;;
            --profile)
                ((i++))
                if [[ "$subcmd" != "nextest" ]] && (( i <= argc )); then
                    local val="${args[$((i - 1))]}"
                    if [[ "$val" != "dev" && "$val" != "test" ]]; then
                        return 0
                    fi
                fi
                ;;
        esac
        ((i++))
    done
    return 1
}

if ! is_non_debug_profile "$@" && [[ -z "${NEXT_ASSETS_PATH:-}" && -z "${P_BUILD_NO_UI+x}" ]]; then
    export P_BUILD_NO_UI=1
fi

exec cargo "$@"
