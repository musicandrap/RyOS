#!/bin/bash
set -euo pipefail

if [ "$#" -ne 2 ]; then
    echo "usage: $0 PHASE1_WARM_MASTER ARTIFACT_DIR" >&2
    exit 2
fi

MASTER="$(cd "$(dirname "$1")" && pwd)/$(basename "$1")"
ARTIFACTS="$(cd "$2" && pwd)"
SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
REPO_ROOT="$(cd "$SCRIPT_DIR/../../.." && pwd)"
SOURCE_IMAGE_INPUT="${LA_SOURCE_IMAGE:?set LA_SOURCE_IMAGE to sdcard-la-pub.img.gz}"
SOURCE_IMAGE="$(cd "$(dirname "$SOURCE_IMAGE_INPUT")" && pwd)/$(basename "$SOURCE_IMAGE_INPUT")"
PLUGIN_SOURCE="$SCRIPT_DIR/../plugins/loongarch64_profiler.c"
PLUGIN_BUILDER="$SCRIPT_DIR/build-loongarch64-plugin.sh"
COMMAND_PATCHER="$SCRIPT_DIR/patch-phase2-command.sh"
INCREMENTAL_PATCHER="$SCRIPT_DIR/patch-incremental-cache.sh"
CAL_BUILDSTORM="$SCRIPT_DIR/guest-phase2-boundary-calibration.sh"
CAL_CAGENT="$SCRIPT_DIR/guest-skip-cagent.sh"
ANALYZER="$SCRIPT_DIR/analyze-loongarch64.py"
DOCKER_IMAGE="${RYOS_DOCKER_IMAGE:-zhouzhouyi/os-contest:20260510}"
QEMU_MEMORY="${QEMU_MEMORY:-16G}"
QEMU_SMP="${QEMU_SMP:-8}"
EXPECTED_LA_SOURCE_SHA256="${EXPECTED_LA_SOURCE_SHA256:-cc175200c62f1c6a8b5084c02bf1de6d2b40431ce5c0138fddfe4c71714b23fd}"
EXPECTED_DOCKER_IMAGE_ID="${EXPECTED_DOCKER_IMAGE_ID:-sha256:85dec949df7cef41fd03d30c6ad69f952204540e18d2c62bced9d2e262fef12d}"

RUN_ID="${RUN_ID:-la-phase2-plugin-$(date +%Y%m%d-%H%M%S)}"
LOG_ROOT="${RYOS_LOG_ROOT:-$REPO_ROOT/reproduce-output}"
mkdir -p "$LOG_ROOT"
LOG_ROOT="$(cd "$LOG_ROOT" && pwd)"
OUT="$LOG_ROOT/$RUN_ID"
CAL_CONTAINER="ryos-$RUN_ID-calibration"
FULL_CONTAINER="ryos-$RUN_ID-full"
INCR_CONTAINER="ryos-$RUN_ID-incremental"
CAL_IMAGE="$OUT/sdcard-la-boundary-calibration.img"
FULL_IMAGE="$OUT/sdcard-la-phase2-full.img"
FULL_CHECKPOINT_IMAGE="$OUT/sdcard-la-phase2-full-checkpoint.img"
INCR_IMAGE="$OUT/sdcard-la-phase2-incremental.img"
PLUGIN="$OUT/la_phase.so"
KERNEL="$OUT/kernel-la"
ELF="$OUT/os-la.elf"
FROZEN_ANALYZER="$OUT/analyze-loongarch64.py"
FROZEN_COMMAND_PATCHER="$OUT/patch-phase2-command.sh"
FROZEN_INCREMENTAL_PATCHER="$OUT/patch-incremental-cache.sh"
# The guest's own `timeout 14400` starts at BUILDSTORM_BEGIN, not at QEMU
# boot.  Give that measured window ten minutes to print its result, flush, and
# shut down; cap the pre-BEGIN path separately so a warm-reuse failure cannot
# run forever.
PRE_PHASE_CAP_SECONDS=1200
PHASE_CAP_SECONDS=15000
BOOT_TIMEOUT_SECONDS=300
REPORT_SECONDS=300
POLL_SECONDS=10
CURRENT_STAGE=preflight
ALLOW_WARM_KERNEL_MISMATCH="${ALLOW_WARM_KERNEL_MISMATCH:-0}"
AB_CANDIDATE_ID="${AB_CANDIDATE_ID:-}"
PRESERVE_FAILED_IMAGES="${PRESERVE_FAILED_IMAGES:-0}"
FAULT_AROUND_EXPECT="${FAULT_AROUND_EXPECT:-op5}"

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

sha256_file() {
    if command -v sha256sum >/dev/null 2>&1; then
        sha256sum "$1" | awk '{print $1}'
    else
        shasum -a 256 "$1" | awk '{print $1}'
    fi
}

sha256_list() {
    if command -v sha256sum >/dev/null 2>&1; then
        sha256sum "$@"
    else
        shasum -a 256 "$@"
    fi
}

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

file_size() {
    stat -c '%s' "$1" 2>/dev/null || stat -f '%z' "$1"
}

require() {
    local description="$1"
    shift
    if ! "$@"; then
        echo "VALIDATION_FAILED: $description" >&2
        exit 1
    fi
}

validate_fault_around_scope() {
    local log="$1"
    local label="$2"
    local record="$3"
    require "$label $record is absent, duplicated, malformed, or violates $FAULT_AROUND_EXPECT" \
        awk -v record="$record" -v expected="$FAULT_AROUND_EXPECT" '
            $1 == record {
                ++seen
                for (i = 2; i <= NF; ++i) {
                    if ($i !~ /^[A-Za-z0-9_]+=[0-9]+$/) {
                        bad = 1
                        continue
                    }
                    split($i, value, "=")
                    metric[value[1]] = value[2] + 0
                    present[value[1]] = 1
                }
                if (NF != 12 ||
                    !present["entry"] ||
                    !present["invtlb_op0"] ||
                    !present["invtlb_op4"] ||
                    !present["invtlb_op5"] ||
                    !present["invtlb_other"] ||
                    !present["dbar0"] ||
                    !present["dbar18"] ||
                    !present["dbar20"] ||
                    !present["dbar_other"] ||
                    !present["inflight"] ||
                    !present["overwrites"] ||
                    metric["entry"] == 0 ||
                    metric["invtlb_op0"] != 0 ||
                    metric["invtlb_op4"] != 0 ||
                    metric["invtlb_other"] != 0 ||
                    metric["dbar_other"] != 0 ||
                    metric["inflight"] > 8 ||
                    metric["overwrites"] != 0) {
                    bad = 1
                }
                if (expected == "op5" &&
                    (metric["invtlb_op5"] == 0 ||
                     metric["dbar0"] == 0 ||
                     metric["dbar0"] > metric["entry"] ||
                     metric["invtlb_op5"] < metric["dbar0"] ||
                     metric["invtlb_op5"] > 16 * metric["dbar0"] ||
                     metric["dbar18"] < metric["invtlb_op5"] ||
                     metric["dbar18"] > 2 * metric["invtlb_op5"])) {
                    bad = 1
                }
                if (expected == "none" &&
                    (metric["invtlb_op5"] != 0 ||
                     metric["dbar0"] != 0)) {
                    bad = 1
                }
            }
            END { exit !(seen == 1 && !bad) }
        ' "$log"
}

