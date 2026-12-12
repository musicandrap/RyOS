#!/bin/bash
set -euo pipefail

if [ "$#" -ne 3 ]; then
    echo "usage: $0 {quiet|perfdiag|plugin} MASTER_IMAGE ARTIFACT_DIR" >&2
    exit 2
fi

MODE="$1"
MASTER="$2"
ARTIFACTS="$3"
case "$MODE" in
    quiet|plugin)
        KERNEL_SOURCE="$ARTIFACTS/kernel-rv-quiet"
        ELF_SOURCE="$ARTIFACTS/os-rv-quiet.elf"
        ;;
    perfdiag)
        KERNEL_SOURCE="$ARTIFACTS/kernel-rv-perfdiag"
        ELF_SOURCE="$ARTIFACTS/os-rv-perfdiag.elf"
        ;;
    *)
        echo "unknown mode: $MODE" >&2
        exit 2
        ;;
esac

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/../../.." && pwd)"
DOCKER_IMAGE="${RYOS_DOCKER_IMAGE:-zhouzhouyi/os-contest:20260510}"
RV_PLUGIN_PROFILE="${RV_PLUGIN_PROFILE:-full}"
QEMU_MEMORY="${QEMU_MEMORY:-16G}"
QEMU_SMP="${QEMU_SMP:-8}"
RUN_ID="${RUN_ID:-rv-phase2-$MODE-$(date +%Y%m%d-%H%M%S)}"
LOG_ROOT="${RYOS_LOG_ROOT:-$REPO_ROOT/reproduce-output}"
mkdir -p "$LOG_ROOT"
LOG_ROOT="$(cd "$LOG_ROOT" && pwd)"
OUT="$LOG_ROOT/$RUN_ID"
CONTAINER="ryos-$RUN_ID"
IMAGE="$OUT/sdcard-rv-phase2.img"
KERNEL="$OUT/kernel-rv"
ELF="$OUT/os-rv.elf"
CAP_SECONDS=10800
REPORT_SECONDS=300
PLUGIN_BUILD="$OUT/plugin"
PLUGIN_OVERVIEW="$PLUGIN_BUILD/rv64_overview.so"
PLUGIN_SYSCALL_COST="$PLUGIN_BUILD/rv64_syscall_cost.so"

if [ "$MODE" = plugin ]; then
    case "$RV_PLUGIN_PROFILE" in
        summary|hotspot|lifecycle|syscall-cost|full) ;;
        *)
            echo "RV_PLUGIN_PROFILE must be summary, hotspot, lifecycle, syscall-cost, or full" >&2
            exit 2
            ;;
    esac
else
    RV_PLUGIN_PROFILE=off
fi
case "$QEMU_SMP" in
    ''|*[!0-9]*) echo "QEMU_SMP must be an integer" >&2; exit 2 ;;
esac
test "$QEMU_SMP" -ge 1
test "$QEMU_SMP" -le 16
case "$QEMU_MEMORY" in
    *[!0-9GgMmKk]*) echo "QEMU_MEMORY must be a QEMU size such as 16G" >&2; exit 2 ;;
esac
if [ -e "$OUT" ]; then
    echo "refusing to reuse run directory: $OUT" >&2
    exit 1
fi
mkdir "$OUT"

clone_or_copy() {
    local source="$1"
    local destination="$2"
    if cp --reflink=auto --sparse=always -- "$source" "$destination" 2>/dev/null; then
        return 0
    fi
    if cp -c -- "$source" "$destination" 2>/dev/null; then
        return 0
    fi
    cp -- "$source" "$destination"
}

stop_container() {
    if [ "$(docker inspect "$CONTAINER" --format '{{.State.Running}}' 2>/dev/null || echo false)" = true ]; then
        docker kill --signal=INT "$CONTAINER" >/dev/null 2>&1 || true
        for _ in 1 2 3 4 5 6 7 8 9 10; do
            [ "$(docker inspect "$CONTAINER" --format '{{.State.Running}}' 2>/dev/null || echo false)" != true ] && break
            sleep 1
        done
    fi
    if [ "$(docker inspect "$CONTAINER" --format '{{.State.Running}}' 2>/dev/null || echo false)" = true ]; then
        docker kill "$CONTAINER" >/dev/null 2>&1 || true
    fi
}

