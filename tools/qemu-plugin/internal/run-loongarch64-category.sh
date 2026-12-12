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
    calibration|la8:final-closure-batch|la8:final-closure-recovery|la8:nonheavy-batch|la8:failure-repro-batch|la8:payload-regression-batch|la8:p1-recovery-batch|la8:p1-services|la8:cyclic-regression-batch|p0:functional-small|p0:mount-tmpfs|p0:cyclictest|p0:hackbench|p0:iozone|p0:fio|p0:fsx|\
    p0:stress-batch|p0:stress-cpu|p0:stress-fork|p0:stress-futex|p0:stress-pipe|p0:stress-vm|\
    p0:network|p0:network-regression|p0:cagent-pipeline-probe|p0:cagent-output-diagnostic|p0:core-small-batch|p0:p1-tools-ltp-batch|p0:p1-focused-tools-ltp-batch|p0:p1-debug-regression|p0:p1-ptrace-debug|p0:functional-glibc|p0:functional-musl|p0:functional-both|p0:functional-lua-runtime-glibc|\
    p0:cyclic-single-glibc|p0:benchmark-gap-glibc|p0:benchmark-all-glibc|p0:benchmark-all-musl|p0:benchmark-all-both|p0:remaining-suite|p0:rv8-remaining-suite|p0:ext4-final-regression|p0:lmbench-null-probe|p0:lmbench-read-timeout-probe|p0:lmbench-both|p0:unixbench-both|p0:libctest-musl|p0:ltp-core|\
    p0:lmbench-shell-env|p0:unixbench-shell-probe|p0:tools|p0:ltp-*|p0:netperf-tcp-crr-debug|p0:legacy-*-glibc|p0:legacy-*-musl|\
    p1:all|p1:cagent|p1:tg-xtask-446|p1:tg-xtask-help|p1:tg-xtask-runtime-smoke|p1:arceos-hello-qemu|p1:arceos-fresh-hello-qemu|p1:buildstorm|\
    p2:git|p2:network|p2:remaining|p2:fix-regression|p2:oracle-regression|p2:identity-regression|p2:failure-diagnostic|p2:wget-diagnostic|p2:all|p2:git-network-regression|p2:git-external-official|p2:git-hosted-push) ;;
    *) echo "unsupported workload: $WORKLOAD" >&2; exit 2 ;;
esac
case "$SMP" in ''|*[!0-9]*) echo "SMP must be an integer" >&2; exit 2 ;; esac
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
QEMU_PROFILE="${OBS_LA_PROFILE:-lite}"
case "$FIELD_TRACE" in 0|1) ;; *) echo "OBS_FIELD_TRACE must be 0 or 1" >&2; exit 2 ;; esac
LIFECYCLE_DIAG="${OBS_LIFECYCLE_DIAG:-0}"
case "$LIFECYCLE_DIAG" in 0|1) ;; *) echo "OBS_LIFECYCLE_DIAG must be 0 or 1" >&2; exit 2 ;; esac
case "$QEMU_PROFILE" in none|lite|summary|hotspot|lifecycle|instructions|full) ;;
    *) echo "invalid OBS_LA_PROFILE: $QEMU_PROFILE" >&2; exit 2 ;;
esac