capture_logs() {
    local container="$1"
    local destination="$2"
    local temporary="$destination.tmp.$$"
    docker logs "$container" > "$temporary" 2>&1 || true
    mv "$temporary" "$destination"
}

stop_container() {
    local container="$1"
    local graceful_seconds="${2:-900}"
    if [ "$(docker inspect "$container" --format '{{.State.Running}}' \
            2>/dev/null || echo false)" = true ]; then
        docker kill --signal=INT "$container" >/dev/null 2>&1 || true
        for _ in $(seq 1 "$graceful_seconds"); do
            [ "$(docker inspect "$container" --format '{{.State.Running}}' \
                2>/dev/null || echo false)" != true ] && break
            sleep 1
        done
    fi
    if [ "$(docker inspect "$container" --format '{{.State.Running}}' \
            2>/dev/null || echo false)" = true ]; then
        docker kill --signal=TERM "$container" >/dev/null 2>&1 || true
        for _ in $(seq 1 10); do
            [ "$(docker inspect "$container" --format '{{.State.Running}}' \
                2>/dev/null || echo false)" != true ] && break
            sleep 1
        done
    fi
    if [ "$(docker inspect "$container" --format '{{.State.Running}}' \
            2>/dev/null || echo false)" = true ]; then
        docker kill "$container" >/dev/null 2>&1 || true
    fi
}

