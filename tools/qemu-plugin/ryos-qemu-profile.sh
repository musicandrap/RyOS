#!/bin/bash
set -euo pipefail

ROOT="$(cd "$(dirname "$0")" && pwd)"
INTERNAL="$ROOT/internal"
ACTION=""
ARCH=all
PROFILE=summary
STAGE=phase2
IMAGE=""
SOURCE_IMAGE=""
ARTIFACTS=""
OUTPUT=""
LOG_FILE=""
ELF=""
SYMBOLS=""
BASELINE=""
CANDIDATE=""
MEMORY=""
SMP=""
RUN_ID_VALUE=""
LOG_ROOT_VALUE=""
FAULT_AROUND=op5
CANDIDATE_ID=""
ALLOW_WARM_KERNEL_MISMATCH=0
DRY_RUN=0

usage() {
    cat <<'USAGE'
Usage:
  ryos-qemu-profile.sh check [--arch all|rv64|loongarch64]
  ryos-qemu-profile.sh build --arch ARCH --output DIR [--artifacts DIR]
                       [--profile PROFILE] [--fault-around MODE]
  ryos-qemu-profile.sh prepare-warm --arch loongarch64 --image PUBLIC.img.gz
                       --artifacts DIR [--log-root DIR] [--run-id ID]
  ryos-qemu-profile.sh run --arch ARCH --stage phase2 --image WARM.img
                       --artifacts DIR [--source-image PUBLIC.img.gz]
                       [--profile PROFILE] [--memory SIZE] [--smp N]
                       [--log-root DIR] [--run-id ID]
  ryos-qemu-profile.sh analyze --arch loongarch64 --log LOG --elf ELF
                       --output DIR [--symbols FILE]
  ryos-qemu-profile.sh compare --arch loongarch64 --baseline DIR
                       --candidate DIR

Profiles:
  quiet          no plugin; final wall-clock/control run (RV runner)
  perfdiag       kernel probes, no QEMU plugin (RV runner)
  summary        per-vCPU, trap/syscall, TLB and total instruction ledger
  hotspot        summary plus translated-block/function hot list
  syscall-cost   trap-to-return syscall cost (RV)
  lifecycle      trap entry/restore and architecture exception accounting
  instructions   exact instruction classes; higher measurement overhead (LA)
  full           every metric supported by the selected architecture

Common options:
  --dry-run      print the resolved operation without starting Docker/QEMU
  --memory SIZE  QEMU memory, for example 16G or 36G
  --smp N        number of QEMU vCPUs; plugin implementations support 1..16

The launcher never changes the public source image or the read-only warm master.
Every run receives a new output directory and a cloned writable disk.
USAGE
}

normalize_arch() {
    case "$1" in
        rv|riscv|riscv64|rv64) echo rv64 ;;
        la|loongarch|loongarch64) echo loongarch64 ;;
        all) echo all ;;
        *) echo "unsupported architecture: $1" >&2; exit 2 ;;
    esac
}

need_value() {
    if [ "$#" -lt 2 ] || [ -z "$2" ]; then
        echo "missing value for $1" >&2
        exit 2
    fi
}

if [ "$#" -eq 0 ]; then
    usage
    exit 2
fi
if [ "$1" = -h ] || [ "$1" = --help ]; then
    usage
    exit 0
fi
ACTION="$1"
shift