WORKLOAD_ID="$(printf '%s' "$WORKLOAD" | tr ':/' '--')"
RUN_ID="${OBS_RUN_ID:-la${SMP}-${WORKLOAD_ID}-$(date +%Y%m%d-%H%M%S)}"
mkdir -p "$OUTPUT_ROOT"
OUTPUT_ROOT="$(cd "$OUTPUT_ROOT" && pwd)"
OUT="$OUTPUT_ROOT/$RUN_ID"
CONTAINER="ryos-$RUN_ID"
RUN_IMAGE="$OUT/ryos-complete-loongarch64-run.img"
ARTIFACTS="$OUT/artifacts"
PLUGIN_DIR="$OUT/plugin"
PROBE="$SCRIPT_DIR/guest-category-run.sh"
PLUGIN_SOURCE="$SCRIPT_DIR/../plugins/loongarch64_profiler.c"
SSH_AGENT_RELAY_SOURCE="$SCRIPT_DIR/ssh-agent-guest-relay.py"
SSH_AGENT_PROXY_SOURCE="$SCRIPT_DIR/ssh-agent-tcp-proxy.c"
NEED_GITHUB_AGENT=0
case "$WORKLOAD" in la8:final-closure-batch|la8:final-closure-recovery|p2:git-hosted-push) NEED_GITHUB_AGENT=1 ;; esac
NEED_ARCEOS_FIRMWARE=0
case "$WORKLOAD" in p1:arceos-hello-qemu|p1:arceos-fresh-hello-qemu|p1:buildstorm) NEED_ARCEOS_FIRMWARE=1 ;; esac
OVMF_RELEASE=edk2-stable202508-r1
OVMF_ARCHIVE_SHA256=e461e2f0a43092ef9d29996ba0f8c05de097223791c33f5ff61a7e1ea12e6dac
OVMF_CODE_SHA256=419bfa8cdd8b64dadb4053dc8de04ee3ed3f49c33ed1808df1a757d7a4caab99
OVMF_VARS_SHA256=8b634c1e6bd11607850b69111f6c4dbd1583dbbd1460dac72dbacbdc1a4a130a
TEST_SSH_AGENT_PID=
TEST_SSH_AUTH_SOCK=
AGENT_NETWORK="ryos-agent-$RUN_ID"
AGENT_NETWORK_CREATED=0

if [ -e "$OUT" ]; then
    echo "refusing to reuse run directory: $OUT" >&2
    exit 1
fi
test -s "$SOURCE_IMAGE"
test -s "$PROBE"
if [ "$QEMU_PROFILE" != none ]; then test -s "$PLUGIN_SOURCE"; fi
if [ "$NEED_GITHUB_AGENT" -eq 1 ]; then test -s "$SSH_AGENT_RELAY_SOURCE"; fi
docker image inspect "$DOCKER_IMAGE" >/dev/null
if docker inspect "$CONTAINER" >/dev/null 2>&1; then
    echo "container already exists: $CONTAINER" >&2
    exit 1
fi
mkdir -p "$OUT" "$ARTIFACTS"

clone_or_copy() {
    if cp -c -- "$1" "$2" 2>/dev/null; then return 0; fi
    if cp --reflink=auto --sparse=always -- "$1" "$2" 2>/dev/null; then return 0; fi
    cp -- "$1" "$2"
}
sha256_file() { shasum -a 256 "$1" | awk '{print $1}'; }
file_size() { stat -f '%z' "$1"; }
container_running() {
    [ "$(docker inspect "$CONTAINER" --format '{{.State.Running}}' 2>/dev/null || echo false)" = true ]
}
stop_container() {
    if container_running; then
        docker kill --signal=INT "$CONTAINER" >/dev/null 2>&1 || true
        for _ in 1 2 3 4 5 6 7 8 9 10; do container_running || break; sleep 1; done
    fi
    container_running && docker kill "$CONTAINER" >/dev/null 2>&1 || true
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
    if [ -n "$TEST_SSH_AGENT_PID" ]; then
        SSH_AGENT_PID="$TEST_SSH_AGENT_PID" SSH_AUTH_SOCK="$TEST_SSH_AUTH_SOCK" \
            ssh-agent -k >/dev/null 2>&1 || true
    fi
    if [ "$AGENT_NETWORK_CREATED" -eq 1 ]; then
        docker network rm "$AGENT_NETWORK" >/dev/null 2>&1 || true
    fi
    date '+%Y-%m-%dT%H:%M:%S%z' > "$OUT/end.time"
    exit "$status"
}
trap cleanup EXIT
trap 'exit 130' INT
trap 'exit 143' TERM

clone_or_copy "$SOURCE_IMAGE" "$RUN_IMAGE"
test "$(stat -f '%i' "$SOURCE_IMAGE")" != "$(stat -f '%i' "$RUN_IMAGE")"