validate_phase_accounting() {
    local log="$1"
    local label="$2"
    local user_entry user_classified user_skew
    local kernel_entry kernel_handler kernel_classified
    local refill_total refill_success tlbfill lddir ldpte

    user_entry=$(awk '
        /^phase-user-accounting / {
            for (i = 2; i <= NF; ++i) {
                split($i, value, "=")
                if (value[1] == "entry") result = value[2]
            }
        }
        END { if (result != "") print result }
    ' "$log")
    user_classified=$(awk '
        /^phase-user-accounting / {
            for (i = 2; i <= NF; ++i) {
                split($i, value, "=")
                if (value[1] == "classified") result = value[2]
            }
        }
        END { if (result != "") print result }
    ' "$log")
    kernel_entry=$(sed -n \
        's/^phase-kernel-accounting entry=\([0-9][0-9]*\) handler=[0-9][0-9]* classified=[0-9][0-9]*$/\1/p' \
        "$log" | tail -n 1)
    kernel_handler=$(sed -n \
        's/^phase-kernel-accounting entry=[0-9][0-9]* handler=\([0-9][0-9]*\) classified=[0-9][0-9]*$/\1/p' \
        "$log" | tail -n 1)
    kernel_classified=$(sed -n \
        's/^phase-kernel-accounting entry=[0-9][0-9]* handler=[0-9][0-9]* classified=\([0-9][0-9]*\)$/\1/p' \
        "$log" | tail -n 1)
    refill_total=$(sed -n \
        's/^phase-tlb-refill total=\([0-9][0-9]*\) success=[0-9][0-9]* break=[0-9][0-9]*$/\1/p' \
        "$log" | tail -n 1)
    refill_success=$(sed -n \
        's/^phase-tlb-refill total=[0-9][0-9]* success=\([0-9][0-9]*\) break=[0-9][0-9]*$/\1/p' \
        "$log" | tail -n 1)
    tlbfill=$(sed -n \
        's/^phase-tlb-ops tlbfill=\([0-9][0-9]*\) lddir=[0-9][0-9]* ldpte=[0-9][0-9]*$/\1/p' \
        "$log" | tail -n 1)
    lddir=$(sed -n \
        's/^phase-tlb-ops tlbfill=[0-9][0-9]* lddir=\([0-9][0-9]*\) ldpte=[0-9][0-9]*$/\1/p' \
        "$log" | tail -n 1)
    ldpte=$(sed -n \
        's/^phase-tlb-ops tlbfill=[0-9][0-9]* lddir=[0-9][0-9]* ldpte=\([0-9][0-9]*\)$/\1/p' \
        "$log" | tail -n 1)

    require "$label phase user accounting is absent" test -n "$user_entry"
    require "$label phase user classified accounting is absent" \
        test -n "$user_classified"
    require "$label phase user probe recorded zero entries" \
        test "$user_entry" -gt 0
    require "$label phase user classification exceeds entries" \
        test "$user_classified" -le "$user_entry"
    user_skew=$((user_entry - user_classified))
    # The exact END write is immediately followed by PID1 shutdown.  QEMU may
    # stop with at most one user exception between the trap-entry and ESTAT
    # callbacks.  Accept only that bounded terminal record; larger skew still
    # rejects the run and cannot be hidden as harmless shutdown noise.
    require "$label phase user taxonomy has more than one terminal in-flight entry" \
        test "$user_skew" -le 1
    require "$label phase kernel accounting is absent" test -n "$kernel_entry"
    require "$label phase kernel probe recorded zero entries" \
        test "$kernel_entry" -gt 0
    require "$label phase kernel handler/classified accounting did not close" \
        test "$kernel_handler" -eq "$kernel_classified"
    # The entry field is a sequential SMP scoreboard snapshot.  Handler and
    # classified use the same entry-latched phase bit and are the strict pair.
    require "$label phase TLB accounting is absent" test -n "$refill_total"
    require "$label phase successful TLB accounting is absent" \
        test -n "$refill_success"
    require "$label phase tlbfill accounting is absent" test -n "$tlbfill"
    require "$label phase lddir accounting is absent" test -n "$lddir"
    require "$label phase ldpte accounting is absent" test -n "$ldpte"
    require "$label phase TLB probe recorded zero entries" \
        test "$refill_total" -gt 0
    require "$label phase TLB probe recorded zero successful refills" \
        test "$refill_success" -gt 0
    require "$label phase successful refill/tlbfill accounting did not close" \
        test "$tlbfill" -eq "$refill_success"
    require "$label phase refill/ldpte accounting did not close" \
        test "$ldpte" -eq "$((2 * refill_success))"
    require "$label phase refill/lddir is below its structural bound" \
        test "$lddir" -ge "$refill_total"
    require "$label phase refill/lddir exceeds its structural bound" \
        test "$lddir" -le "$((3 * refill_total))"
    require "$label phase INVTLB snapshot is absent or malformed" \
        awk '
            /^phase-invtlb-accounting / {
                ++seen
                for (i = 2; i <= NF; ++i) {
                    if ($i !~ /^[A-Za-z0-9_]+=[0-9]+$/) {
                        bad = 1
                        continue
                    }
                    split($i, value, "=")
                    metric[value[1]] = value[2] + 0
                    present[value[1]] = 1
                }
                delta = metric["total"] - metric["classified"]
                if (delta < 0) delta = -delta
                if (!present["total"] || !present["classified"] ||
                    !present["boundary_skew"] ||
                    NF != 4 ||
                    metric["boundary_skew"] != delta) {
                    bad = 1
                }
            }
            END { exit !(seen == 1 && !bad) }
        ' "$log"
    require "$label global INVTLB opcode accounting is absent or does not close" \
        awk '
            /^invtlb-accounting / {
                ++seen
                for (i = 2; i <= NF; ++i) {
                    if ($i !~ /^[A-Za-z0-9_]+=[0-9]+$/) {
                        bad = 1
                        continue
                    }
                    split($i, value, "=")
                    metric[value[1]] = value[2] + 0
                    present[value[1]] = 1
                }
                if (NF != 5 ||
                    !present["observed"] ||
                    !present["observed_classified"] ||
                    !present["kernel"] ||
                    !present["kernel_classified"] ||
                    metric["observed"] != metric["observed_classified"] ||
                    metric["kernel"] != metric["kernel_classified"]) {
                    bad = 1
                }
            }
            END { exit !(seen == 1 && !bad) }
        ' "$log"
    validate_fault_around_scope "$log" "$label" "phase-fault-around"
    validate_fault_around_scope "$log" "$label" "global-fault-around"
    require "$label TLB refill lifecycle is absent, malformed, or overwritten" \
        awk '
            /^phase-tlb-lifecycle / {
                ++seen
                for (i = 2; i <= NF; ++i) {
                    if ($i !~ /^[A-Za-z0-9_]+=[0-9]+$/) {
                        bad = 1
                        continue
                    }
                    split($i, value, "=")
                    metric[value[1]] = value[2] + 0
                    present[value[1]] = 1
                }
                if (NF != 4 ||
                    !present["inflight"] ||
                    !present["phase_inflight"] ||
                    !present["overwrites"] ||
                    metric["inflight"] > 8 ||
                    metric["phase_inflight"] > metric["inflight"] ||
                    metric["overwrites"] != 0) {
                    bad = 1
                }
            }
            END { exit !(seen == 1 && !bad) }
        ' "$log"
}

cleanup() {
    local status=$?
    for container in "$CAL_CONTAINER" "$FULL_CONTAINER" "$INCR_CONTAINER"; do
        if docker inspect "$container" >/dev/null 2>&1; then
            capture_logs "$container" "$OUT/$container.cleanup-before.log"
            stop_container "$container"
            capture_logs "$container" "$OUT/$container.cleanup-after.log"
            docker inspect "$container" \
                > "$OUT/$container.cleanup.json" 2>&1 || true
            docker rm "$container" >/dev/null 2>&1 || true
        fi
    done
    if [ "$status" -ne 0 ]; then
        {
            echo "result=failed"
            echo "status=$status"
            echo "stage=$CURRENT_STAGE"
            echo "images_preserved=$PRESERVE_FAILED_IMAGES"
            for image in \
                "$CAL_IMAGE" "$FULL_IMAGE" \
                "$FULL_CHECKPOINT_IMAGE" "$INCR_IMAGE"; do
                if [ -f "$image" ]; then
                    echo "image=$image"
                    echo "bytes=$(file_size "$image" 2>/dev/null || echo unknown)"
                    echo "sha256=$(sha256_file "$image")"
                fi
            done
        } > "$OUT/failure-images.meta"
    fi
    if [ "$status" -eq 0 ]; then
        rm -f \
            "$CAL_IMAGE" "$FULL_IMAGE" \
            "$FULL_CHECKPOINT_IMAGE" "$INCR_IMAGE"
    elif [ "$PRESERVE_FAILED_IMAGES" = 0 ]; then
        rm -f "$CAL_IMAGE" "$FULL_IMAGE" "$INCR_IMAGE"
        # A completed Phase2 is expensive and is the only valid source for the
        # incremental control.  Keep one CoW checkpoint on validation failure;
        # this prevents an analyzer assertion from destroying hours of guest
        # work.  Pre-completion failures never create this file.
        if [ ! -f "$FULL_CHECKPOINT_IMAGE" ]; then
            rm -f "$FULL_CHECKPOINT_IMAGE"
        fi
    fi
    date '+%Y-%m-%dT%H:%M:%S%z' > "$OUT/end.time"
    exit "$status"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

test -s "$MASTER"
case "$PRESERVE_FAILED_IMAGES" in
    0|1) ;;
    *) echo "PRESERVE_FAILED_IMAGES must be 0 or 1" >&2; exit 2 ;;
esac
case "$FAULT_AROUND_EXPECT" in
    op5|none) ;;
    *) echo "FAULT_AROUND_EXPECT must be op5 or none" >&2; exit 2 ;;
esac
test -x "$ARTIFACTS/kernel-la"
test -s "$ARTIFACTS/os-la.elf"
require "kernel-la and os-la.elf are not the same clean build" \
    cmp -s "$ARTIFACTS/kernel-la" "$ARTIFACTS/os-la.elf"
test -s "$SOURCE_IMAGE"
test -s "$PLUGIN_SOURCE"
test -s "$CAL_BUILDSTORM"
test -s "$CAL_CAGENT"
test -s "$COMMAND_PATCHER"
test -s "$INCREMENTAL_PATCHER"
test -s "$ANALYZER"
cp "$ANALYZER" "$FROZEN_ANALYZER"
cp "$COMMAND_PATCHER" "$FROZEN_COMMAND_PATCHER"
cp "$INCREMENTAL_PATCHER" "$FROZEN_INCREMENTAL_PATCHER"
python3 -m py_compile "$FROZEN_ANALYZER"
bash -n "$FROZEN_COMMAND_PATCHER"
bash -n "$FROZEN_INCREMENTAL_PATCHER"
gzip -t "$SOURCE_IMAGE"
ACTUAL_SOURCE_SHA=$(sha256_file "$SOURCE_IMAGE")
require "public LA image hash differs from the recorded contest image" \
    test "$ACTUAL_SOURCE_SHA" = "$EXPECTED_LA_SOURCE_SHA256"
ACTUAL_DOCKER_IMAGE_ID=$(docker image inspect "$DOCKER_IMAGE" --format '{{.Id}}' 2>/dev/null) || {
    echo "missing Docker image; run: docker pull --platform linux/amd64 $DOCKER_IMAGE" >&2
    exit 1
}
require "Docker tag does not resolve to the recorded contest image" \
    test "$ACTUAL_DOCKER_IMAGE_ID" = "$EXPECTED_DOCKER_IMAGE_ID"