cleanup() {
    local status=$?
    if docker inspect "$CONTAINER" >/dev/null 2>&1; then
        # Keep a pre-stop snapshot for diagnosing a stuck QEMU, then stop it
        # gracefully so QEMU plugin atexit callbacks can emit their counters.
        docker logs "$CONTAINER" > "$OUT/qemu.snapshot.log" 2>&1 || true
        stop_container
        docker logs "$CONTAINER" > "$OUT/qemu.log" 2>&1 || true
        docker inspect "$CONTAINER" > "$OUT/container-final.json" 2>&1 || true
        docker rm "$CONTAINER" >/dev/null 2>&1 || true
    fi
    rm -f "$IMAGE"
    date '+%Y-%m-%dT%H:%M:%S%z' > "$OUT/end.time"
    exit "$status"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

test -s "$MASTER"
test -x "$KERNEL_SOURCE"
test -s "$ELF_SOURCE"
docker image inspect "$DOCKER_IMAGE" >/dev/null
if docker inspect "$CONTAINER" >/dev/null 2>&1; then
    echo "container already exists: $CONTAINER" >&2
    exit 1
fi
if [ "$MODE" = plugin ]; then
    bash "$SCRIPT_DIR/build-rv64-plugins.sh" "$PLUGIN_BUILD"
    test -s "$PLUGIN_OVERVIEW"
    test -s "$PLUGIN_SYSCALL_COST"
fi

cp "$KERNEL_SOURCE" "$KERNEL"
cp "$ELF_SOURCE" "$ELF"
clone_or_copy "$MASTER" "$IMAGE"

# The warm preparation boot writes Cargo outputs through the guest filesystem,
# after which debugfs may reject RyOS' ext4 bitmap checksum.  Reopening it with
# fsck would destroy precisely the cached inode state being measured.  Audit
# the immutable master by its preparation manifest and smoke proof instead.
WARM_META="$(dirname "$MASTER")/warm.meta"
test -s "$WARM_META"
grep -qx 'smoke_tg_xtask_running=1' "$WARM_META"
grep -qx 'smoke_host_rebuild_lines=0' "$WARM_META"
EXPECTED_MASTER_SHA=$(sed -n 's/^master_sha256=//p' "$WARM_META")
test -n "$EXPECTED_MASTER_SHA"
ACTUAL_MASTER_SHA=$(shasum -a 256 "$MASTER" | awk '{print $1}')
test "$ACTUAL_MASTER_SHA" = "$EXPECTED_MASTER_SHA"
cp "$WARM_META" "$OUT/warm.meta"

TU=
TR=
TK=
CPY=
SET=
MOV=
if [ "$MODE" = plugin ]; then
    docker run --rm --platform linux/amd64 \
        -v "$OUT:/workspace:ro" "$DOCKER_IMAGE" sh -eu -c \
        "riscv64-linux-gnu-nm -n /workspace/os-rv.elf | grep -E ' (__trap_from_user|__trap_from_kernel|__restore|memcpy|memset|memmove)$'" \
        > "$OUT/plugin-symbols.txt"
    symbol_addr() {
        local symbol="$1"
        awk -v symbol="$symbol" '$3 == symbol {value=$1} END {print value}' "$OUT/plugin-symbols.txt"
    }
    TU="0x$(symbol_addr __trap_from_user)"
    TR="0x$(symbol_addr __restore)"
    TK="0x$(symbol_addr __trap_from_kernel)"
    CPY="0x$(symbol_addr memcpy)"
    SET="0x$(symbol_addr memset)"
    MOV="0x$(symbol_addr memmove)"
    for value in "$TU" "$TR" "$TK" "$CPY" "$SET" "$MOV"; do
        [ "$value" != 0x ]
    done
fi

START=$(date +%s)
date '+%Y-%m-%dT%H:%M:%S%z' > "$OUT/start.time"
{
    echo "run_id=$RUN_ID"
    echo "mode=$MODE"
    echo "master=$MASTER"
    echo "master_sha256=$(shasum -a 256 "$MASTER" | awk '{print $1}')"
    echo "kernel_sha256=$(shasum -a 256 "$KERNEL" | awk '{print $1}')"
    echo "elf_sha256=$(shasum -a 256 "$ELF" | awk '{print $1}')"
    echo "diagnostics=$([ "$MODE" = perfdiag ] && echo perfdiag || echo off)"
    echo "plugin=$([ "$MODE" = plugin ] && echo "$RV_PLUGIN_PROFILE" || echo off)"
    echo "plugin_symbols=tu:$TU tr:$TR tk:$TK memcpy:$CPY memset:$SET memmove:$MOV"
    echo "cap_seconds=$CAP_SECONDS"
    echo "report_seconds=$REPORT_SECONDS"
    echo "second_disk=none"
    echo "topology=riscv64 $QEMU_MEMORY $QEMU_SMP-vCPU no-second-disk"
    echo "qemu_command=qemu-system-riscv64 -machine virt -kernel /work/kernel-rv -m $QEMU_MEMORY -nographic -smp $QEMU_SMP -bios default -drive file=/work/sdcard-rv-phase2.img,if=none,format=raw,id=x0 -device virtio-blk-device,drive=x0,bus=virtio-mmio-bus.0 -no-reboot -device virtio-net-device,netdev=net -netdev user,id=net -rtc base=utc"
} > "$OUT/run.meta"
shasum -a 256 "$KERNEL" "$ELF" "$OUT/warm.meta" > "$OUT/SHA256SUMS"

printf 'epoch\telapsed_s\tstage\tcompile_lines\tcpu\tmemory\tmemory_pct\tpanic\n' > "$OUT/resources.tsv"
if [ "$MODE" = plugin ]; then
    PLUGIN_OPTIONS=()
    case "$RV_PLUGIN_PROFILE" in
        summary|hotspot|lifecycle)
            PLUGIN_OPTIONS+=(
                -plugin "/qp/rv64_overview.so,tu=$TU,tk=$TK,cpy=$CPY,set=$SET,mov=$MOV"
            )
            ;;
        syscall-cost)
            PLUGIN_OPTIONS+=(
                -plugin "/qp/rv64_syscall_cost.so,tu=$TU,tr=$TR"
            )
            ;;
        full)
            PLUGIN_OPTIONS+=(
                -plugin "/qp/rv64_overview.so,tu=$TU,tk=$TK,cpy=$CPY,set=$SET,mov=$MOV"
                -plugin "/qp/rv64_syscall_cost.so,tu=$TU,tr=$TR"
            )
            ;;
    esac
    docker run -d --name "$CONTAINER" --platform linux/amd64 \
        -v "$OUT:/work" \
        -v "$PLUGIN_BUILD:/qp:ro" \
        -w /work "$DOCKER_IMAGE" \
        qemu-system-riscv64 -machine virt -kernel /work/kernel-rv \
        -m "$QEMU_MEMORY" -nographic -smp "$QEMU_SMP" -bios default \
        "${PLUGIN_OPTIONS[@]}" -d plugin \
        -drive file=/work/sdcard-rv-phase2.img,if=none,format=raw,id=x0 \
        -device virtio-blk-device,drive=x0,bus=virtio-mmio-bus.0 -no-reboot \
        -device virtio-net-device,netdev=net -netdev user,id=net \
        -rtc base=utc > "$OUT/container-id.txt"
