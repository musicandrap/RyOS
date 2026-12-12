#!/bin/bash
set -euo pipefail

if [ "$#" -ne 4 ]; then
    echo "usage: $0 WORKLOAD SMP SOURCE_IMAGE OUTPUT_ROOT" >&2
    exit 2
fi

WORKLOAD="$1"
SMP="$2"
SOURCE_IMAGE="$3"
OUTPUT_ROOT="$4"
case "$WORKLOAD" in
    calibration|p0:functional-small|p0:mount-tmpfs|p0:cyclictest|p0:hackbench|p0:iozone|p0:fio|p0:fsx|\
    p0:stress-batch|p0:stress-cpu|p0:stress-fork|p0:stress-futex|p0:stress-pipe|p0:stress-vm|\
    p0:network|p0:network-regression|p0:cagent-pipeline-probe|p0:cagent-output-diagnostic|p0:core-small-batch|p0:p1-tools-ltp-batch|p0:p1-focused-tools-ltp-batch|p0:p1-debug-regression|p0:p1-ptrace-debug|p0:functional-glibc|p0:functional-musl|p0:functional-both|p0:functional-lua-runtime-glibc|\
    p0:cyclic-single-glibc|p0:benchmark-gap-glibc|p0:benchmark-all-glibc|p0:benchmark-all-musl|p0:benchmark-all-both|p0:rv8-remaining-suite|p0:ext4-final-regression|p0:lmbench-null-probe|p0:lmbench-read-timeout-probe|p0:lmbench-both|p0:unixbench-both|p0:libctest-musl|p0:ltp-core|\
    p0:lmbench-shell-env|p0:unixbench-shell-probe|p0:tools|p0:ltp-*|p0:netperf-tcp-crr-debug|p0:legacy-*-glibc|p0:legacy-*-musl|\
    p1:all|p1:cagent|p1:tg-xtask-446|p1:tg-xtask-help|p1:tg-xtask-runtime-smoke|p1:arceos-hello-qemu|p1:buildstorm|\
    p2:git|p2:network|p2:remaining|p2:fix-regression|p2:oracle-regression|p2:identity-regression|p2:failure-diagnostic|p2:wget-diagnostic|p2:all|p2:git-network-regression) ;;
    *) echo "unsupported workload: $WORKLOAD" >&2; exit 2 ;;
esac
case "$SMP" in
    ''|*[!0-9]*) echo "SMP must be an integer" >&2; exit 2 ;;
esac
test "$SMP" -ge 1
test "$SMP" -le 16

SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/../../.." && pwd)"
DOCKER_IMAGE="${RYOS_DOCKER_IMAGE:-zhouzhouyi/os-contest:20260510}"
QEMU_MEMORY=8G
CAP_SECONDS="${P0_CAP_SECONDS:-21600}"
SAMPLE_SECONDS="${P0_SAMPLE_SECONDS:-15}"
REPORT_SECONDS=300
FIELD_TRACE="${OBS_FIELD_TRACE:-0}"
case "$FIELD_TRACE" in 0|1) ;; *) echo "OBS_FIELD_TRACE must be 0 or 1" >&2; exit 2 ;; esac
LIFECYCLE_DIAG="${OBS_LIFECYCLE_DIAG:-0}"
case "$LIFECYCLE_DIAG" in 0|1) ;; *) echo "OBS_LIFECYCLE_DIAG must be 0 or 1" >&2; exit 2 ;; esac
CAGENT_DIAG="${OBS_CAGENT_DIAG:-0}"
case "$CAGENT_DIAG" in 0|1) ;; *) echo "OBS_CAGENT_DIAG must be 0 or 1" >&2; exit 2 ;; esac
PLUGIN_MODE="${OBS_PLUGIN_MODE:-full}"
case "$PLUGIN_MODE" in
    full|overview|none) ;;
    *) echo "OBS_PLUGIN_MODE must be full, overview, or none" >&2; exit 2 ;;
esac
WATCH_ADDR="${OBS_WATCH_ADDR:-0}"
if ! printf '%s' "$WATCH_ADDR" | grep -Eq '^(0|0x[0-9a-fA-F]+)$'; then
    echo "OBS_WATCH_ADDR must be 0 or a hexadecimal address" >&2
    exit 2
