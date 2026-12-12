#!/bin/bash
set -euo pipefail

TOOL_DIR="$(cd "$(dirname "$0")" && pwd)"
# shellcheck source=lib.sh
source "$TOOL_DIR/lib.sh"

ACTION="${1:?usage: run-matrix.sh preflight|run}"
test "$ACTION" = preflight || test "$ACTION" = run || die "usage: run-matrix.sh preflight|run"
validate_cases
record_source_identity
prepare_masters
validate_kernel_assets

ACTIVE_CONTAINER=""
ACTIVE_LOG_PID=""
ACTIVE_RUN_DIR=""
ACTIVE_ARCH=""
ACTIVE_SMP=""
ACTIVE_START_EPOCH=""
INTERRUPT_REASON=""
cleanup_active_run() {
    if [ -n "$ACTIVE_CONTAINER" ] && \
        [ "$(docker inspect "$ACTIVE_CONTAINER" --format '{{.State.Running}}' 2>/dev/null || echo false)" = true ]; then
        docker stop -t 2 "$ACTIVE_CONTAINER" >/dev/null 2>&1 || true
    fi
    if [ -n "$ACTIVE_LOG_PID" ]; then
        wait "$ACTIVE_LOG_PID" 2>/dev/null || true
    fi
    if [ -n "$ACTIVE_RUN_DIR" ] && [ ! -f "$ACTIVE_RUN_DIR/result.env" ]; then
        date -u +%Y-%m-%dT%H:%M:%SZ > "$ACTIVE_RUN_DIR/end.time"
        {
            echo "ARCH=$ACTIVE_ARCH"
            echo "SMP=$ACTIVE_SMP"
            echo "MEMORY=$MEMORY"
            echo "START_EPOCH=$ACTIVE_START_EPOCH"
            echo "END_EPOCH=$(date +%s)"
            echo "VALIDITY=INVALID"
            echo "VALIDITY_REASON=${INTERRUPT_REASON:-controller-exited-before-result}"
        } > "$ACTIVE_RUN_DIR/result.env.tmp"
        mv "$ACTIVE_RUN_DIR/result.env.tmp" "$ACTIVE_RUN_DIR/result.env"
    fi
}
trap cleanup_active_run EXIT
trap 'INTERRUPT_REASON=signal-int; exit 130' INT
trap 'INTERRUPT_REASON=signal-term; exit 143' TERM

update_phase() {
    local log=$1
    if [ "$CURRENT_PHASE" = boot ] && grep -aq '^BUILDSTORM_BEGIN mode=multi$' "$log"; then
        CURRENT_PHASE=phase2
    fi
    if [ "$CURRENT_PHASE" = phase2 ] && tail -c 65536 "$log" | grep -aqE '^BUILDSTORM_(COMPILE|RESULT) '; then
        CURRENT_PHASE=phase2-complete
    fi
}

sample_resources() {
    local container=$1
    local run_dir=$2
    local now_epoch now_iso stats
    stats=$(docker stats --no-stream \
        --format '{{.CPUPerc}}|{{.MemUsage}}|{{.MemPerc}}|{{.BlockIO}}|{{.NetIO}}|{{.PIDs}}' \
        "$container" 2>/dev/null || true)
    test -n "$stats" || return 0
    now_epoch=$(date +%s)
    now_iso=$(date -u +%Y-%m-%dT%H:%M:%SZ)
    update_phase "$run_dir/serial.log"
    printf '%s|%s|%s|%s\n' "$now_epoch" "$now_iso" "$CURRENT_PHASE" "$stats" \
        >> "$run_dir/resources.psv"
}

sample_host_memory() {
    local run_dir=$1
    {
        echo "===== $(date -u +%Y-%m-%dT%H:%M:%SZ) ====="
        uptime
        if command -v vm_stat >/dev/null 2>&1; then
            vm_stat
        else
            cat /proc/meminfo
        fi
    } >> "$run_dir/host-memory.log"
}