else
    docker run -d --name "$CONTAINER" --platform linux/amd64 \
        -v "$OUT:/work" -w /work "$DOCKER_IMAGE" \
        qemu-system-riscv64 -machine virt -kernel /work/kernel-rv \
        -m "$QEMU_MEMORY" -nographic -smp "$QEMU_SMP" -bios default \
        -drive file=/work/sdcard-rv-phase2.img,if=none,format=raw,id=x0 \
        -device virtio-blk-device,drive=x0,bus=virtio-mmio-bus.0 -no-reboot \
        -device virtio-net-device,netdev=net -netdev user,id=net \
        -rtc base=utc > "$OUT/container-id.txt"
fi

NEXT_REPORT=0
RESULT=running
while true; do
    NOW=$(date +%s)
    ELAPSED=$((NOW - START))
    RUNNING=$(docker inspect "$CONTAINER" --format '{{.State.Running}}' 2>/dev/null || echo false)
    TAIL=$(docker logs --tail 2500 "$CONTAINER" 2>&1 || true)
    PANIC=0
    # Avoid `printf | grep -q` under pipefail: once grep finds a match and
    # closes the pipe, printf may receive SIGPIPE and invert a true probe into
    # a false branch.  A here-string has no producer process and is exact.
    if grep -aiqE 'panicked|kernel panic|deadlock detected|recursive.*fault' <<<"$TAIL"; then
        PANIC=1
        RESULT=panic
    fi
    if grep -aq 'BUILDSTORM_COMPILE' <<<"$TAIL"; then
        STAGE=complete
    elif grep -aq 'PHASE2_DIRECT_EXEC target/debug/tg-xtask' <<<"$TAIL"; then
        STAGE=arceos
    elif grep -aq 'BUILDSTORM_BEGIN' <<<"$TAIL"; then
        STAGE=phase2-start
    else
        STAGE=boot
    fi
    COMPILE_LINES=$(grep -ac 'Compiling ' <<<"$TAIL" || true)
    if (( ELAPSED >= NEXT_REPORT )) || [ "$RUNNING" != true ] || [ "$PANIC" = 1 ]; then
        STATS=$(docker stats --no-stream --format '{{.CPUPerc}}\t{{.MemUsage}}\t{{.MemPerc}}' "$CONTAINER" 2>/dev/null || printf 'stopped\tstopped\tstopped')
        printf '%s\t%s\t%s\t%s\t%s\t%s\n' \
            "$NOW" "$ELAPSED" "$STAGE" "$COMPILE_LINES" "$STATS" "$PANIC" >> "$OUT/resources.tsv"
        docker logs "$CONTAINER" > "$OUT/qemu.snapshot.log" 2>&1 || true
        echo "RV_PHASE2 mode=$MODE elapsed=${ELAPSED}s stage=$STAGE compiling=$COMPILE_LINES stats=$STATS panic=$PANIC"
        NEXT_REPORT=$((ELAPSED + REPORT_SECONDS))
    fi
    [ "$PANIC" = 0 ] || break
    if [ "$RUNNING" != true ]; then
        RESULT=exited
        break
    fi
    if (( ELAPSED >= CAP_SECONDS )); then
        RESULT=cap-reached
        break
    fi
    sleep 10