fi
WATCH_PC="${OBS_WATCH_PC:-0}"
if ! printf '%s' "$WATCH_PC" | grep -Eq '^(0|0x[0-9a-fA-F]+)$'; then
    echo "OBS_WATCH_PC must be 0 or a hexadecimal address" >&2
    exit 2
fi
WORKLOAD_ID="$(printf '%s' "$WORKLOAD" | tr ':/' '--')"
RUN_ID="${OBS_RUN_ID:-rv${SMP}-${WORKLOAD_ID}-$(date +%Y%m%d-%H%M%S)}"
mkdir -p "$OUTPUT_ROOT"
OUTPUT_ROOT="$(cd "$OUTPUT_ROOT" && pwd)"
OUT="$OUTPUT_ROOT/$RUN_ID"
CONTAINER="ryos-$RUN_ID"
RUN_IMAGE="$OUT/ryos-complete-rv64-run.img"
KERNEL="$OUT/kernel-rv"
ELF="$OUT/os-rv.elf"
PLUGIN_DIR="$OUT/plugin"
PROBE="$SCRIPT_DIR/guest-category-run.sh"

if [ -e "$OUT" ]; then
    echo "refusing to reuse run directory: $OUT" >&2
    exit 1
fi
test -s "$SOURCE_IMAGE"
test -s "$PROBE"
docker image inspect "$DOCKER_IMAGE" >/dev/null
if docker inspect "$CONTAINER" >/dev/null 2>&1; then
    echo "container already exists: $CONTAINER" >&2
    exit 1
fi
mkdir "$OUT"

clone_or_copy() {
    local source="$1" destination="$2"
    if cp -c -- "$source" "$destination" 2>/dev/null; then
        return 0
    fi
    if cp --reflink=auto --sparse=always -- "$source" "$destination" 2>/dev/null; then
        return 0
    fi
    cp -- "$source" "$destination"
}

sha256_file() {
    shasum -a 256 "$1" | awk '{print $1}'
}

file_size() {
    stat -f '%z' "$1"
}

container_running() {
    [ "$(docker inspect "$CONTAINER" --format '{{.State.Running}}' 2>/dev/null || echo false)" = true ]
}

stop_container() {
    if container_running; then
        docker kill --signal=INT "$CONTAINER" >/dev/null 2>&1 || true
        for _ in 1 2 3 4 5 6 7 8 9 10; do
            container_running || break
            sleep 1
        done
    fi
    if container_running; then
        docker kill "$CONTAINER" >/dev/null 2>&1 || true
    fi
}