while [ "$#" -gt 0 ]; do
    case "$1" in
        --arch) need_value "$@"; ARCH=$(normalize_arch "$2"); shift 2 ;;
        --profile) need_value "$@"; PROFILE="$2"; shift 2 ;;
        --stage) need_value "$@"; STAGE="$2"; shift 2 ;;
        --image) need_value "$@"; IMAGE="$2"; shift 2 ;;
        --source-image) need_value "$@"; SOURCE_IMAGE="$2"; shift 2 ;;
        --artifacts) need_value "$@"; ARTIFACTS="$2"; shift 2 ;;
        --output) need_value "$@"; OUTPUT="$2"; shift 2 ;;
        --log) need_value "$@"; LOG_FILE="$2"; shift 2 ;;
        --elf) need_value "$@"; ELF="$2"; shift 2 ;;
        --symbols) need_value "$@"; SYMBOLS="$2"; shift 2 ;;
        --baseline) need_value "$@"; BASELINE="$2"; shift 2 ;;
        --candidate) need_value "$@"; CANDIDATE="$2"; shift 2 ;;
        --memory) need_value "$@"; MEMORY="$2"; shift 2 ;;
        --smp) need_value "$@"; SMP="$2"; shift 2 ;;
        --run-id) need_value "$@"; RUN_ID_VALUE="$2"; shift 2 ;;
        --log-root) need_value "$@"; LOG_ROOT_VALUE="$2"; shift 2 ;;
        --fault-around) need_value "$@"; FAULT_AROUND="$2"; shift 2 ;;
        --candidate-id) need_value "$@"; CANDIDATE_ID="$2"; shift 2 ;;
        --allow-warm-kernel-mismatch) ALLOW_WARM_KERNEL_MISMATCH=1; shift ;;
        --dry-run) DRY_RUN=1; shift ;;
        -h|--help) usage; exit 0 ;;
        *) echo "unknown option: $1" >&2; usage >&2; exit 2 ;;
    esac
done

require_file() {
    test -s "$1" || { echo "missing file: $1" >&2; exit 1; }
}

require_dir() {
    test -d "$1" || { echo "missing directory: $1" >&2; exit 1; }
}

