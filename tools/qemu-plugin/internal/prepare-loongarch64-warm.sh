#!/bin/bash
set -euo pipefail

if [ "$#" -ne 2 ]; then
    echo "usage: $0 SDCARD_LA_PUB_IMG_GZ QUIET_KERNEL_ARTIFACT_DIR" >&2
    exit 2
fi

SOURCE_IMAGE="$(cd "$(dirname "$1")" && pwd)/$(basename "$1")"
ARTIFACT_DIR="$(cd "$2" && pwd)"
SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
BUILD_GUEST="$SCRIPT_DIR/guest-phase1-warm.sh"
CAGENT_GUEST="$SCRIPT_DIR/guest-skip-cagent.sh"
DOCKER_IMAGE="${RYOS_DOCKER_IMAGE:-zhouzhouyi/os-contest:20260510}"
EXPECTED_LA_SOURCE_SHA256="${EXPECTED_LA_SOURCE_SHA256:-cc175200c62f1c6a8b5084c02bf1de6d2b40431ce5c0138fddfe4c71714b23fd}"
EXPECTED_DOCKER_IMAGE_ID="${EXPECTED_DOCKER_IMAGE_ID:-sha256:85dec949df7cef41fd03d30c6ad69f952204540e18d2c62bced9d2e262fef12d}"
RUN_ID="${RUN_ID:-la-phase1-quiet-warm-$(date +%Y%m%d-%H%M%S)}"
LOG_ROOT="${RYOS_LOG_ROOT:-$PWD/la-phase1-warm-runs}"
OUT="$LOG_ROOT/$RUN_ID"
CONTAINER="ryos-$RUN_ID"
SMOKE_CONTAINER="ryos-$RUN_ID-smoke"
KERNEL="$OUT/kernel-la"
CANDIDATE="$OUT/sdcard-la-PHASE1-BUILDING.img"
SMOKE="$OUT/sdcard-la-smoke.img"
MASTER="$OUT/sdcard-la-PHASE1-WARM.img"
CAP_SECONDS=43200
BOOT_TIMEOUT_SECONDS=600
SMOKE_TIMEOUT_SECONDS=1200
POLL_SECONDS=5
REPORT_SECONDS=300
FINALIZED=0
RESULT=initializing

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

for required in "$SOURCE_IMAGE" "$ARTIFACT_DIR/kernel-la" "$ARTIFACT_DIR/os-la.elf" \
                "$BUILD_GUEST" "$CAGENT_GUEST"; do
    if [ ! -s "$required" ]; then
        echo "missing required input: $required" >&2
        exit 1
    fi
done
cmp -s "$ARTIFACT_DIR/kernel-la" "$ARTIFACT_DIR/os-la.elf" || {
    echo "kernel-la and os-la.elf are not the same clean build" >&2
    exit 1
}
gzip -t "$SOURCE_IMAGE"
test "$(sha256_file "$SOURCE_IMAGE")" = "$EXPECTED_LA_SOURCE_SHA256"
ACTUAL_DOCKER_IMAGE_ID=$(docker image inspect "$DOCKER_IMAGE" --format '{{.Id}}' 2>/dev/null) || {
    echo "missing Docker image; run: docker pull --platform linux/amd64 $DOCKER_IMAGE" >&2
    exit 1
}
test "$ACTUAL_DOCKER_IMAGE_ID" = "$EXPECTED_DOCKER_IMAGE_ID"
docker run --rm --platform linux/amd64 \
    -v "$BUILD_GUEST:/input/build.sh:ro" \
    -v "$CAGENT_GUEST:/input/cagent.sh:ro" \
    "$DOCKER_IMAGE" sh -eu -c \
    'sh -n /input/build.sh && sh -n /input/cagent.sh'
for name in "$CONTAINER" "$SMOKE_CONTAINER"; do
    if docker inspect "$name" >/dev/null 2>&1; then
        echo "container already exists: $name" >&2
        exit 1
    fi
done
if [ -e "$OUT" ]; then
    echo "refusing to overwrite run directory: $OUT" >&2
    exit 1
fi
mkdir -p "$OUT"