if [ "$NEED_ARCEOS_FIRMWARE" -eq 1 ]; then
    command -v curl >/dev/null
    command -v tar >/dev/null
    OVMF_CACHE="${OBS_LA_OVMF_CACHE:-$OUTPUT_ROOT/.cache/$OVMF_RELEASE-bin.tar.xz}"
    mkdir -p "$(dirname "$OVMF_CACHE")"
    if [ ! -s "$OVMF_CACHE" ] || [ "$(sha256_file "$OVMF_CACHE")" != "$OVMF_ARCHIVE_SHA256" ]; then
        curl -fL --retry 3 --connect-timeout 20 \
            -o "$OVMF_CACHE.part" \
            "https://gitee.com/zr233/ovmf-prebuilt/releases/download/$OVMF_RELEASE/$OVMF_RELEASE-bin.tar.xz"
        test "$(sha256_file "$OVMF_CACHE.part")" = "$OVMF_ARCHIVE_SHA256"
        mv "$OVMF_CACHE.part" "$OVMF_CACHE"
    fi
    test "$(sha256_file "$OVMF_CACHE")" = "$OVMF_ARCHIVE_SHA256"
    OVMF_MEMBER_ROOT="$OVMF_RELEASE-bin/loongarch64"
    tar -xOf "$OVMF_CACHE" "$OVMF_MEMBER_ROOT/code.fd" > "$OUT/ovmf-code.fd"
    tar -xOf "$OVMF_CACHE" "$OVMF_MEMBER_ROOT/vars.fd" > "$OUT/ovmf-vars.fd"
    test "$(sha256_file "$OUT/ovmf-code.fd")" = "$OVMF_CODE_SHA256"
    test "$(sha256_file "$OUT/ovmf-vars.fd")" = "$OVMF_VARS_SHA256"
    docker run --rm --platform linux/amd64 -v "$OUT:/output" \
        "$DOCKER_IMAGE" sh -eu -c '
        image=/output/ryos-complete-loongarch64-run.img
        root=/opt/ryos-tests/firmware/edk2-stable202508-r1
        debugfs -R "dump $root/code.fd /output/ovmf-existing-code.fd" "$image" >/dev/null 2>&1 || true
        debugfs -R "dump $root/vars.fd /output/ovmf-existing-vars.fd" "$image" >/dev/null 2>&1 || true
        if [ -s /output/ovmf-existing-code.fd ] && [ -s /output/ovmf-existing-vars.fd ]; then
            cmp /output/ovmf-code.fd /output/ovmf-existing-code.fd
            cmp /output/ovmf-vars.fd /output/ovmf-existing-vars.fd
        else
            debugfs -R "stat /opt/ryos-tests/firmware" "$image" >/dev/null 2>&1 ||
                debugfs -w -R "mkdir /opt/ryos-tests/firmware" "$image" >/dev/null 2>&1
            debugfs -R "stat $root" "$image" >/dev/null 2>&1 ||
                debugfs -w -R "mkdir $root" "$image" >/dev/null 2>&1
            debugfs -w -R "write /output/ovmf-code.fd $root/code.fd" "$image" >/dev/null 2>&1
            debugfs -w -R "write /output/ovmf-vars.fd $root/vars.fd" "$image" >/dev/null 2>&1
            repair_rc=0
            e2fsck -fy "$image" >/output/ovmf-image-e2fsck-repair.log 2>&1 || repair_rc=$?
            test "$repair_rc" -le 1
        fi
        e2fsck -fn "$image" >/output/ovmf-image-e2fsck-final.log 2>&1'
fi