for container in "$CAL_CONTAINER" "$FULL_CONTAINER" "$INCR_CONTAINER"; do
    if docker inspect "$container" >/dev/null 2>&1; then
        echo "container already exists: $container" >&2
        exit 1
    fi
done

WARM_META="$(dirname "$MASTER")/warm.meta"
test -s "$WARM_META"
EXPECTED_MASTER_SHA=$(sed -n 's/^master_sha256=//p' "$WARM_META")
test -n "$EXPECTED_MASTER_SHA"
EXPECTED_SOURCE_SHA=$(sed -n 's/^source_image_sha256=//p' "$WARM_META")
test -n "$EXPECTED_SOURCE_SHA"
require "warm master and calibration source image identities differ" \
    test "$ACTUAL_SOURCE_SHA" = "$EXPECTED_SOURCE_SHA"
ACTUAL_MASTER_SHA=$(sha256_file "$MASTER")
require "warm master hash differs from its manifest" \
    test "$ACTUAL_MASTER_SHA" = "$EXPECTED_MASTER_SHA"
EXPECTED_WARM_KERNEL_SHA=$(sed -n 's/^kernel_sha256=//p' "$WARM_META")
test -n "$EXPECTED_WARM_KERNEL_SHA"
ACTUAL_ARTIFACT_KERNEL_SHA=$(sha256_file "$ARTIFACTS/kernel-la")
if [ "$ACTUAL_ARTIFACT_KERNEL_SHA" != "$EXPECTED_WARM_KERNEL_SHA" ]; then
    require "Phase2 artifact kernel differs from the warm producer without explicit A/B authorization" \
        test "$ALLOW_WARM_KERNEL_MISMATCH" = 1
    require "kernel-mismatch A/B is missing a candidate identity" \
        test -n "$AB_CANDIDATE_ID"
else
    require "baseline run unexpectedly enabled kernel-mismatch A/B mode" \
        test "$ALLOW_WARM_KERNEL_MISMATCH" = 0
fi
require "warm master smoke did not execute tg-xtask" \
    grep -qx 'smoke_direct_phase2=1' "$WARM_META"
require "warm master smoke rebuilt the host tool" \
    grep -qx 'smoke_host_rebuild_lines=0' "$WARM_META"
require "warm master smoke did not validate Cargo's official xtask entry" \
    grep -qx 'smoke_cargo_entry=1' "$WARM_META"
require "warm master smoke did not reach the real ArceOS build" \
    grep -qx 'smoke_phase2_axbuild=1' "$WARM_META"
cp "$WARM_META" "$OUT/warm.meta"

bash "$PLUGIN_BUILDER" "$OUT" "$ARTIFACTS" "$PLUGIN_SOURCE" "$FAULT_AROUND_EXPECT"
PLUGIN_ARGS=$(cat "$OUT/plugin.args")
require "plugin args did not enable Phase2 write boundaries" \
    grep -q 'autowrite=1' "$OUT/plugin.args"
require "Phase2 candidate fault-around static metadata is absent" \
    test -s "$OUT/fault-around-static.meta"
require "Phase2 candidate has an unexpected static fault-around INVTLB shape" \
    awk -F= -v expected="$FAULT_AROUND_EXPECT" '
        $1 == "invtlb_op0" { op0 = $2 + 0; seen0 = 1 }
        $1 == "invtlb_op4" { op4 = $2 + 0; seen4 = 1 }
        $1 == "invtlb_op5" { op5 = $2 + 0; seen5 = 1 }
        END {
            exit !(seen0 && seen4 && seen5 &&
                   op4 == 0 &&
                   ((expected == "op5" && op0 == 1 && op5 == 1) ||
                    (expected == "none" && op0 == 0 && op5 == 0)))
        }
    ' "$OUT/fault-around-static.meta"

{
    echo "run_id=$RUN_ID"
    echo "purpose=LA Phase2 official-entry plugin baseline plus incremental control"
    echo "master=$MASTER"
    echo "master_sha256=$ACTUAL_MASTER_SHA"
    echo "source_image_sha256=$(sha256_file "$SOURCE_IMAGE")"
    echo "kernel_sha256=$(sha256_file "$KERNEL")"
    echo "warm_producer_kernel_sha256=$EXPECTED_WARM_KERNEL_SHA"
    echo "allow_warm_kernel_mismatch=$ALLOW_WARM_KERNEL_MISMATCH"
    echo "ab_candidate_id=${AB_CANDIDATE_ID:-baseline}"
    echo "elf_sha256=$(sha256_file "$ELF")"
    echo "plugin_source_sha256=$(sha256_file "$OUT/la_phase.c")"
    echo "plugin_binary_sha256=$(sha256_file "$PLUGIN")"
    echo "analyzer_sha256=$(sha256_file "$FROZEN_ANALYZER")"
    echo "command_patcher_sha256=$(sha256_file "$FROZEN_COMMAND_PATCHER")"
    echo "incremental_patcher_sha256=$(sha256_file "$FROZEN_INCREMENTAL_PATCHER")"
    echo "fault_around_disasm_sha256=$(sha256_file "$OUT/fault-around-disasm.txt")"
    echo "fault_around_static_sha256=$(sha256_file "$OUT/fault-around-static.meta")"
    echo "docker_image_id=$ACTUAL_DOCKER_IMAGE_ID"
    echo "topology=loongarch64 $QEMU_MEMORY $QEMU_SMP-vCPU no-second-disk"
    echo "entry=cargo xtask"
    echo "fault_around_expect=$FAULT_AROUND_EXPECT"
    echo "phase_boundary=guest write(64),fd=1,exact-line-prefix"
    echo "pre_phase_cap_seconds=$PRE_PHASE_CAP_SECONDS"
    echo "phase_cap_seconds=$PHASE_CAP_SECONDS"
    echo "boot_timeout_seconds=$BOOT_TIMEOUT_SECONDS"
    echo "report_seconds=$REPORT_SECONDS"
    echo "qemu_command=qemu-system-loongarch64 -kernel /work/kernel-la -m $QEMU_MEMORY -nographic -smp $QEMU_SMP -plugin /work/la_phase.so,... -d plugin -drive file=...,if=none,format=raw,id=x0 -device virtio-blk-pci,drive=x0 -no-reboot -device virtio-net-pci,netdev=net0 -netdev user,id=net0 -rtc base=utc"
} > "$OUT/run.meta"
date '+%Y-%m-%dT%H:%M:%S%z' > "$OUT/start.time"