static_check() {
    local script
    for script in "$ROOT/ryos-qemu-profile.sh" "$INTERNAL"/*.sh; do
        bash -n "$script"
    done
    python3 - "$INTERNAL/analyze-loongarch64.py" \
        "$INTERNAL/compare-loongarch64.py" <<'PY'
import ast
import pathlib
import sys
for name in sys.argv[1:]:
    ast.parse(pathlib.Path(name).read_text(encoding="utf-8"), filename=name)
PY
    for source in "$ROOT"/plugins/*.c; do
        require_file "$source"
    done
    echo "QEMU_PROFILE_STATIC_CHECK_OK arch=$ARCH"
}

[ -z "$MEMORY" ] || export QEMU_MEMORY="$MEMORY"
[ -z "$SMP" ] || export QEMU_SMP="$SMP"
[ -z "$RUN_ID_VALUE" ] || export RUN_ID="$RUN_ID_VALUE"
[ -z "$LOG_ROOT_VALUE" ] || export RYOS_LOG_ROOT="$LOG_ROOT_VALUE"

case "$ACTION" in
    check)
        static_check
        ;;
    build)
        test "$ARCH" != all || { echo "build requires --arch" >&2; exit 2; }
        test -n "$OUTPUT" || { echo "build requires --output" >&2; exit 2; }
        if [ "$DRY_RUN" -eq 1 ]; then
            echo "action=build arch=$ARCH profile=$PROFILE output=$OUTPUT artifacts=${ARTIFACTS:-none}"
            exit 0
        fi
        if [ "$ARCH" = rv64 ]; then
            bash "$INTERNAL/build-rv64-plugins.sh" "$OUTPUT"
        else
            require_dir "$ARTIFACTS"
            QEMU_PROFILE="$PROFILE" bash "$INTERNAL/build-loongarch64-plugin.sh" \
                "$OUTPUT" "$ARTIFACTS" "$ROOT/plugins/loongarch64_profiler.c" \
                "$FAULT_AROUND"
        fi
        ;;
    prepare-warm)
        test "$ARCH" = loongarch64 || {
            echo "the preserved clean-room warm producer is currently certified for loongarch64 only" >&2
            exit 2
        }
        if [ "$DRY_RUN" -eq 1 ]; then
            echo "action=prepare-warm arch=$ARCH image=$IMAGE artifacts=$ARTIFACTS"
            exit 0
        fi
        require_file "$IMAGE"
        require_dir "$ARTIFACTS"
        bash "$INTERNAL/prepare-loongarch64-warm.sh" \
            "$IMAGE" "$ARTIFACTS"
        ;;
    run)
        test "$ARCH" != all || { echo "run requires --arch" >&2; exit 2; }
        test "$STAGE" = phase2 || {
            echo "the canonical measured runner currently supports --stage phase2" >&2
            exit 2
        }
        if [ "$ARCH" = rv64 ]; then
            case "$PROFILE" in
                quiet|perfdiag|summary|hotspot|syscall-cost|lifecycle|full) ;;
                *) echo "unsupported RV profile: $PROFILE" >&2; exit 2 ;;
            esac
        else
            case "$PROFILE" in
                summary|hotspot|lifecycle|instructions|full) ;;
                *) echo "unsupported LoongArch profile: $PROFILE" >&2; exit 2 ;;
            esac
        fi
        if [ "$DRY_RUN" -eq 1 ]; then
            echo "action=run arch=$ARCH stage=$STAGE profile=$PROFILE image=$IMAGE artifacts=$ARTIFACTS memory=${MEMORY:-default} smp=${SMP:-default}"
            exit 0
        fi
        require_file "$IMAGE"
        require_dir "$ARTIFACTS"
        if [ "$ARCH" = rv64 ]; then
            case "$PROFILE" in
                quiet|perfdiag) RV_MODE="$PROFILE" ;;
                *) RV_MODE=plugin ;;
            esac
            RV_PLUGIN_PROFILE="$PROFILE" bash "$INTERNAL/run-rv64-phase2.sh" \
                "$RV_MODE" "$IMAGE" "$ARTIFACTS"
        else
            require_file "$SOURCE_IMAGE"
            QEMU_PROFILE="$PROFILE" LA_SOURCE_IMAGE="$SOURCE_IMAGE" \
            FAULT_AROUND_EXPECT="$FAULT_AROUND" \
            ALLOW_WARM_KERNEL_MISMATCH="$ALLOW_WARM_KERNEL_MISMATCH" \
            AB_CANDIDATE_ID="$CANDIDATE_ID" \
            bash "$INTERNAL/run-loongarch64-phase2.sh" \
                "$IMAGE" "$ARTIFACTS"
        fi
        ;;
    analyze)
        test "$ARCH" = loongarch64 || {
            echo "RV analysis is emitted by its runner; standalone analyze is for loongarch64" >&2
            exit 2
        }
        test -n "$OUTPUT" || { echo "analyze requires --output" >&2; exit 2; }
        if [ "$DRY_RUN" -eq 1 ]; then
            echo "action=analyze arch=$ARCH log=$LOG_FILE elf=$ELF output=$OUTPUT symbols=${SYMBOLS:-auto}"
            exit 0
        fi
        require_file "$LOG_FILE"
        require_file "$ELF"
        if [ -n "$SYMBOLS" ]; then
            require_file "$SYMBOLS"
            python3 "$INTERNAL/analyze-loongarch64.py" \
                "$LOG_FILE" "$ELF" "$OUTPUT" "$SYMBOLS"
        else
            python3 "$INTERNAL/analyze-loongarch64.py" \
                "$LOG_FILE" "$ELF" "$OUTPUT"
        fi
        ;;
    compare)
        test "$ARCH" = loongarch64 || {
            echo "the strict directory comparator currently supports loongarch64" >&2
            exit 2
        }
        if [ "$DRY_RUN" -eq 1 ]; then
            echo "action=compare arch=$ARCH baseline=$BASELINE candidate=$CANDIDATE"
            exit 0
        fi
        require_dir "$BASELINE"
        require_dir "$CANDIDATE"
        python3 "$INTERNAL/compare-loongarch64.py" "$BASELINE" "$CANDIDATE"
        ;;
    *)
        echo "unknown action: $ACTION" >&2
        usage >&2
        exit 2
        ;;
esac