if [ "$NEED_GITHUB_AGENT" -eq 1 ]; then
    docker run --rm --platform linux/amd64 \
        -v "$SCRIPT_DIR:/source:ro" -v "$OUT:/output" \
        "$DOCKER_IMAGE" sh -eu -c \
        '/opt/loongarch64-linux-musl-cross/bin/loongarch64-linux-musl-gcc -static -O2 -Wall -Wextra -Werror /source/ssh-agent-tcp-proxy.c -o /output/ssh-agent-tcp-proxy
         debugfs -w -R "write /output/ssh-agent-tcp-proxy /opt/ryos-tests/p2/bin/ssh-agent-tcp-proxy" /output/ryos-complete-loongarch64-run.img >/output/proxy-image-inject.log 2>&1
         debugfs -w -R "set_inode_field /opt/ryos-tests/p2/bin/ssh-agent-tcp-proxy mode 0100755" /output/ryos-complete-loongarch64-run.img >>/output/proxy-image-inject.log 2>&1
         repair_rc=0
         e2fsck -fy /output/ryos-complete-loongarch64-run.img >/output/proxy-image-e2fsck-repair.log 2>&1 || repair_rc=$?
         test "$repair_rc" -le 1
         e2fsck -fn /output/ryos-complete-loongarch64-run.img >/output/proxy-image-e2fsck-final.log 2>&1'
    chmod +x "$OUT/ssh-agent-tcp-proxy"
fi