# First prove that the boundary detector sees the exact BusyBox write(2)
# behavior on a fresh disposable image.  This is intentionally a seconds-long
# run and must close both markers before any Phase2 build is allowed to start.
gzip -dc "$SOURCE_IMAGE" > "$CAL_IMAGE"
cp "$CAL_BUILDSTORM" "$OUT/calibration-buildstorm.sh"
cp "$CAL_CAGENT" "$OUT/calibration-cagent.sh"
sh -n "$OUT/calibration-buildstorm.sh"
sh -n "$OUT/calibration-cagent.sh"
docker run --rm --platform linux/amd64 \
    -v "$OUT:/workspace" "$DOCKER_IMAGE" sh -eu -c '
    debugfs -w -R "rm /glibc/cagent_testcode.sh" \
        /workspace/sdcard-la-boundary-calibration.img >/workspace/cal-inject-cagent.log 2>&1
    debugfs -w -R "write /workspace/calibration-cagent.sh /glibc/cagent_testcode.sh" \
        /workspace/sdcard-la-boundary-calibration.img >>/workspace/cal-inject-cagent.log 2>&1
    debugfs -w -R "set_inode_field /glibc/cagent_testcode.sh mode 0100755" \
        /workspace/sdcard-la-boundary-calibration.img >>/workspace/cal-inject-cagent.log 2>&1
    debugfs -w -R "rm /glibc/buildstorm_testcode.sh" \
        /workspace/sdcard-la-boundary-calibration.img >/workspace/cal-inject-buildstorm.log 2>&1
    debugfs -w -R "write /workspace/calibration-buildstorm.sh /glibc/buildstorm_testcode.sh" \
        /workspace/sdcard-la-boundary-calibration.img >>/workspace/cal-inject-buildstorm.log 2>&1
    debugfs -w -R "set_inode_field /glibc/buildstorm_testcode.sh mode 0100755" \
        /workspace/sdcard-la-boundary-calibration.img >>/workspace/cal-inject-buildstorm.log 2>&1
    debugfs -R "dump /glibc/buildstorm_testcode.sh /workspace/calibration-verified.sh" \
        /workspace/sdcard-la-boundary-calibration.img >/workspace/cal-verify.log 2>&1
'
cmp "$OUT/calibration-buildstorm.sh" "$OUT/calibration-verified.sh"

CAL_START=$(date +%s)
CURRENT_STAGE=calibration
docker run -d --name "$CAL_CONTAINER" --platform linux/amd64 \
    -v "$OUT:/work" -w /work "$DOCKER_IMAGE" \
    qemu-system-loongarch64 -kernel /work/kernel-la \
    -m "$QEMU_MEMORY" -nographic -smp "$QEMU_SMP" \
    -plugin "/work/la_phase.so,$PLUGIN_ARGS" -d plugin \
    -drive file=/work/sdcard-la-boundary-calibration.img,if=none,format=raw,id=x0 \
    -device virtio-blk-pci,drive=x0 -no-reboot \
    -device virtio-net-pci,netdev=net0 -netdev user,id=net0 \
    -rtc base=utc > "$OUT/calibration-container-id.txt"

CAL_DONE=0
CAL_PANIC=0
while true; do
    CAL_RUNNING=$(docker inspect "$CAL_CONTAINER" \
        --format '{{.State.Running}}' 2>/dev/null || echo false)
    CAL_TAIL=$(docker logs --tail 2500 "$CAL_CONTAINER" 2>&1 || true)
    if grep -aiqE 'panicked|kernel panic|deadlock detected|recursive.*fault|LA-TRAP-STACK-FATAL' \
            <<<"$CAL_TAIL"; then
        CAL_PANIC=1
        break
    fi
    if grep -aq 'BOUNDARY_CALIBRATION_DONE' <<<"$CAL_TAIL"; then
        CAL_DONE=1
        break
    fi
    [ "$CAL_RUNNING" = true ] || break
    (( $(date +%s) - CAL_START < 600 )) || break
    sleep 5
done
capture_logs "$CAL_CONTAINER" "$OUT/calibration.before-stop.log"
stop_container "$CAL_CONTAINER"
capture_logs "$CAL_CONTAINER" "$OUT/calibration.log"
docker inspect "$CAL_CONTAINER" > "$OUT/calibration-container.json" 2>&1 || true
docker rm "$CAL_CONTAINER" >/dev/null 2>&1 || true
if grep -aiqE 'panicked|kernel panic|deadlock detected|recursive.*fault|LA-TRAP-STACK-FATAL' \
        "$OUT/calibration.log"; then
    CAL_PANIC=1
fi

require "boundary calibration did not reach its success line" \
    test "$CAL_DONE" -eq 1
require "boundary calibration detected a panic" test "$CAL_PANIC" -eq 0
require "boundary calibration guest BEGIN count is not one" \
    test "$(grep -ac '^BUILDSTORM_BEGIN mode=multi$' "$OUT/calibration.log" || true)" -eq 1
require "boundary calibration did not execute its lookalike guard" \
    test "$(grep -ac '^BOUNDARY_LOOKALIKE_DONE$' "$OUT/calibration.log" || true)" -eq 1
require "boundary calibration did not execute its marker-only window" \
    test "$(grep -ac '^BOUNDARY_MARKER_WINDOW_DONE$' "$OUT/calibration.log" || true)" -eq 1
require "boundary calibration guest END count is not one" \
    test "$(grep -ac '^BUILDSTORM_COMPILE mode=multi ok=true ' "$OUT/calibration.log" || true)" -eq 1
require "boundary calibration plugin dump is incomplete" \
    test "$(grep -ac '^========== \[LA-PHASE1\] END ==========' "$OUT/calibration.log" || true)" -eq 1
require "boundary calibration phase window did not close" \
    grep -qx 'started=1 completed=1 metric=tb_instruction_budget' "$OUT/calibration.log"
require "boundary calibration did not prove exact write(64) marker sizes" \
    grep -Eq '^phase-write-boundary enabled=1 .*lookalikes=[1-9][0-9]* read_failures=0 begin=1 end=1 success=1 failure=0 begin_vcpu=[0-9]+ begin_len=28 end_vcpu=[0-9]+ end_len=91$' \
        "$OUT/calibration.log"
require "boundary calibration observed a marker helper syscall" \
    grep -qx 'phase-markers syscalls=0 estat=0 restore=0' "$OUT/calibration.log"
require "boundary calibration found a syscall trap without a syscall opcode" \
    grep -qx 'syscall-without-opcode=0' "$OUT/calibration.log"
require "boundary calibration Phase budget is zero" \
    grep -Eq '^PHASE1_TOTAL budget= *[1-9][0-9]* kernel= *[1-9][0-9]* ' \
        "$OUT/calibration.log"
rm -f "$CAL_IMAGE"