capture_container() {
    local name="$1"
    local prefix="$2"
    local suffix=".$$.tmp"
    if ! docker logs "$name" >"$prefix.log$suffix" 2>&1 ||
       ! docker logs --timestamps "$name" >"$prefix.timestamped.log$suffix" 2>&1 ||
       ! docker inspect "$name" >"$prefix.container.json$suffix" 2>&1 ||
       ! tr -d '\r' <"$prefix.log$suffix" >"$prefix.normalized.log$suffix" ||
       ! mv "$prefix.log$suffix" "$prefix.log" ||
       ! mv "$prefix.normalized.log$suffix" "$prefix.normalized.log" ||
       ! mv "$prefix.timestamped.log$suffix" "$prefix.timestamped.log" ||
       ! mv "$prefix.container.json$suffix" "$prefix.container.json"; then
        rm -f "$prefix.log$suffix" "$prefix.normalized.log$suffix" \
            "$prefix.timestamped.log$suffix" "$prefix.container.json$suffix"
        return 1
    fi
}

stop_container() {
    local name="$1"
    local running
    local tier_file="$2"
    running=$(docker inspect "$name" --format '{{.State.Running}}' 2>/dev/null || echo false)
    if [ "$running" != true ]; then
        echo already-stopped >"$tier_file"
        return 0
    fi
    echo int >"$tier_file"
    docker kill --signal=INT "$name" >/dev/null 2>&1 || true
    for _ in $(seq 1 180); do
        running=$(docker inspect "$name" --format '{{.State.Running}}' 2>/dev/null || echo false)
        [ "$running" = true ] || return 0
        sleep 1
    done
    echo term >"$tier_file"
    docker kill --signal=TERM "$name" >/dev/null 2>&1 || true
    for _ in $(seq 1 10); do
        running=$(docker inspect "$name" --format '{{.State.Running}}' 2>/dev/null || echo false)
        [ "$running" = true ] || return 0
        sleep 1
    done
    echo kill >"$tier_file"
    docker kill "$name" >/dev/null 2>&1 || true
    for _ in $(seq 1 30); do
        running=$(docker inspect "$name" --format '{{.State.Running}}' 2>/dev/null || echo false)
        [ "$running" = true ] || return 0
        sleep 1
    done
    return 1
}

finalize() {
    local status=$?
    local name
    trap - EXIT HUP INT TERM
    if [ "$FINALIZED" -eq 0 ]; then
        for name in "$CONTAINER" "$SMOKE_CONTAINER"; do
            if docker inspect "$name" >/dev/null 2>&1; then
                capture_container "$name" "$OUT/${name#ryos-}.pre-final" || true
                if stop_container "$name" "$OUT/${name#ryos-}.stop-tier"; then
                    if capture_container "$name" "$OUT/${name#ryos-}.final"; then
                        docker rm "$name" >/dev/null 2>&1 || true
                    fi
                fi
            fi
        done
        {
            echo "result=$RESULT"
            echo "exit_status=$status"
            echo "candidate_preserved=$([ -f "$CANDIDATE" ] && echo 1 || echo 0)"
            echo "master_created=$([ -f "$MASTER" ] && echo 1 || echo 0)"
        } >"$OUT/result.meta.tmp"
        mv "$OUT/result.meta.tmp" "$OUT/result.meta"
    fi
    date '+%Y-%m-%dT%H:%M:%S%z' >"$OUT/end.time.tmp"
    mv "$OUT/end.time.tmp" "$OUT/end.time"
    exit "$status"
}
trap finalize EXIT
trap 'RESULT=interrupted-hup; exit 129' HUP
trap 'RESULT=interrupted-int; exit 130' INT
trap 'RESULT=interrupted-term; exit 143' TERM

cp "$ARTIFACT_DIR/kernel-la" "$KERNEL"
cp "$BUILD_GUEST" "$OUT/buildstorm-warm-quiet.sh"
cp "$CAGENT_GUEST" "$OUT/cagent-skip.sh"
gzip -dc "$SOURCE_IMAGE" >"$CANDIDATE"