date '+%Y-%m-%dT%H:%M:%S%z' > "$OUT/build-start.time"
docker run --rm --platform linux/amd64 \
    -v "$REPO_ROOT:/workspace" -w /workspace "$DOCKER_IMAGE" \
    sh -eu -c "
        make setup
        make -f Makefile.sub kernel ARCH=loongarch64 SMP=$SMP \\
            FIELD_PROBE=1 FIELD_TRACE=$FIELD_TRACE LIFECYCLEDIAG=$LIFECYCLE_DIAG PROBE_FILE=/workspace/${PROBE#"$REPO_ROOT/"} \\
            PROBE_ARG=$WORKLOAD
    " > "$OUT/kernel-build.log" 2>&1
date '+%Y-%m-%dT%H:%M:%S%z' > "$OUT/build-end.time"
cp "$REPO_ROOT/target/loongarch64-unknown-none/release/os" "$ARTIFACTS/kernel-la"
cp "$REPO_ROOT/target/loongarch64-unknown-none/release/os" "$ARTIFACTS/os-la.elf"
chmod +x "$ARTIFACTS/kernel-la" "$ARTIFACTS/os-la.elf"
test -s "$ARTIFACTS/kernel-la"

if [ "$QEMU_PROFILE" = none ]; then
    mkdir -p "$PLUGIN_DIR"
    cp "$ARTIFACTS/kernel-la" "$PLUGIN_DIR/kernel-la"
    cp "$ARTIFACTS/os-la.elf" "$PLUGIN_DIR/os-la.elf"
    PLUGIN_ARGS=
else
    AUTOWRITE=1 QEMU_PROFILE="$QEMU_PROFILE" \
        bash "$SCRIPT_DIR/build-loongarch64-plugin.sh" \
            "$PLUGIN_DIR" "$ARTIFACTS" "$PLUGIN_SOURCE" optional
    PLUGIN_ARGS="$(cat "$PLUGIN_DIR/plugin.args")"
    test -n "$PLUGIN_ARGS"
fi

if [ "$NEED_GITHUB_AGENT" -eq 1 ]; then
    IDENTITY_FILE="${OBS_GITHUB_IDENTITY_FILE:-$HOME/.ssh/id_ed25519}"
    test -f "$IDENTITY_FILE"
    eval "$(ssh-agent -s)" >/dev/null
    TEST_SSH_AGENT_PID="$SSH_AGENT_PID"
    TEST_SSH_AUTH_SOCK="$SSH_AUTH_SOCK"
    SSH_ASKPASS_REQUIRE=never ssh-add "$IDENTITY_FILE" </dev/null >/dev/null
    ssh-add -l >"$OUT/ssh-agent-identities.txt"
    cp "$SSH_AGENT_RELAY_SOURCE" "$OUT/ssh-agent-guest-relay.py"
    docker network create --subnet 172.30.222.0/24 "$AGENT_NETWORK" \
        >"$OUT/ssh-agent-network-id.txt"
    AGENT_NETWORK_CREATED=1
fi

if [ -n "${OBS_SOURCE_SHA256:-}" ]; then
    printf '%s' "$OBS_SOURCE_SHA256" | grep -Eq '^[0-9a-fA-F]{64}$'
    SOURCE_SHA="$OBS_SOURCE_SHA256"
    # clone_or_copy has just completed and the guest has not started yet.
    # Avoid rereading 28 GiB for every category when the immutable source hash
    # has already been frozen by the calibration run.
    test "$(file_size "$SOURCE_IMAGE")" = "$(file_size "$RUN_IMAGE")"
    if [ "$NEED_GITHUB_AGENT" -eq 1 ] || [ "$NEED_ARCEOS_FIRMWARE" -eq 1 ]; then
        RUN_SHA="$(sha256_file "$RUN_IMAGE")"
    else
        RUN_SHA="$SOURCE_SHA"
    fi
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
    echo "arch=loongarch64"
    echo "smp=$SMP"
    echo "memory=$QEMU_MEMORY"
    echo "plugin_profile=$QEMU_PROFILE"
    echo "field_trace=$FIELD_TRACE"
    echo "lifecycle_diag=$LIFECYCLE_DIAG"
    echo "source_image=$SOURCE_IMAGE"
    echo "source_image_sha256=$SOURCE_SHA"
    echo "run_image_sha256_before=$RUN_SHA"
    echo "kernel_sha256=$(sha256_file "$PLUGIN_DIR/kernel-la")"
    echo "docker_image=$DOCKER_IMAGE"
    echo "docker_image_id=$(docker image inspect "$DOCKER_IMAGE" --format '{{.Id}}')"
    echo "cap_seconds=$CAP_SECONDS"
    echo "sample_seconds=$SAMPLE_SECONDS"
    echo "report_seconds=$REPORT_SECONDS"
    echo "github_agent_relay=$([ "$NEED_GITHUB_AGENT" -eq 1 ] && echo enabled || echo disabled)"
    echo "arceos_ovmf_release=$([ "$NEED_ARCEOS_FIRMWARE" -eq 1 ] && echo "$OVMF_RELEASE" || echo disabled)"
    echo "arceos_ovmf_archive_sha256=$([ "$NEED_ARCEOS_FIRMWARE" -eq 1 ] && echo "$OVMF_ARCHIVE_SHA256" || echo disabled)"
    if [ "$QEMU_PROFILE" = none ]; then
        echo "qemu=qemu-system-loongarch64 -kernel /run/plugin/kernel-la -m 8G -nographic -smp $SMP no-qemu-plugin"
    else
        echo "qemu=qemu-system-loongarch64 -kernel /run/plugin/kernel-la -m 8G -nographic -smp $SMP -plugin /run/plugin/la_phase.so,... -d plugin"
    fi
} > "$OUT/run.meta"
if [ "$QEMU_PROFILE" = none ]; then
    shasum -a 256 "$PLUGIN_DIR/kernel-la" "$PLUGIN_DIR/os-la.elf" \
        "$PROBE" > "$OUT/SHA256SUMS"
else
    shasum -a 256 "$PLUGIN_DIR/kernel-la" "$PLUGIN_DIR/os-la.elf" \
        "$PLUGIN_DIR/la_phase.so" "$PROBE" > "$OUT/SHA256SUMS"
fi
if [ "$NEED_GITHUB_AGENT" -eq 1 ]; then
    shasum -a 256 "$OUT/ssh-agent-guest-relay.py" "$OUT/ssh-agent-tcp-proxy" \
        "$SSH_AGENT_PROXY_SOURCE" >> "$OUT/SHA256SUMS"
fi
if [ "$NEED_ARCEOS_FIRMWARE" -eq 1 ]; then
    shasum -a 256 "$OUT/ovmf-code.fd" "$OUT/ovmf-vars.fd" >> "$OUT/SHA256SUMS"
fi