# Clone the immutable warm master.  The active Phase1 run used an older
# direct-exec script, so transform only the clone's existing 21-byte command
# field to the same-length official `cargo xtask` spelling.  No inode, bitmap,
# journal or master image metadata is touched.
clone_or_copy "$MASTER" "$FULL_IMAGE"
chmod 644 "$FULL_IMAGE"
require "formal Phase2 clone is not writable" test -w "$FULL_IMAGE"
CURRENT_STAGE=phase2-full
docker run --rm --platform linux/amd64 \
    -v "$OUT:/workspace" "$DOCKER_IMAGE" sh -eu -c '
    debugfs -n -R "dump /glibc/buildstorm_testcode.sh /workspace/full-buildstorm.before.sh" \
        /workspace/sdcard-la-phase2-full.img >/workspace/full-script-dump.log 2>&1
'
sh -n "$OUT/full-buildstorm.before.sh"
if grep -Fq 'timeout 14400 target/debug/tg-xtask arceos build' \
        "$OUT/full-buildstorm.before.sh"; then
    RYOS_DOCKER_IMAGE="$DOCKER_IMAGE" \
        bash "$FROZEN_COMMAND_PATCHER" "$FULL_IMAGE" "$OUT/command-patch"
    cp "$OUT/command-patch/buildstorm.after.sh" \
        "$OUT/full-buildstorm.after.sh"
else
    require "warm script contains neither the direct nor official entry" \
        grep -Fq 'timeout 14400 cargo xtask' \
            "$OUT/full-buildstorm.before.sh"
    cp "$OUT/full-buildstorm.before.sh" "$OUT/full-buildstorm.after.sh"
fi
sh -n "$OUT/full-buildstorm.after.sh"
require "formal clone does not use cargo xtask" \
    grep -Fq 'timeout 14400 cargo xtask' "$OUT/full-buildstorm.after.sh"
require "formal clone does not preflight through Cargo's xtask entry" \
    grep -Fq 'cargo xtask --help > /tmp/tg-xtask-help.out 2>&1' \
        "$OUT/full-buildstorm.after.sh"
require "formal clone does not preserve Cargo's real freshness exit status" \
    grep -Fq 'TOOL_RC=$?' "$OUT/full-buildstorm.after.sh"
require "formal clone hides Cargo freshness output from the host validator" \
    grep -Fq 'cat /tmp/tg-xtask-help.out' "$OUT/full-buildstorm.after.sh"