docker run --rm --platform linux/amd64 \
    -v "$OUT:/workspace" "$DOCKER_IMAGE" sh -eu -c '
    img=/workspace/sdcard-la-PHASE1-BUILDING.img
    debugfs -R "dump /glibc/cagent_testcode.sh /workspace/cagent-official.sh" \
        "$img" >/workspace/extract.log 2>&1
    debugfs -R "dump /glibc/buildstorm_testcode.sh /workspace/buildstorm-official.sh" \
        "$img" >>/workspace/extract.log 2>&1
    debugfs -w -R "rm /glibc/cagent_testcode.sh" "$img" \
        >/workspace/inject.log 2>&1
    debugfs -w -R "write /workspace/cagent-skip.sh /glibc/cagent_testcode.sh" "$img" \
        >>/workspace/inject.log 2>&1
    debugfs -w -R "set_inode_field /glibc/cagent_testcode.sh mode 0100755" "$img" \
        >>/workspace/inject.log 2>&1
    debugfs -w -R "rm /glibc/buildstorm_testcode.sh" "$img" \
        >>/workspace/inject.log 2>&1
    debugfs -w -R "write /workspace/buildstorm-warm-quiet.sh /glibc/buildstorm_testcode.sh" "$img" \
        >>/workspace/inject.log 2>&1
    debugfs -w -R "set_inode_field /glibc/buildstorm_testcode.sh mode 0100755" "$img" \
        >>/workspace/inject.log 2>&1
    debugfs -w -R "rm /work/tgoskits/.ryos-phase2-host-ready" "$img" \
        >>/workspace/inject.log 2>&1 || true
    debugfs -R "dump /glibc/cagent_testcode.sh /workspace/cagent-verified.sh" "$img" \
        >/workspace/verify.log 2>&1
    debugfs -R "dump /glibc/buildstorm_testcode.sh /workspace/buildstorm-verified.sh" "$img" \
        >>/workspace/verify.log 2>&1
    debugfs -R "stat /glibc/cagent_testcode.sh" "$img" \
        >/workspace/cagent.stat 2>&1
    debugfs -R "stat /glibc/buildstorm_testcode.sh" "$img" \
        >/workspace/buildstorm.stat 2>&1
'
cmp "$OUT/cagent-skip.sh" "$OUT/cagent-verified.sh"
cmp "$OUT/buildstorm-warm-quiet.sh" "$OUT/buildstorm-verified.sh"
grep -Eq 'Mode:[[:space:]]+0755' "$OUT/cagent.stat"
grep -Eq 'Mode:[[:space:]]+0755' "$OUT/buildstorm.stat"

{
    echo "run_id=$RUN_ID"
    echo "purpose=LA Phase1 clean quiet warm image"
    echo "source_image=$SOURCE_IMAGE"
    echo "source_image_sha256=$(sha256_file "$SOURCE_IMAGE")"
    echo "kernel_sha256=$(sha256_file "$KERNEL")"
    echo "elf_sha256=$(sha256_file "$ARTIFACT_DIR/os-la.elf")"
    echo "build_guest_sha256=$(sha256_file "$OUT/buildstorm-warm-quiet.sh")"
    echo "cagent_guest_sha256=$(sha256_file "$OUT/cagent-skip.sh")"
    echo "docker_image_id=$ACTUAL_DOCKER_IMAGE_ID"
    echo "diagnostics=off"
    echo "plugin=off"
    echo "console_capture=progress-and-failure-evidence-only"
    echo "guest_clean=rm-rf-target"
    echo "memory=16G"
    echo "smp=8"
    echo "second_disk=none"
    echo "cap_seconds=$CAP_SECONDS"
    echo "qemu_command=qemu-system-loongarch64 -kernel /work/kernel-la -m 16G -nographic -smp 8 -drive file=/work/sdcard-la-PHASE1-BUILDING.img,if=none,format=raw,id=x0 -device virtio-blk-pci,drive=x0 -no-reboot -device virtio-net-pci,netdev=net0 -netdev user,id=net0 -rtc base=utc"
} >"$OUT/run.meta"
sha256_list "$KERNEL" "$OUT/buildstorm-warm-quiet.sh" \
    "$OUT/cagent-skip.sh" >"$OUT/SHA256SUMS.before"
date '+%Y-%m-%dT%H:%M:%S%z' >"$OUT/start.time"

printf 'epoch\telapsed_s\tstage\tprogress\tcpu\tmemory\tmemory_pct\tpanic\n' \
    >"$OUT/resources.tsv"
START_EPOCH=$(date +%s)
RESULT=phase1-running
docker run -d --name "$CONTAINER" --platform linux/amd64 \
    -v "$OUT:/work" -w /work "$DOCKER_IMAGE" \
    qemu-system-loongarch64 -kernel /work/kernel-la \
    -m 16G -nographic -smp 8 \
    -drive file=/work/sdcard-la-PHASE1-BUILDING.img,if=none,format=raw,id=x0 \
    -device virtio-blk-pci,drive=x0 -no-reboot \
    -device virtio-net-pci,netdev=net0 -netdev user,id=net0 \
    -rtc base=utc >"$OUT/container-id.txt"