max_sample_gap() {
    local path=$1 start_epoch=$2 end_epoch=$3
    awk -F'|' -v start="$start_epoch" -v finish="$end_epoch" '
        BEGIN { previous=start }
        NR > 1 { gap=$1-previous; if (gap>maximum) maximum=gap; previous=$1 }
        END { gap=finish-previous; if (gap>maximum) maximum=gap; print maximum+0 }
    ' "$path"
}

write_result() {
    local arch=$1 smp=$2 run_dir=$3 start_epoch=$4 end_epoch=$5 exit_code=$6
    local validity=VALID reason=complete gap begin_count compile_count ok_compile_count
    local result_count ok_result_count cagent_count
    gap=$(max_sample_gap "$run_dir/resources.psv" "$start_epoch" "$end_epoch")
    begin_count=$(grep -ac '^BUILDSTORM_BEGIN mode=multi$' "$run_dir/serial.log" || true)
    compile_count=$(grep -ac '^BUILDSTORM_COMPILE ' "$run_dir/serial.log" || true)
    ok_compile_count=$(grep -ac '^BUILDSTORM_COMPILE .*ok=true' "$run_dir/serial.log" || true)
    result_count=$(grep -ac '^BUILDSTORM_RESULT ' "$run_dir/serial.log" || true)
    ok_result_count=$(grep -ac '^BUILDSTORM_RESULT .*status=OK .*run=OK' "$run_dir/serial.log" || true)
    cagent_count=$(grep -acE '^testcase cagent .* (success|pass) ' "$run_dir/serial.log" || true)
    if [ "$gap" -gt "$MAX_SAMPLE_GAP_SECONDS" ]; then
        validity=INVALID; reason=host-sleep-or-monitor-gap
    elif [ "$begin_count" -ne 1 ]; then
        validity=INVALID; reason="phase2-begin-count-$begin_count"
    elif [ "$compile_count" -gt 1 ] || [ "$result_count" -gt 1 ]; then
        validity=INVALID; reason="phase2-duplicate-compile-${compile_count}-result-${result_count}"
    elif [ "$ok_compile_count" -ne 1 ] && [ "$ok_result_count" -ne 1 ]; then
        validity=INVALID; reason="phase2-no-success-compile-${ok_compile_count}-result-${ok_result_count}"
    elif [ "$cagent_count" -ne 10 ]; then
        validity=INVALID; reason="cagent-success-count-$cagent_count"
    elif grep -aiqE 'kernel panic|panicked at|deadlock detected|recursive.*fault' "$run_dir/serial.log"; then
        validity=INVALID; reason=kernel-error
    elif [ "$exit_code" -ne 0 ]; then
        validity=INVALID; reason="container-exit-$exit_code"
    fi
    {
        echo "ARCH=$arch"
        echo "SMP=$smp"
        echo "MEMORY=$MEMORY"
        echo "START_EPOCH=$start_epoch"
        echo "END_EPOCH=$end_epoch"
        echo "WALL_SECONDS=$((end_epoch - start_epoch))"
        echo "CONTAINER_EXIT_CODE=$exit_code"
        echo "VALIDITY=$validity"
        echo "VALIDITY_REASON=$reason"
        echo "PHASE2_BEGIN_COUNT=$begin_count"
        echo "PHASE2_COMPILE_COUNT=$compile_count"
        echo "PHASE2_OK_COMPILE_COUNT=$ok_compile_count"
        echo "PHASE2_RESULT_COUNT=$result_count"
        echo "PHASE2_OK_RESULT_COUNT=$ok_result_count"
        echo "CAGENT_SUCCESS_COUNT=$cagent_count"
        echo "PHASE2_COMPILE=$(grep -aE '^BUILDSTORM_COMPILE ' "$run_dir/serial.log" | tail -1 || true)"
        echo "PHASE2_RESULT=$(grep -aE '^BUILDSTORM_RESULT ' "$run_dir/serial.log" | tail -1 || true)"
        echo "PANIC_COUNT=$(grep -aEic 'kernel panic|panicked at|deadlock detected|recursive.*fault' "$run_dir/serial.log" || true)"
        echo "RESOURCE_SAMPLES=$(awk 'END {print NR-1}' "$run_dir/resources.psv")"
        echo "MAX_SAMPLE_GAP_SECONDS=$gap"
        echo "KERNEL_SHA256=$(sha256_file "$run_dir/kernel-${arch}-smp${smp}")"
        echo "MASTER_IMAGE_SHA256=$(master_sha_for_arch "$arch")"
    } > "$run_dir/result.env.tmp"
    mv "$run_dir/result.env.tmp" "$run_dir/result.env"
}

