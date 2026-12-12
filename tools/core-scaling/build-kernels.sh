#!/bin/bash
set -euo pipefail

TOOL_DIR="$(cd "$(dirname "$0")" && pwd)"
# shellcheck source=lib.sh
source "$TOOL_DIR/lib.sh"

validate_cases
record_source_identity
mkdir -p "$LOG_ROOT/kernels" "$LOG_ROOT/build-logs"

build_one() {
    local arch=$1
    local smp=$2
    local target source output log
    case "$arch" in
        rv) target=kernel-rv-test; source=kernel-rv ;;
        la) target=kernel-la-test; source=kernel-la ;;
        *) die "unsupported arch: $arch" ;;
    esac
    output="$(kernel_for_case "$arch" "$smp")"
    log="$LOG_ROOT/build-logs/${arch}-smp${smp}.log"
    test ! -e "$output" || die "refusing to overwrite kernel: $output"
    test ! -e "$log" || die "refusing to overwrite build log: $log"
    {
        echo "BUILD_START_ISO=$(date -u +%Y-%m-%dT%H:%M:%SZ)"
        echo "REPO_HEAD=$(git -C "$REPO_ROOT" rev-parse HEAD)"
        echo "ARCH=$arch"
        echo "SMP=$smp"
        echo "COMMAND=make clean && make $target SMP=$smp CAGENTDIAG=0"
        make -C "$REPO_ROOT" clean
        env -u INFO -u PERF -u DIAG -u HEARTBEAT -u LOCKDEP -u OOPS \
            -u FRAMEDIAG -u LIFECYCLEDIAG -u INTERACTIVE -u FS \
            -u LAZYTLB -u WORK_STEAL -u FORCE_SMP_FEATURE -u THP \
            -u RUSTFLAGS -u CARGO_ENCODED_RUSTFLAGS -u CARGO_TARGET_DIR \
            -u RUSTC_WRAPPER -u SCCACHE -u CARGO_BUILD_JOBS \
            make -C "$REPO_ROOT" "$target" SMP="$smp" CAGENTDIAG=0 \
            PERFDIAG= HEARTBEAT= THP=0
        cp "$REPO_ROOT/$source" "$output"
        chmod a-w "$output"
        echo "KERNEL_SHA256=$(sha256_file "$output")"
        echo "KERNEL_SIZE=$(stat_size "$output")"
        echo "BUILD_END_ISO=$(date -u +%Y-%m-%dT%H:%M:%SZ)"
    } 2>&1 | tee "$log"
    # The current production kernel deliberately uses one SMP implementation
    # for every online-core count and always carries the real virtio network
    # path. AUTOTEST enforces LOG=ERROR directly, so there is no separate
    # `quiet` Cargo feature. Match the current declared production contract
    # and reject every diagnostic feature instead of inheriting the old
    # baseline repository's feature string.
    grep -q 'Kernel features: smp work_steal lazytlb net_outbound net autotest' "$log" || \
        die "production feature set mismatch: $arch SMP=$smp"
    ! grep -qE 'Kernel features:.*(diag|heartbeat|perfdiag|field_probe|field_trace|cagentdiag|lifecycle_diag|self_diag)' "$log" || \
        die "diagnostic feature leaked into production build: $arch SMP=$smp"
}

for spec in $CASES; do
    build_one "${spec%%:*}" "${spec##*:}"
done

for kernel in "$LOG_ROOT"/kernels/kernel-*; do
    printf '%s  %s\n' "$(sha256_file "$kernel")" "$(basename "$kernel")"
done > "$LOG_ROOT/kernels/SHA256SUMS"