printf 'epoch\telapsed_s\tstage\tpass\tfail\tskip\tcpu\tmemory\tmemory_pct\trunning\tpanic\n' > "$OUT/resources.tsv"
QEMU_NETDEV="user,id=net0,hostfwd=tcp::5555-:5555,hostfwd=udp::5555-:5555"
QEMU_ARGS=(qemu-system-loongarch64 -kernel /run/plugin/kernel-la
    -m "$QEMU_MEMORY" -nographic -smp "$SMP"
    -drive file=/run/ryos-complete-loongarch64-run.img,if=none,format=raw,id=x0
    -device virtio-blk-pci,drive=x0 -no-reboot
    -device virtio-net-pci,netdev=net0
    -netdev "$QEMU_NETDEV"
    -rtc base=utc)
if [ "$QEMU_PROFILE" != none ]; then
    QEMU_ARGS+=( -plugin "/run/plugin/la_phase.so,$PLUGIN_ARGS" -d plugin )
fi
if [ "$NEED_GITHUB_AGENT" -eq 1 ]; then
    docker run -d --name "$CONTAINER" --platform linux/amd64 \
        --network "$AGENT_NETWORK" --ip 172.30.222.2 \
        -v "$OUT:/run" -v "$TEST_SSH_AUTH_SOCK:/ssh-agent.sock" \
        -w /run "$DOCKER_IMAGE" \
        sh -eu -c 'python3 /run/ssh-agent-guest-relay.py --listen-host 0.0.0.0 --agent-socket /ssh-agent.sock >>/run/ssh-agent-relay.log 2>&1 & exec "$@"' \
        sh "${QEMU_ARGS[@]}" > "$OUT/container-id.txt"
else
    docker run -d --name "$CONTAINER" --platform linux/amd64 \
        -v "$OUT:/run" -w /run "$DOCKER_IMAGE" \
        "${QEMU_ARGS[@]}" > "$OUT/container-id.txt"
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
    elif grep -aq '^TG_XTASK_446_BEGIN expected_units=446 ' <<<"$TAIL" && \
         [ -n "$LATEST_TG_PROGRESS" ] && \
         ! grep -aq '^TG_XTASK_446_OK ' <<<"$TAIL"; then
        STAGE="tg-xtask-$LATEST_TG_PROGRESS"
    elif grep -aqE '^\[(RYOS-(TEST|CASE|LIBCTEST)|CASE|LTP) BEGIN\]' <<<"$TAIL"; then
        STAGE="$(grep -aE '^\[(RYOS-(TEST|CASE|LIBCTEST)|CASE|LTP) BEGIN\]' <<<"$TAIL" | tail -1 | sed -E 's/^\[(RYOS-(TEST|CASE|LIBCTEST)|CASE|LTP) BEGIN\][[:space:]]*//' | tr '[:space:]' '_')"
    elif grep -aq '^\[RYOS-OBS BEGIN\]' <<<"$TAIL"; then STAGE=check
    else STAGE=boot
    fi
    PANIC=0
    if grep -aiqE 'Panicked at|kernel panic|deadlock detected|recursive.*fault|LA-TRAP-STACK-FATAL|CINPHAL.*failure: true' <<<"$TAIL"; then
        PANIC=1
        RESULT=panic
    fi
    STATS="$(docker stats --no-stream --format '{{.CPUPerc}}\t{{.MemUsage}}\t{{.MemPerc}}' "$CONTAINER" 2>/dev/null || printf '%s\t%s\t%s' NA NA NA)"
    CPU="$(cut -f1 <<<"$STATS")"
    MEMORY="$(cut -f2 <<<"$STATS")"
    MEMORY_PCT="$(cut -f3 <<<"$STATS")"
    printf '%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\t%s\n' \
        "$NOW" "$ELAPSED" "$STAGE" "$PASS" "$FAIL" "$SKIP" "$CPU" "$MEMORY" "$MEMORY_PCT" "$RUNNING" "$PANIC" >> "$OUT/resources.tsv"
    if [ "$ELAPSED" -ge "$NEXT_REPORT" ]; then
        printf '[OBS-MONITOR] arch=loongarch64 smp=%s workload=%s elapsed_s=%s stage=%s pass=%s fail=%s skip=%s cpu=%s memory=%s panic=%s running=%s\n' \
            "$SMP" "$WORKLOAD" "$ELAPSED" "$STAGE" "$PASS" "$FAIL" "$SKIP" "$CPU" "$MEMORY" "$PANIC" "$RUNNING"
        NEXT_REPORT=$((NEXT_REPORT + REPORT_SECONDS))
    fi
    [ "$PANIC" -eq 0 ] || break
    if [ "$RUNNING" != true ]; then RESULT=exited; break; fi
    if [ "$ELAPSED" -ge "$CAP_SECONDS" ]; then RESULT=timeout; break; fi
    sleep "$SAMPLE_SECONDS"