done

docker logs "$CONTAINER" > "$OUT/qemu.log" 2>&1 || true
EXIT_CODE=$(docker inspect "$CONTAINER" --format '{{.State.ExitCode}}' 2>/dev/null || echo unknown)
if [ "$RESULT" != exited ]; then
    stop_container
    # Plugin summaries are produced by QEMU's exit callbacks, so the final
    # capture must happen after the graceful stop rather than before it.
    docker logs "$CONTAINER" > "$OUT/qemu.log" 2>&1 || true
fi

HOST_REBUILD_LINES=$(awk '
    /BUILDSTORM_BEGIN/{seen=1; next}
    /PHASE2_DIRECT_EXEC target\/debug\/tg-xtask/{exit}
    seen && /Compiling /{count++}
    END{print count+0}
' "$OUT/qemu.log")
BUILD_RESULT=$(grep -a 'BUILDSTORM_COMPILE' "$OUT/qemu.log" | tail -n 1 || true)
{
    echo "end_epoch=$(date +%s)"
    echo "end_iso=$(date '+%Y-%m-%dT%H:%M:%S%z')"
    echo "wall_seconds=$(($(date +%s) - START))"
    echo "result=$RESULT"
    echo "container_exit_code=$EXIT_CODE"
    echo "cagent_skipped=$(grep -ac 'CAGENT_SKIPPED phase2-warm' "$OUT/qemu.log" || true)"
    echo "warm_reuse=$(grep -ac 'PHASE1_WARM_REUSE compiling=0' "$OUT/qemu.log" || true)"
    echo "host_rebuild_lines=$HOST_REBUILD_LINES"
    echo "build_result=$BUILD_RESULT"
} >> "$OUT/run.meta"

if [ "$MODE" = perfdiag ]; then
    grep -a '^\[PX\]' "$OUT/qemu.log" > "$OUT/perfdiag-events.log" || true
fi
if [ "$MODE" = plugin ]; then
    grep -aE '^========== \\[STRUCT\\]|^vcpu|^TOTAL :|^syscall\\(ecall\\)|^时钟中断|^占比:|每次陷入平均|^  nr=|^  [0-9]+\\. pc=|^\\[MEMCPY\\]|^\\[MEMSET\\]|^\\[MEMMOVE\\]|^CBO.ZERO|^===== \\[PER-SYSCALL COST\\]|^syscall 合计内核指令|^缺页  :|^中断  :' \
        "$OUT/qemu.log" > "$OUT/plugin-summary.txt" || true
fi

test "$RESULT" = exited
test "$EXIT_CODE" = 0
test "$HOST_REBUILD_LINES" -eq 0
test "$(grep -ac 'CAGENT_SKIPPED phase2-warm' "$OUT/qemu.log" || true)" -eq 1
test "$(grep -ac 'PHASE1_WARM_REUSE compiling=0' "$OUT/qemu.log" || true)" -eq 1
test "$(grep -ac 'BUILDSTORM_COMPILE mode=multi ok=true' "$OUT/qemu.log" || true)" -eq 1
if [ "$MODE" = plugin ]; then
    case "$RV_PLUGIN_PROFILE" in
        summary|hotspot|lifecycle)
            test "$(grep -ac '^TOTAL :' "$OUT/qemu.log" || true)" -eq 1
            ;;
        syscall-cost)
            test "$(grep -ac '^===== \\[PER-SYSCALL COST\\]' "$OUT/qemu.log" || true)" -eq 1
            ;;
        full)
            test "$(grep -ac '^TOTAL :' "$OUT/qemu.log" || true)" -eq 1
            test "$(grep -ac '^===== \\[PER-SYSCALL COST\\]' "$OUT/qemu.log" || true)" -eq 1
            ;;
    esac
fi
echo "RV_PHASE2_MEASURE_OK mode=$MODE result=$BUILD_RESULT"