prepare_run_dir() {
    local arch=$1 smp=$2 run_dir=$3
    local master kernel
    master=$(master_for_arch "$arch")
    kernel=$(kernel_for_case "$arch" "$smp")
    test ! -e "$run_dir" || die "run directory already exists: $run_dir"
    mkdir -p "$run_dir"
    fresh_clone "$master" "$run_dir/sdcard.img"
    chmod u+w "$run_dir/sdcard.img"
    cp "$kernel" "$run_dir/kernel-${arch}-smp${smp}"
    chmod a-w "$run_dir/kernel-${arch}-smp${smp}"
    qemu_command_text "$arch" "$smp" > "$run_dir/command.txt"
    {
        echo "REPO_HEAD=$(git -C "$REPO_ROOT" rev-parse HEAD)"
        echo "DOCKER_IMAGE=$DOCKER_IMAGE"
        echo "DOCKER_IMAGE_ID=$(docker image inspect "$DOCKER_IMAGE" --format '{{.Id}}')"
        echo "MASTER_IMAGE_INPUT=$(input_for_arch "$arch")"
        echo "MASTER_IMAGE_SHA256=$(master_sha_for_arch "$arch")"
        echo "KERNEL_SHA256=$(sha256_file "$kernel")"
        echo "MODE=quiet-bare-no-plugin-no-probe"
    } > "$run_dir/provenance.env"
}

preflight_one() {
    local arch=$1 smp=8 run_dir container deadline log_pid
    run_dir="$LOG_ROOT/preflight/$arch"
    container="ryos-core-preflight-${arch}-$$"
    prepare_run_dir "$arch" "$smp" "$run_dir"
    docker rm -f "$container" >/dev/null 2>&1 || true
    start_qemu_container "$arch" "$smp" "$run_dir" "$container"
    ACTIVE_CONTAINER=$container
    ACTIVE_RUN_DIR=$run_dir
    ACTIVE_ARCH=$arch
    ACTIVE_SMP=$smp
    ACTIVE_START_EPOCH=$(date +%s)
    docker logs -f "$container" > "$run_dir/serial.log" 2>&1 &
    log_pid=$!
    ACTIVE_LOG_PID=$log_pid
    deadline=$(( $(date +%s) + 420 ))
    while [ "$(docker inspect "$container" --format '{{.State.Running}}' 2>/dev/null || echo false)" = true ]; do
        if grep -aq '^BUILDSTORM_BEGIN mode=multi$' "$run_dir/serial.log"; then
            echo PREFLIGHT=PASS > "$run_dir/result.env"
            docker stop -t 2 "$container" >/dev/null
            wait "$log_pid" || true
            ACTIVE_CONTAINER=""
            ACTIVE_LOG_PID=""
            ACTIVE_RUN_DIR=""
            return 0
        fi
        if grep -aiqE 'kernel panic|panicked at|deadlock detected|recursive.*fault' "$run_dir/serial.log"; then
            echo PREFLIGHT=FAIL_KERNEL > "$run_dir/result.env"
            docker stop -t 2 "$container" >/dev/null
            wait "$log_pid" || true
            ACTIVE_CONTAINER=""
            ACTIVE_LOG_PID=""
            ACTIVE_RUN_DIR=""
            return 1
        fi
        if [ "$(date +%s)" -ge "$deadline" ]; then
            echo PREFLIGHT=FAIL_TIMEOUT > "$run_dir/result.env"
            docker stop -t 2 "$container" >/dev/null
            wait "$log_pid" || true
            ACTIVE_CONTAINER=""
            ACTIVE_LOG_PID=""
            ACTIVE_RUN_DIR=""
            return 1
        fi
        sleep 2
    done
    wait "$log_pid" || true
    ACTIVE_CONTAINER=""
    ACTIVE_LOG_PID=""
    ACTIVE_RUN_DIR=""
    echo PREFLIGHT=FAIL_EXIT > "$run_dir/result.env"
    return 1
}