run_phase2() {
    local container="$1"
    local image_name="$2"
    local prefix="$3"
    local start now elapsed running tail stage progress stats
    local phase_start=0
    local phase_elapsed=0
    local panic=0
    local cargo_ready=0
    local host_rebuild=0
    local next_report=0
    local result=running
    local completed=0

    start=$(date +%s)
    printf 'epoch\telapsed_s\tstage\tprogress\tcpu\tmemory\tmemory_pct\tpanic\n' \
        > "$OUT/$prefix-resources.tsv"
    docker run -d --name "$container" --platform linux/amd64 \
        -v "$OUT:/work" -w /work "$DOCKER_IMAGE" \
        qemu-system-loongarch64 -kernel /work/kernel-la \
        -m "$QEMU_MEMORY" -nographic -smp "$QEMU_SMP" \
        -plugin "/work/la_phase.so,$PLUGIN_ARGS" -d plugin \
        -drive file="/work/$image_name",if=none,format=raw,id=x0 \
        -device virtio-blk-pci,drive=x0 -no-reboot \
        -device virtio-net-pci,netdev=net0 -netdev user,id=net0 \
        -rtc base=utc > "$OUT/$prefix-container-id.txt"

    while true; do
        now=$(date +%s)
        elapsed=$((now - start))
        running=$(docker inspect "$container" \
            --format '{{.State.Running}}' 2>/dev/null || echo false)
        tail=$(docker logs --tail 3500 "$container" 2>&1 || true)
        if grep -aiqE 'panicked|kernel panic|deadlock detected|recursive.*fault|LA-TRAP-STACK-FATAL' \
                <<<"$tail"; then
            panic=1
            result=panic
        fi
        if [ "$phase_start" -eq 0 ]; then
            # Before BEGIN the log is small.  Always scan it cumulatively:
            # Cargo's official `xtask --help` freshness check must complete
            # visibly and without a host-tool rebuild before the measured
            # Phase2 boundary is allowed to open.
            capture_logs "$container" "$OUT/$prefix.pre-phase-scan.log"
            host_rebuild=$(awk '
                /^PHASE1_WARM_REUSE/{seen=1; next}
                /^PHASE2_TOOL_EXEC_OK$/{exit}
                seen && /Compiling /{count++}
                END{print count+0}
            ' "$OUT/$prefix.pre-phase-scan.log")
            if [ "$host_rebuild" -ne 0 ]; then
                result=host-tool-rebuilt
                break
            fi
            if grep -aq '^PHASE2_TOOL_EXEC_FAIL$' \
                    "$OUT/$prefix.pre-phase-scan.log"; then
                result=host-tool-precheck-failed
                break
            fi
            if grep -aq '^PHASE2_TOOL_EXEC_OK$' \
                    "$OUT/$prefix.pre-phase-scan.log"; then
                cargo_ready=1
            fi
            if grep -aq '^BUILDSTORM_BEGIN mode=multi$' \
                    "$OUT/$prefix.pre-phase-scan.log"; then
                if [ "$cargo_ready" -ne 1 ]; then
                    result=begin-before-cargo-precheck
                    break
                fi
                phase_start=$now
            fi
        fi
        if [ "$phase_start" -ne 0 ]; then
            phase_elapsed=$((now - phase_start))
        fi
        if grep -aq '#### OS COMP TEST GROUP END buildstorm-glibc ####' \
                <<<"$tail" &&
           grep -aq '^BUILDSTORM_COMPILE mode=multi ' <<<"$tail"; then
            stage=sync-shutdown
            completed=1
        elif [ "$phase_start" -ne 0 ]; then
            # BEGIN is a latched transition.  Compiler output may later push
            # its line beyond the tail window, but the run must never regress
            # from Phase2 to boot/warm-reuse.
            stage=phase2
        elif grep -aq '^BUILDSTORM_BEGIN mode=multi$' <<<"$tail"; then
            stage=phase2
        elif grep -aq 'PHASE1_WARM_REUSE compiling=0' <<<"$tail"; then
            stage=warm-reuse
        else
            stage=boot
        fi
        progress=$(grep -aoE '[0-9]+/[0-9]+' <<<"$tail" |
            tail -n 1 || true)
        if (( elapsed >= next_report )) || [ "$running" != true ] ||
           [ "$panic" -eq 1 ]; then
            stats=$(docker stats --no-stream \
                --format '{{.CPUPerc}}\t{{.MemUsage}}\t{{.MemPerc}}' \
                "$container" 2>/dev/null ||
                printf 'stopped\tstopped\tstopped')
            printf '%s\t%s\t%s\t%s\t%s\t%s\n' \
                "$now" "$elapsed" "$stage" "${progress:-none}" \
                "$stats" "$panic" >> "$OUT/$prefix-resources.tsv"
            capture_logs "$container" "$OUT/$prefix.snapshot.log"
            echo "LA_PHASE2_PLUGIN run=$prefix elapsed=${elapsed}s stage=$stage progress=${progress:-none} stats=$stats panic=$panic"
            next_report=$((elapsed + REPORT_SECONDS))
        fi
        [ "$panic" -eq 0 ] || break
        if [ "$running" != true ]; then
            # QEMU prints a multi-thousand-line plugin summary during exit.
            # It can push BUILDSTORM_COMPILE, the group END, or a panic beyond
            # `--tail 3500` before this polling iteration observes the stopped
            # container.  Recompute terminal state from the complete immutable
            # log instead of turning a successful multi-hour run into
            # exited-before-complete.
            capture_logs "$container" "$OUT/$prefix.exit-detect.log"
            if grep -aiqE \
                    'panicked|kernel panic|deadlock detected|recursive.*fault|LA-TRAP-STACK-FATAL' \
                    "$OUT/$prefix.exit-detect.log"; then
                panic=1
            fi
            if grep -aq \
                    '#### OS COMP TEST GROUP END buildstorm-glibc ####' \
                    "$OUT/$prefix.exit-detect.log" &&
               grep -aq '^BUILDSTORM_COMPILE mode=multi ' \
                    "$OUT/$prefix.exit-detect.log"; then
                completed=1
            fi
            if [ "$panic" -eq 1 ]; then
                result=panic
            elif [ "$completed" -eq 1 ]; then
                result=complete
            else
                result=exited-before-complete
            fi
            break
        fi
        if [ "$phase_start" -eq 0 ] && [ "$stage" = boot ] &&
           (( elapsed >= BOOT_TIMEOUT_SECONDS )); then
            result=boot-timeout
            break
        fi
        if [ "$phase_start" -eq 0 ] &&
           (( elapsed >= PRE_PHASE_CAP_SECONDS )); then
            result=pre-phase-cap-reached
            break
        fi
        if [ "$phase_start" -ne 0 ] &&
           (( phase_elapsed >= PHASE_CAP_SECONDS )); then
            result=phase-cap-reached
            break
        fi
        sleep "$POLL_SECONDS"
    done

    capture_logs "$container" "$OUT/$prefix.before-stop.log"
    stop_container "$container"
    capture_logs "$container" "$OUT/$prefix.log"
    local exit_code
    exit_code=$(docker inspect "$container" \
        --format '{{.State.ExitCode}}' 2>/dev/null || echo unknown)
    docker inspect "$container" > "$OUT/$prefix-container.json" 2>&1 || true
    docker rm "$container" >/dev/null 2>&1 || true
    {
        echo "result=$result"
        echo "completed=$completed"
        echo "container_exit_code=$exit_code"
        echo "wall_seconds=$(($(date +%s) - start))"
        echo "phase_seconds=$phase_elapsed"
        echo "cargo_entry_ready=$cargo_ready"
        echo "host_rebuild_lines=$host_rebuild"
        echo "last_progress=$(grep -aoE '[0-9]+/[0-9]+' "$OUT/$prefix.log" | tail -n 1 || true)"
    } > "$OUT/$prefix.meta"
    test "$result" = complete
    test "$completed" -eq 1
    test "$exit_code" = 0
}

run_phase2 "$FULL_CONTAINER" "$(basename "$FULL_IMAGE")" full
# Freeze the successfully completed guest state before any offline validation.
# The checkpoint is immutable; the incremental control always uses a clone.
clone_or_copy "$FULL_IMAGE" "$FULL_CHECKPOINT_IMAGE"
chmod 444 "$FULL_CHECKPOINT_IMAGE"
{
    echo "source=$FULL_IMAGE"
    echo "checkpoint=$FULL_CHECKPOINT_IMAGE"
    echo "bytes=$(file_size "$FULL_CHECKPOINT_IMAGE")"
    echo "sha256=$(sha256_file "$FULL_CHECKPOINT_IMAGE")"
} > "$OUT/full-checkpoint.meta"
require "formal Phase2 reported a failed build" \
    test "$(grep -aEc '^BUILDSTORM_COMPILE mode=multi ok=true elapsed_s=[0-9]+([.][0-9]+)? cores=[1-9][0-9]* bytes=[0-9]+ arch=[A-Za-z0-9_-]+$' "$OUT/full.log" || true)" -eq 1
require "formal Phase2 buildstorm group did not end exactly once" \
    test "$(grep -ac '^#### OS COMP TEST GROUP END buildstorm-glibc ####$' "$OUT/full.log" || true)" -eq 1
require "formal Phase2 phase window did not close" \
    grep -qx 'started=1 completed=1 metric=tb_instruction_budget' "$OUT/full.log"
require "formal Phase2 boundary detector did not close exactly once" \
    grep -Eq '^phase-write-boundary enabled=1 .*read_failures=0 begin=1 end=1 success=1 failure=0 begin_vcpu=[0-9]+ begin_len=28 end_vcpu=[0-9]+ end_len=[1-9][0-9]*$' \
        "$OUT/full.log"
require "formal Phase2 used marker-helper boundaries" \
    grep -qx 'phase-markers syscalls=0 estat=0 restore=0' "$OUT/full.log"
require "formal Phase2 found a syscall trap without a syscall opcode" \
    grep -qx 'syscall-without-opcode=0' "$OUT/full.log"
require "formal Phase2 plugin dump is incomplete" \
    test "$(grep -ac '^========== \[LA-PHASE1\] END ==========' "$OUT/full.log" || true)" -eq 1
validate_phase_accounting "$OUT/full.log" "formal Phase2"
HOST_REBUILD_LINES=$(awk '
    /PHASE1_WARM_REUSE/{seen=1; next}
    /^PHASE2_TOOL_EXEC_OK$/{exit}
    seen && /Compiling /{count++}
    END{print count+0}
' "$OUT/full.log")
require "formal Phase2 rebuilt tg-xtask before the measured window" \
    test "$HOST_REBUILD_LINES" -eq 0
require "formal Phase2 did not pass Cargo's visible xtask freshness check" \
    test "$(grep -ac '^PHASE2_TOOL_EXEC_OK$' "$OUT/full.log" || true)" -eq 1
python3 "$FROZEN_ANALYZER" \
    "$OUT/full.log" "$ELF" "$OUT/full-analysis" "$OUT/plugin-symbols.demangled"

# The immutable completed checkpoint is now a valid incremental control.
# Re-run the same exact boundary once; its phase budget upper-bounds cargo
# checking and shell tail pollution.  Preserve both plugin logs, then remove
# transient images in cleanup.
clone_or_copy "$FULL_CHECKPOINT_IMAGE" "$INCR_IMAGE"
chmod 644 "$INCR_IMAGE"
require "incremental Phase2 clone is not writable" test -w "$INCR_IMAGE"
CURRENT_STAGE=phase2-incremental
RYOS_DOCKER_IMAGE="$DOCKER_IMAGE" bash "$FROZEN_INCREMENTAL_PATCHER" \
    "$INCR_IMAGE" "$OUT/incremental-cache-patch"
INCR_TARGET_REPLACEMENTS=$(sed -n \
    's/^target_replacements=//p' \
    "$OUT/incremental-cache-patch/incremental-cache-patch.meta")
require "incremental cache patch did not report its target replacement count" \
    test -n "$INCR_TARGET_REPLACEMENTS"
require "incremental control still removes architecture target outputs" \
    test "$(grep -Foc ': # keep target cache ' \
        "$OUT/incremental-cache-patch/buildstorm.after.sh" || true)" \
        -eq "$INCR_TARGET_REPLACEMENTS"
require "incremental control still removes tmp/axbuild" \
    test "$(grep -Foc ': # keep axbuild  ' \
        "$OUT/incremental-cache-patch/buildstorm.after.sh" || true)" -eq 1
run_phase2 "$INCR_CONTAINER" "$(basename "$INCR_IMAGE")" incremental
require "incremental control reported a failed build" \
    test "$(grep -aEc '^BUILDSTORM_COMPILE mode=multi ok=true elapsed_s=[0-9]+([.][0-9]+)? cores=[1-9][0-9]* bytes=[0-9]+ arch=[A-Za-z0-9_-]+$' "$OUT/incremental.log" || true)" -eq 1
require "incremental control buildstorm group did not end exactly once" \
    test "$(grep -ac '^#### OS COMP TEST GROUP END buildstorm-glibc ####$' "$OUT/incremental.log" || true)" -eq 1
require "incremental control boundary detector did not close exactly once" \
    grep -Eq '^phase-write-boundary enabled=1 .*read_failures=0 begin=1 end=1 success=1 failure=0 begin_vcpu=[0-9]+ begin_len=28 end_vcpu=[0-9]+ end_len=[1-9][0-9]*$' \
        "$OUT/incremental.log"
require "incremental control phase window did not close" \
    grep -qx 'started=1 completed=1 metric=tb_instruction_budget' \
        "$OUT/incremental.log"
require "incremental control used marker-helper boundaries" \
    grep -qx 'phase-markers syscalls=0 estat=0 restore=0' \
        "$OUT/incremental.log"
require "incremental control found a syscall trap without a syscall opcode" \
    grep -qx 'syscall-without-opcode=0' "$OUT/incremental.log"
require "incremental control plugin dump is incomplete" \
    test "$(grep -ac '^========== \[LA-PHASE1\] END ==========' \
        "$OUT/incremental.log" || true)" -eq 1
validate_phase_accounting "$OUT/incremental.log" "incremental control"
INCR_HOST_REBUILD_LINES=$(awk '
    /PHASE1_WARM_REUSE/{seen=1; next}
    /^PHASE2_TOOL_EXEC_OK$/{exit}
    seen && /Compiling /{count++}
    END{print count+0}
' "$OUT/incremental.log")
require "incremental control rebuilt tg-xtask before the measured window" \
    test "$INCR_HOST_REBUILD_LINES" -eq 0
require "incremental control did not pass Cargo's visible xtask freshness check" \
    test "$(grep -ac '^PHASE2_TOOL_EXEC_OK$' "$OUT/incremental.log" || true)" -eq 1
python3 "$FROZEN_ANALYZER" \
    "$OUT/incremental.log" "$ELF" "$OUT/incremental-analysis" \
    "$OUT/plugin-symbols.demangled"

FULL_BUDGET=$(sed -n 's/^PHASE1_TOTAL budget= *\([0-9][0-9]*\) .*/\1/p' \
    "$OUT/full.log" | tail -n 1)
INCR_BUDGET=$(sed -n 's/^PHASE1_TOTAL budget= *\([0-9][0-9]*\) .*/\1/p' \
    "$OUT/incremental.log" | tail -n 1)
test -n "$FULL_BUDGET"
test -n "$INCR_BUDGET"
require "full Phase2 instruction budget is zero" \
    test "$FULL_BUDGET" -gt 0
require "incremental control instruction budget is zero" \
    test "$INCR_BUDGET" -gt 0
require "incremental control exceeds the full Phase2 budget" \
    test "$INCR_BUDGET" -le "$FULL_BUDGET"
awk -v full="$FULL_BUDGET" -v incremental="$INCR_BUDGET" '
    BEGIN {
        ratio = full ? 100.0 * incremental / full : 0
        print "full_budget=" full
        print "incremental_budget=" incremental
        printf "incremental_upper_bound_pct=%.6f\n", ratio
        print "build_only_lower_bound=" full - incremental
    }
' > "$OUT/control-ratio.meta"
CONTROL_RATIO=$(sed -n 's/^incremental_upper_bound_pct=//p' \
    "$OUT/control-ratio.meta")
echo "LA_PHASE2_CONTROL full=$FULL_BUDGET incremental=$INCR_BUDGET ratio=${CONTROL_RATIO}%"
require "incremental control is at least 2% of the full Phase2 window; full data needs differential analysis before optimization" \
    awk -v full="$FULL_BUDGET" -v incremental="$INCR_BUDGET" \
        'BEGIN { exit !(full > 0 && incremental * 50 < full) }'

awk '
    /^========== \[LA-PHASE1\] per-vCPU ==========/ {capture=1}
    capture {print}
    /^========== \[LA-PHASE1\] END ==========/ {exit}
' "$OUT/full.log" > "$OUT/full-plugin-summary.txt"
awk '
    /^========== \[LA-PHASE1\] per-vCPU ==========/ {capture=1}
    capture {print}
    /^========== \[LA-PHASE1\] END ==========/ {exit}
' "$OUT/incremental.log" > "$OUT/incremental-plugin-summary.txt"

{
    echo "host_rebuild_lines=$HOST_REBUILD_LINES"
    echo "incremental_host_rebuild_lines=$INCR_HOST_REBUILD_LINES"
    echo "full_build_result=$(grep -a '^BUILDSTORM_COMPILE mode=multi ' "$OUT/full.log" | tail -n 1)"
    echo "incremental_build_result=$(grep -a '^BUILDSTORM_COMPILE mode=multi ' "$OUT/incremental.log" | tail -n 1)"
    cat "$OUT/control-ratio.meta"
} >> "$OUT/run.meta"
sha256_list \
    "$KERNEL" "$ELF" "$PLUGIN" "$OUT/la_phase.c" \
    "$OUT/full.log" "$OUT/incremental.log" > "$OUT/SHA256SUMS.final"

CURRENT_STAGE=complete
echo "LA_PHASE2_PLUGIN_OK out=$OUT"