cleanup() {
    local status=$?
    trap - EXIT
    if docker inspect "$CONTAINER" >/dev/null 2>&1; then
        docker logs "$CONTAINER" > "$OUT/qemu.snapshot.log" 2>&1 || true
        stop_container
        docker logs "$CONTAINER" > "$OUT/qemu.log" 2>&1 || true
        docker inspect "$CONTAINER" > "$OUT/container-final.json" 2>&1 || true
        docker rm "$CONTAINER" >/dev/null 2>&1 || true
    fi
    date '+%Y-%m-%dT%H:%M:%S%z' > "$OUT/end.time"
    exit "$status"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

clone_or_copy "$SOURCE_IMAGE" "$RUN_IMAGE"
test "$(stat -f '%i' "$SOURCE_IMAGE")" != "$(stat -f '%i' "$RUN_IMAGE")"
bash "$SCRIPT_DIR/build-rv64-plugins.sh" "$PLUGIN_DIR"

date '+%Y-%m-%dT%H:%M:%S%z' > "$OUT/build-start.time"
docker run --rm --platform linux/amd64 \
    -v "$REPO_ROOT:/workspace" -w /workspace "$DOCKER_IMAGE" \
    sh -eu -c "
        export CAGENTDIAG=$CAGENT_DIAG
        make setup
        make -f Makefile.sub kernel-bin ARCH=riscv64 SMP=$SMP \\
            FIELD_PROBE=1 FIELD_TRACE=$FIELD_TRACE LIFECYCLEDIAG=$LIFECYCLE_DIAG PROBE_FILE=/workspace/${PROBE#"$REPO_ROOT/"} \\
            PROBE_ARG=$WORKLOAD
    " > "$OUT/kernel-build.log" 2>&1
date '+%Y-%m-%dT%H:%M:%S%z' > "$OUT/build-end.time"
cp "$REPO_ROOT/target/riscv64gc-unknown-none-elf/release/os.bin" "$KERNEL"
cp "$REPO_ROOT/target/riscv64gc-unknown-none-elf/release/os" "$ELF"
test -s "$KERNEL"
test -s "$ELF"

docker run --rm --platform linux/amd64 \
    -v "$OUT:/workspace" "$DOCKER_IMAGE" sh -eu -c '
    riscv64-linux-gnu-nm -n /workspace/os-rv.elf > /workspace/plugin-symbols.all
    riscv64-linux-gnu-nm -n -C /workspace/os-rv.elf > /workspace/plugin-symbols.demangled
    grep -E " (__trap_from_user|__trap_from_kernel|__restore|memcpy|memset|memmove)$" \
        /workspace/plugin-symbols.all > /workspace/plugin-symbols.txt
'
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

if [ -n "${OBS_SOURCE_SHA256:-}" ]; then
    printf '%s' "$OBS_SOURCE_SHA256" | grep -Eq '^[0-9a-fA-F]{64}$'
    SOURCE_SHA="$OBS_SOURCE_SHA256"
    test "$(file_size "$SOURCE_IMAGE")" = "$(file_size "$RUN_IMAGE")"
    RUN_SHA="$SOURCE_SHA"
else
    SOURCE_SHA="$(sha256_file "$SOURCE_IMAGE")"
    RUN_SHA="$(sha256_file "$RUN_IMAGE")"
    test "$SOURCE_SHA" = "$RUN_SHA"
fi
START="$(date +%s)"
date '+%Y-%m-%dT%H:%M:%S%z' > "$OUT/start.time"
git -C "$REPO_ROOT" rev-parse HEAD > "$OUT/git-head.txt"
git -C "$REPO_ROOT" status --short > "$OUT/git-status.txt"
git -C "$REPO_ROOT" diff -- . ':(exclude)target' > "$OUT/git-diff.patch"
{
    echo "run_id=$RUN_ID"
    echo "workload=$WORKLOAD"
    echo "arch=riscv64"
    echo "smp=$SMP"
    echo "field_trace=$FIELD_TRACE"
    echo "cagent_diag=$CAGENT_DIAG"
    echo "lifecycle_diag=$LIFECYCLE_DIAG"
    echo "plugin_mode=$PLUGIN_MODE"
    echo "watch_address=$WATCH_ADDR"
    echo "watch_pc=$WATCH_PC"
    echo "memory=$QEMU_MEMORY"
    echo "source_image=$SOURCE_IMAGE"
    echo "source_image_sha256=$SOURCE_SHA"
    echo "run_image_sha256_before=$RUN_SHA"
    echo "kernel_sha256=$(sha256_file "$KERNEL")"
    echo "elf_sha256=$(sha256_file "$ELF")"
    echo "docker_image=$DOCKER_IMAGE"
    echo "docker_image_id=$(docker image inspect "$DOCKER_IMAGE" --format '{{.Id}}')"
    echo "plugin_symbols=tu:$TU tr:$TR tk:$TK memcpy:$CPY memset:$SET memmove:$MOV"
    echo "cap_seconds=$CAP_SECONDS"
    echo "sample_seconds=$SAMPLE_SECONDS"
    echo "report_seconds=$REPORT_SECONDS"
    echo "qemu=qemu-system-riscv64 -machine virt -kernel /run/kernel-rv -m 8G -nographic -smp $SMP -bios default plugin_mode=$PLUGIN_MODE -drive file=/run/ryos-complete-rv64-run.img,if=none,format=raw,id=x0 -device virtio-blk-device,drive=x0,bus=virtio-mmio-bus.0 -no-reboot -device virtio-net-device,netdev=net0 -netdev user,id=net0,hostfwd=tcp::5555-:5555,hostfwd=udp::5555-:5555 -rtc base=utc"
} > "$OUT/run.meta"
shasum -a 256 "$KERNEL" "$ELF" "$PLUGIN_DIR"/*.so "$PROBE" > "$OUT/SHA256SUMS"

QEMU_PLUGIN_ARGS=()
case "$PLUGIN_MODE" in
    full)
        QEMU_PLUGIN_ARGS=(
            -plugin "/plugin/rv64_overview.so,tu=$TU,tk=$TK,cpy=$CPY,set=$SET,mov=$MOV"
            -plugin "/plugin/rv64_syscall_cost.so,tu=$TU,tr=$TR,watch=$WATCH_ADDR,watchpc=$WATCH_PC"
            -d plugin
        )
        ;;
    overview)
        QEMU_PLUGIN_ARGS=(
            -plugin "/plugin/rv64_overview.so,tu=$TU,tk=$TK,cpy=$CPY,set=$SET,mov=$MOV"
            -d plugin
        )
        ;;
    none) ;;
esac

printf 'epoch\telapsed_s\tstage\tpass\tfail\tskip\tcpu\tmemory\tmemory_pct\trunning\tpanic\n' > "$OUT/resources.tsv"
if [ "$PLUGIN_MODE" = none ]; then
    # macOS still ships Bash 3.2, where expanding an empty array under
    # `set -u` raises "unbound variable".  Keep the no-plugin launch truly
    # argument-free instead of passing an empty pseudo-argument to QEMU.
    docker run -d --name "$CONTAINER" --platform linux/amd64 \
        -v "$OUT:/run" -v "$PLUGIN_DIR:/plugin:ro" -w /run "$DOCKER_IMAGE" \
        qemu-system-riscv64 -machine virt -kernel /run/kernel-rv \
        -m "$QEMU_MEMORY" -nographic -smp "$SMP" -bios default \
        -drive file=/run/ryos-complete-rv64-run.img,if=none,format=raw,id=x0 \
        -device virtio-blk-device,drive=x0,bus=virtio-mmio-bus.0 -no-reboot \
        -device virtio-net-device,netdev=net0 \
        -netdev user,id=net0,hostfwd=tcp::5555-:5555,hostfwd=udp::5555-:5555 \
        -rtc base=utc > "$OUT/container-id.txt"
else
    docker run -d --name "$CONTAINER" --platform linux/amd64 \
        -v "$OUT:/run" -v "$PLUGIN_DIR:/plugin:ro" -w /run "$DOCKER_IMAGE" \
        qemu-system-riscv64 -machine virt -kernel /run/kernel-rv \
        -m "$QEMU_MEMORY" -nographic -smp "$SMP" -bios default \
        "${QEMU_PLUGIN_ARGS[@]}" \
        -drive file=/run/ryos-complete-rv64-run.img,if=none,format=raw,id=x0 \
        -device virtio-blk-device,drive=x0,bus=virtio-mmio-bus.0 -no-reboot \
        -device virtio-net-device,netdev=net0 \
        -netdev user,id=net0,hostfwd=tcp::5555-:5555,hostfwd=udp::5555-:5555 \
        -rtc base=utc > "$OUT/container-id.txt"
fi

NEXT_REPORT=0
RESULT=running
while true; do
    NOW="$(date +%s)"
    ELAPSED=$((NOW - START))
    RUNNING="$(docker inspect "$CONTAINER" --format '{{.State.Running}}' 2>/dev/null || echo false)"
    TAIL="$(docker logs --tail 4000 "$CONTAINER" 2>&1 || true)"
    PASS="$(grep -acE '^\[(RYOS-(TEST|CASE|LIBCTEST)|CASE|LTP|TOOLS) PASS\]' <<<"$TAIL" || true)"
    FAIL="$(grep -acE '^\[(RYOS-(TEST|CASE|LIBCTEST)|CASE|LTP|TOOLS) FAIL\]|^\[(RYOS-(TEST|LIBCTEST)|P1) ERROR\]|^\[LTP MISSING\]' <<<"$TAIL" || true)"
    SKIP="$(grep -acE '^\[(CASE|LTP) SKIP\]' <<<"$TAIL" || true)"
    LATEST_TG_PROGRESS="$(grep -aoE '[0-9]+/446' <<<"$TAIL" | tail -1 || true)"
    LATEST_CARGO_PROGRESS="$(grep -aoE '[0-9]+/[0-9]+:' <<<"$TAIL" | tail -1 | tr -d ':' || true)"
    if grep -aq '^\[RYOS-OBS END\]' <<<"$TAIL"; then
        STAGE=ended
    elif grep -aq '^\[ARCEOS-QEMU COMMAND\]' <<<"$TAIL" && \
         ! grep -aq '^\[ARCEOS-QEMU RESULT\]' <<<"$TAIL"; then
        STAGE=nested-qemu-fresh-artifact
    elif grep -aq '^BUILDSTORM_BEGIN mode=multi$' <<<"$TAIL" && \
         ! grep -aq '^BUILDSTORM_COMPILE mode=multi ' <<<"$TAIL"; then
        if [ -n "$LATEST_CARGO_PROGRESS" ]; then
            STAGE="arceos-$LATEST_CARGO_PROGRESS"
        else
            STAGE=arceos-build
        fi
    elif [ -n "$LATEST_TG_PROGRESS" ] && \
         ! grep -aq '^TG_XTASK_446_OK ' <<<"$TAIL"; then
        STAGE="tg-xtask-$LATEST_TG_PROGRESS"
    elif grep -aqE '^\[(RYOS-(TEST|CASE|LIBCTEST)|CASE|LTP) BEGIN\]' <<<"$TAIL"; then
        STAGE="$(grep -aE '^\[(RYOS-(TEST|CASE|LIBCTEST)|CASE|LTP) BEGIN\]' <<<"$TAIL" | tail -1 | sed -E 's/^\[(RYOS-(TEST|CASE|LIBCTEST)|CASE|LTP) BEGIN\][[:space:]]*//' | tr '[:space:]' '_')"
    elif grep -aq '^\[RYOS-OBS BEGIN\]' <<<"$TAIL"; then
        STAGE=check
    else
        STAGE=boot
    fi
    PANIC=0
    if grep -aiqE 'Panicked at|kernel panic|deadlock detected|recursive.*fault|CINPHAL.*failure: true' <<<"$TAIL"; then
        PANIC=1
        RESULT=panic
    fi
    STATS="$(docker stats --no-stream --format '{{.CPUPerc}}\t{{.MemUsage}}\t{{.MemPerc}}' "$CONTAINER" 2>/dev/null || printf '%s\t%s\t%s' NA NA NA)"
    CPU="$(cut -f1 <<<"$STATS")"
    MEMORY="$(cut -f2 <<<"$STATS")"
    MEMORY_PCT="$(cut -f3 <<<"$STATS")"
    printf '%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\n' \
        "$NOW" "$ELAPSED" "$STAGE" "$PASS" "$FAIL" "$SKIP" "$CPU" "$MEMORY" "$MEMORY_PCT" "$RUNNING" "$PANIC" \
        >> "$OUT/resources.tsv"
    if [ "$ELAPSED" -ge "$NEXT_REPORT" ]; then
        printf '[OBS-MONITOR] arch=rv64 smp=%s workload=%s elapsed_s=%s stage=%s pass=%s fail=%s skip=%s cpu=%s memory=%s panic=%s running=%s\n' \
            "$SMP" "$WORKLOAD" "$ELAPSED" "$STAGE" "$PASS" "$FAIL" "$SKIP" "$CPU" "$MEMORY" "$PANIC" "$RUNNING"
        NEXT_REPORT=$((NEXT_REPORT + REPORT_SECONDS))
    fi
    if [ "$PANIC" -eq 1 ]; then
        break
    fi
    if [ "$RUNNING" != true ]; then
        RESULT=exited
        break
    fi
    if [ "$ELAPSED" -ge "$CAP_SECONDS" ]; then
        RESULT=timeout
        break
    fi
    sleep "$SAMPLE_SECONDS"
done

docker logs "$CONTAINER" > "$OUT/qemu.snapshot.log" 2>&1 || true
if container_running; then
    stop_container
fi
docker logs "$CONTAINER" > "$OUT/qemu.log" 2>&1 || true
docker inspect "$CONTAINER" > "$OUT/container-final.json" 2>&1 || true
EXIT_CODE="$(docker inspect "$CONTAINER" --format '{{.State.ExitCode}}' 2>/dev/null || echo 255)"

BEGIN_COUNT="$(grep -ac '^\[RYOS-OBS BEGIN\]' "$OUT/qemu.log" || true)"
END_COUNT="$(grep -ac '^\[RYOS-OBS END\]' "$OUT/qemu.log" || true)"
CASE_FAIL_COUNT="$(grep -acE '^\[(RYOS-(TEST|CASE|LIBCTEST)|CASE|LTP|TOOLS) FAIL\]|^\[(RYOS-(TEST|LIBCTEST)|P1) ERROR\]|^\[LTP MISSING\]' "$OUT/qemu.log" || true)"
OVERVIEW_WINDOW="$(grep -a '^OBS_WINDOW ' "$OUT/qemu.log" | tail -1 || true)"
COST_WINDOW="$(grep -a '^OBS_COST_WINDOW ' "$OUT/qemu.log" | tail -1 || true)"
PAIRING="$(grep -a '^SYSCALL_PAIRING ' "$OUT/qemu.log" | tail -1 || true)"
{
    echo "result=$RESULT"
    echo "container_exit_code=$EXIT_CODE"
    echo "plugin_mode=$PLUGIN_MODE"
    echo "begin_count=$BEGIN_COUNT"
    echo "end_count=$END_COUNT"
    echo "case_fail_count=$CASE_FAIL_COUNT"
    echo "overview_window=$OVERVIEW_WINDOW"
    echo "cost_window=$COST_WINDOW"
    echo "pairing=$PAIRING"
} > "$OUT/result.meta"

test "$BEGIN_COUNT" -eq 1
test "$END_COUNT" -eq 1
case "$PLUGIN_MODE" in
    full)
        # 先生成完整符号化分析，再裁决功能和总账。失败轮同样是根因证据，不能因
        # shell 的 set -e 在首个断言处退出而丢失热点、syscall 和内存原语归因。
        python3 "$SCRIPT_DIR/analyze-rv64-p0.py" \
            "$OUT/qemu.log" "$OUT/plugin-symbols.demangled" "$OUT/analysis"
        grep -q 'begin=1 end=1 read_failures=0 .*active=0' <<<"$OVERVIEW_WINDOW"
        grep -q 'begin=1 end=1 read_failures=0 active=0' <<<"$COST_WINDOW"
        grep -q 'pending=[0-9][0-9]* replaced=0 .*result_read_failures=0' <<<"$PAIRING"
        ENTER="$(sed -n 's/.* enter=\([0-9][0-9]*\).*/\1/p' <<<"$PAIRING")"
        EXITED="$(sed -n 's/.* exit=\([0-9][0-9]*\).*/\1/p' <<<"$PAIRING")"
        NORETURN="$(sed -n 's/.* noreturn=\([0-9][0-9]*\).*/\1/p' <<<"$PAIRING")"
        PENDING="$(sed -n 's/.* pending=\([0-9][0-9]*\).*/\1/p' <<<"$PAIRING")"
        test -n "$ENTER"
        test -n "$PENDING"
        # A process may exit_group while sibling threads are blocked in futex/epoll;
        # those syscalls correctly have no userspace return.  Preserve and print them
        # as pending, while requiring the complete entry ledger to remain balanced.
        test "$ENTER" -eq $((EXITED + NORETURN + PENDING))
        ;;
    overview)
        python3 "$SCRIPT_DIR/analyze-rv64-p0.py" --overview-only \
            "$OUT/qemu.log" "$OUT/plugin-symbols.demangled" "$OUT/analysis"
        grep -q 'begin=1 end=1 read_failures=0 .*active=0' <<<"$OVERVIEW_WINDOW"
        test -z "$COST_WINDOW"
        test -z "$PAIRING"
        ;;
    none)
        test -z "$OVERVIEW_WINDOW"
        test -z "$COST_WINDOW"
        test -z "$PAIRING"
        ;;
esac
grep -q "^\[RYOS-OBS END\] id=$WORKLOAD .* rc=0$" "$OUT/qemu.log"
test "$CASE_FAIL_COUNT" -eq 0
echo "OBS_RUN_OK workload=$WORKLOAD out=$OUT"