run_one() {
    local arch=$1 smp=$2 run_dir container start_epoch end_epoch exit_code log_pid
    local last_host_sample now
    run_dir="$LOG_ROOT/runs/${arch}-smp${smp}"
    container="ryos-core-${arch}-${smp}-$$"
    prepare_run_dir "$arch" "$smp" "$run_dir"
    {
        echo 'epoch|iso8601|phase|cpu_percent|memory_usage|memory_percent|block_io|network_io|pids'
    } > "$run_dir/resources.psv"
    docker rm -f "$container" >/dev/null 2>&1 || true
    start_epoch=$(date +%s)
    date -u +%Y-%m-%dT%H:%M:%SZ > "$run_dir/start.time"
    start_qemu_container "$arch" "$smp" "$run_dir" "$container"
    ACTIVE_CONTAINER=$container
    ACTIVE_RUN_DIR=$run_dir
    ACTIVE_ARCH=$arch
    ACTIVE_SMP=$smp
    ACTIVE_START_EPOCH=$start_epoch
    docker logs -f "$container" > "$run_dir/serial.log" 2>&1 &
    log_pid=$!
    ACTIVE_LOG_PID=$log_pid
    CURRENT_PHASE=boot
    last_host_sample=0
    while [ "$(docker inspect "$container" --format '{{.State.Running}}' 2>/dev/null || echo false)" = true ]; do
        sample_resources "$container" "$run_dir"
        now=$(date +%s)
        if [ $((now - last_host_sample)) -ge 60 ]; then
            sample_host_memory "$run_dir"
            last_host_sample=$now
        fi
        sleep "$SAMPLE_SECONDS"
    done
    wait "$log_pid" || true
    ACTIVE_CONTAINER=""
    ACTIVE_LOG_PID=""
    end_epoch=$(date +%s)
    sample_host_memory "$run_dir"
    date -u +%Y-%m-%dT%H:%M:%SZ > "$run_dir/end.time"
    exit_code=$(docker inspect "$container" --format '{{.State.ExitCode}}')
    docker inspect "$container" > "$run_dir/container-inspect.json"
    write_result "$arch" "$smp" "$run_dir" "$start_epoch" "$end_epoch" "$exit_code"
    docker rm "$container" >/dev/null
    ACTIVE_RUN_DIR=""
}

case "$ACTION" in
    preflight)
        seen_rv=0
        seen_la=0
        for spec in $CASES; do
            arch=${spec%%:*}
            case "$arch" in
                rv)
                    if [ "$seen_rv" -eq 0 ]; then
                        preflight_one rv
                        seen_rv=1
                    fi
                    ;;
                la)
                    if [ "$seen_la" -eq 0 ]; then
                        preflight_one la
                        seen_la=1
                    fi
                    ;;
            esac
        done
        ;;
    run)
        mkdir -p "$LOG_ROOT/runs"
        for spec in $CASES; do
            run_one "${spec%%:*}" "${spec##*:}"
        done
        ;;
esac