READY=0
NEXT_REPORT=0
while true; do
    NOW=$(date +%s)
    ELAPSED=$((NOW - START_EPOCH))
    RUNNING=$(docker inspect "$CONTAINER" --format '{{.State.Running}}' 2>/dev/null || echo false)
    docker logs --tail 3000 "$CONTAINER" 2>&1 | tr -d '\r' >"$OUT/qemu.watch.log.tmp" || true
    mv "$OUT/qemu.watch.log.tmp" "$OUT/qemu.watch.log"
    PROGRESS=$(grep -aoE '[0-9]+/446' "$OUT/qemu.watch.log" | tail -n 1 || true)
    PANIC=0
    if grep -aiqE 'panicked|kernel panic|deadlock detected|recursive.*fault|LA-TRAP-STACK-FATAL' \
            "$OUT/qemu.watch.log"; then
        PANIC=1
        RESULT=phase1-panic
    fi
    if grep -aq '^PHASE1_WARM_READY arch=loongarch64 ' "$OUT/qemu.watch.log"; then
        READY=1
        RESULT=phase1-ready
        STAGE=ready
    elif grep -aq '^PHASE1_WARM_PREP_BEGIN arch=loongarch64$' "$OUT/qemu.watch.log"; then
        STAGE=phase1
    else
        STAGE=boot
    fi
    if (( ELAPSED >= NEXT_REPORT )) || [ "$RUNNING" != true ] ||
       [ "$PANIC" -eq 1 ] || [ "$READY" -eq 1 ]; then
        STATS=$(docker stats --no-stream \
            --format '{{.CPUPerc}}\t{{.MemUsage}}\t{{.MemPerc}}' \
            "$CONTAINER" 2>/dev/null || printf 'stopped\tstopped\tstopped')
        printf '%s\t%s\t%s\t%s\t%s\t%s\n' \
            "$NOW" "$ELAPSED" "$STAGE" "${PROGRESS:-none}" \
            "$STATS" "$PANIC" >>"$OUT/resources.tsv"
        echo "LA_PHASE1_QUIET elapsed=${ELAPSED}s stage=$STAGE progress=${PROGRESS:-none} stats=$STATS panic=$PANIC"
        NEXT_REPORT=$((ELAPSED + REPORT_SECONDS))
    fi
    [ "$PANIC" -eq 0 ] || break
    [ "$READY" -eq 0 ] || break
    if [ "$RUNNING" != true ]; then
        RESULT=phase1-exited-before-ready
        break
    fi
    if [ "$STAGE" = boot ] && [ "$ELAPSED" -ge "$BOOT_TIMEOUT_SECONDS" ]; then
        RESULT=phase1-boot-timeout
        break
    fi
    if [ "$ELAPSED" -ge "$CAP_SECONDS" ]; then
        RESULT=phase1-cap-reached
        break
    fi
    sleep "$POLL_SECONDS"
done

capture_container "$CONTAINER" "$OUT/phase1-running"
stop_container "$CONTAINER" "$OUT/phase1.stop-tier"
capture_container "$CONTAINER" "$OUT/phase1"
docker rm "$CONTAINER" >/dev/null

test "$RESULT" = phase1-ready
test "$READY" -eq 1
test "$(grep -ac '^PHASE1_WARM_READY arch=loongarch64 ' "$OUT/phase1.normalized.log")" -eq 1
test "$(grep -aicE 'panicked|kernel panic|deadlock detected|recursive.*fault|LA-TRAP-STACK-FATAL' "$OUT/phase1.normalized.log" || true)" -eq 0

RESULT=smoke-running
clone_or_copy "$CANDIDATE" "$SMOKE"
SMOKE_START=$(date +%s)
docker run -d --name "$SMOKE_CONTAINER" --platform linux/amd64 \
    -v "$OUT:/work" -w /work "$DOCKER_IMAGE" \
    qemu-system-loongarch64 -kernel /work/kernel-la \
    -m 16G -nographic -smp 8 \
    -drive file=/work/sdcard-la-smoke.img,if=none,format=raw,id=x0 \
    -device virtio-blk-pci,drive=x0 -no-reboot \
    -device virtio-net-pci,netdev=net0 -netdev user,id=net0 \
    -rtc base=utc >"$OUT/smoke-container-id.txt"