done

docker logs "$CONTAINER" > "$OUT/qemu.snapshot.log" 2>&1 || true
container_running && stop_container
docker logs "$CONTAINER" > "$OUT/qemu.log" 2>&1 || true
docker inspect "$CONTAINER" > "$OUT/container-final.json" 2>&1 || true
EXIT_CODE="$(docker inspect "$CONTAINER" --format '{{.State.ExitCode}}' 2>/dev/null || echo 255)"
BEGIN_COUNT="$(grep -ac '^\[RYOS-OBS BEGIN\]' "$OUT/qemu.log" || true)"
END_COUNT="$(grep -ac '^\[RYOS-OBS END\]' "$OUT/qemu.log" || true)"
CASE_FAIL_COUNT="$(grep -acE '^\[(RYOS-(TEST|CASE|LIBCTEST)|CASE|LTP|TOOLS) FAIL\]|^\[(RYOS-(TEST|LIBCTEST)|P1) ERROR\]|^\[LTP MISSING\]' "$OUT/qemu.log" || true)"
BOUNDARY="$(grep -a '^phase-write-boundary ' "$OUT/qemu.log" | tail -1 || true)"
PHASE_STATE="$(grep -a '^started=.*metric=tb_instruction_budget$' "$OUT/qemu.log" | tail -1 || true)"
{
    echo "result=$RESULT"
    echo "container_exit_code=$EXIT_CODE"
    echo "begin_count=$BEGIN_COUNT"
    echo "end_count=$END_COUNT"
    echo "case_fail_count=$CASE_FAIL_COUNT"
    echo "phase_state=$PHASE_STATE"
    echo "phase_write_boundary=$BOUNDARY"
} > "$OUT/result.meta"

if [ "$QEMU_PROFILE" = none ]; then
    :
elif [ "$QEMU_PROFILE" = lite ]; then
    python3 "$SCRIPT_DIR/analyze-loongarch64.py" --lite \
        "$OUT/qemu.log" "$PLUGIN_DIR/os-la.elf" "$OUT/analysis" \
        "$PLUGIN_DIR/plugin-symbols.demangled"
else
    python3 "$SCRIPT_DIR/analyze-loongarch64.py" \
        "$OUT/qemu.log" "$PLUGIN_DIR/os-la.elf" "$OUT/analysis" \
        "$PLUGIN_DIR/plugin-symbols.demangled"
fi

test "$BEGIN_COUNT" -eq 1
test "$END_COUNT" -eq 1
test "$CASE_FAIL_COUNT" -eq 0
test "$EXIT_CODE" -eq 0
if [ "$QEMU_PROFILE" != none ]; then
    test "$PHASE_STATE" = 'started=1 completed=1 metric=tb_instruction_budget'
    grep -Eq '^phase-write-boundary enabled=1 .*read_failures=0 begin=1 end=1 success=1 failure=0 ' <<<"$BOUNDARY"
    grep -q '^========== \[LA-PHASE1\] END ==========$' "$OUT/qemu.log"
fi
grep -q "^\[RYOS-OBS END\] id=$WORKLOAD .* rc=0$" "$OUT/qemu.log"
echo "OBS_RUN_OK workload=$WORKLOAD out=$OUT"