SMOKE_OK=0
SMOKE_PHASE2_OK=0
while true; do
    SMOKE_RUNNING=$(docker inspect "$SMOKE_CONTAINER" --format '{{.State.Running}}' 2>/dev/null || echo false)
    docker logs --tail 3000 "$SMOKE_CONTAINER" 2>&1 | tr -d '\r' >"$OUT/smoke.watch.log.tmp" || true
    mv "$OUT/smoke.watch.log.tmp" "$OUT/smoke.watch.log"
    if grep -aiqE 'panicked|kernel panic|LA-TRAP-STACK-FATAL|^PHASE2_TOOL_EXEC_FAIL$' \
            "$OUT/smoke.watch.log"; then
        break
    fi
    if awk '
        /^PHASE1_WARM_REUSE / {seen=1; next}
        /^PHASE2_TOOL_EXEC_OK$/ {exit}
        seen && index($0, "Compiling ") {found=1}
        END {exit !found}
    ' "$OUT/smoke.watch.log"; then
        break
    fi
    if grep -aq '^PHASE2_TOOL_EXEC_OK$' "$OUT/smoke.watch.log"; then
        SMOKE_OK=1
    fi
    if grep -aq '^\[axbuild\] cargo build' "$OUT/smoke.watch.log"; then
        SMOKE_PHASE2_OK=1
        break
    fi
    [ "$SMOKE_RUNNING" = true ] || break
    [ "$(($(date +%s) - SMOKE_START))" -lt "$SMOKE_TIMEOUT_SECONDS" ] || break
    sleep "$POLL_SECONDS"
done

capture_container "$SMOKE_CONTAINER" "$OUT/smoke-running"
stop_container "$SMOKE_CONTAINER" "$OUT/smoke.stop-tier"
capture_container "$SMOKE_CONTAINER" "$OUT/smoke"
docker rm "$SMOKE_CONTAINER" >/dev/null

HOST_REBUILD_LINES=$(awk '
    /^PHASE1_WARM_REUSE / {seen=1; next}
    /^PHASE2_TOOL_EXEC_OK$/ {exit}
    seen && index($0, "Compiling ") {count++}
    END {print count+0}
' "$OUT/smoke.normalized.log")
test "$SMOKE_OK" -eq 1
test "$SMOKE_PHASE2_OK" -eq 1
test "$HOST_REBUILD_LINES" -eq 0
test "$(grep -ac '^PHASE1_WARM_REUSE compiling=0 arch=loongarch64$' "$OUT/smoke.normalized.log")" -eq 1
test "$(grep -ac '^PHASE2_TOOL_EXEC_OK$' "$OUT/smoke.normalized.log")" -eq 1
test "$(grep -ac '^PHASE2_OFFICIAL_EXEC cargo xtask$' "$OUT/smoke.normalized.log")" -eq 1
test "$(grep -aEc 'Running .*target/debug/tg-xtask arceos build' "$OUT/smoke.normalized.log")" -eq 1
test "$(grep -ac '^\[axbuild\] cargo build' "$OUT/smoke.normalized.log")" -ge 1
test "$(grep -aicE 'panicked|kernel panic|LA-TRAP-STACK-FATAL' "$OUT/smoke.normalized.log" || true)" -eq 0
rm -f "$SMOKE"

MASTER_SHA=$(sha256_file "$CANDIDATE")
mv "$CANDIDATE" "$MASTER"
chmod 444 "$MASTER"
{
    echo "run_id=$RUN_ID"
    echo "master=$MASTER"
    echo "master_sha256=$MASTER_SHA"
    echo "source_image_sha256=$(sha256_file "$SOURCE_IMAGE")"
    echo "kernel_sha256=$(sha256_file "$KERNEL")"
    echo "phase1_ready=1"
    echo "phase1_plugin=off"
    echo "phase1_diagnostics=off"
    echo "smoke_direct_phase2=1"
    echo "smoke_cargo_entry=1"
    echo "smoke_phase2_axbuild=1"
    echo "smoke_host_rebuild_lines=0"
    echo "smoke_panic=0"
    echo "fsck_used=false"
} >"$OUT/warm.meta.tmp"
mv "$OUT/warm.meta.tmp" "$OUT/warm.meta"
sha256_list "$MASTER" "$KERNEL" "$OUT/buildstorm-warm-quiet.sh" \
    "$OUT/cagent-skip.sh" >"$OUT/SHA256SUMS.final.tmp"
mv "$OUT/SHA256SUMS.final.tmp" "$OUT/SHA256SUMS.final"

RESULT=finalizing
date '+%Y-%m-%dT%H:%M:%S%z' >"$OUT/end.time.tmp"
mv "$OUT/end.time.tmp" "$OUT/end.time"
{
    echo "result=pass"
    echo "master=$MASTER"
    echo "master_sha256=$MASTER_SHA"
} >"$OUT/result.meta.tmp"
mv "$OUT/result.meta.tmp" "$OUT/result.meta"
trap '' HUP INT TERM
FINALIZED=1
RESULT=pass
trap - EXIT HUP INT TERM
echo "LA_PHASE1_QUIET_WARM_OK master=$MASTER sha256=$MASTER_SHA"
