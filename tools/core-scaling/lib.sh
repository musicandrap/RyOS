#!/bin/bash

set -euo pipefail

TOOL_DIR="$(cd "$(dirname "${BASH_SOURCE[0]}")" && pwd)"
REPO_ROOT="${RYOS_REPO_ROOT:-$(cd "$TOOL_DIR/../.." && pwd)}"
LOG_ROOT="${RYOS_LOG_DIR:?set RYOS_LOG_DIR to a new experiment directory}"
RV_IMAGE_INPUT="${RYOS_RV_IMAGE:?set RYOS_RV_IMAGE to the official RV .img or compressed image}"
LA_IMAGE_INPUT="${RYOS_LA_IMAGE:?set RYOS_LA_IMAGE to the official LA .img or compressed image}"
DOCKER_IMAGE="${RYOS_DOCKER_IMAGE:-zhouzhouyi/os-contest:20260510}"
MEMORY=8G
SAMPLE_SECONDS=5
MAX_SAMPLE_GAP_SECONDS=30
CASES="${RYOS_CASES:-rv:8 la:8 rv:4 la:4 rv:2 la:2 rv:1 la:1}"

die() {
    echo "core-scaling: $*" >&2
    exit 1
}

require_command() {
    command -v "$1" >/dev/null 2>&1 || die "missing command: $1"
}

require_file() {
    test -s "$1" || die "missing or empty file: $1"
}

validate_case() {
    case "$1" in
        rv:1|rv:2|rv:4|rv:8|la:1|la:2|la:4|la:8) ;;
        *) die "unsupported case '$1'; allowed: rv|la with 1, 2, 4 or 8 vCPU" ;;
    esac
}

validate_cases() {
    local spec
    for spec in $CASES; do
        validate_case "$spec"
    done
}

sha256_file() {
    if command -v sha256sum >/dev/null 2>&1; then
        sha256sum "$1" | awk '{print $1}'
    else
        shasum -a 256 "$1" | awk '{print $1}'
    fi
}

available_bytes() {
    df -Pk "$1" | awk 'NR == 2 { print $4 * 1024 }'
}

uncompressed_size() {
    case "$1" in
        # gzip stores ISIZE modulo 2^32, so `gzip -l` under-reports these
        # 14 GiB public images.  Their observed compression ratio is below
        # 7:1; reserve eight times the compressed size before extraction.
        *.gz) echo $(( $(stat_size "$1") * 8 )) ;;
        *.xz) xz --robot --list "$1" | awk -F'\t' '$1 == "totals" { print $5 }' ;;
        *.zst|*.zstd) zstd -lv "$1" 2>&1 | awk '/Decompressed Size:/ {gsub(/[^0-9]/,"",$3); print $3; exit}' ;;
        *) stat_size "$1" ;;
    esac
}

stat_size() {
    if stat -f '%z' "$1" >/dev/null 2>&1; then
        stat -f '%z' "$1"
    else
        stat -c '%s' "$1"
    fi
}

materialize_image() {
    local source=$1
    local output=$2
    require_file "$source"
    test ! -e "$output" || return 0
    mkdir -p "$(dirname "$output")"
    test ! -e "$output.tmp" || die "stale partial image exists: $output.tmp"
    if ! case "$source" in
        *.gz) gzip -dc "$source" > "$output.tmp" ;;
        *.xz) xz -dc "$source" > "$output.tmp" ;;
        *.zst|*.zstd) zstd -dc "$source" > "$output.tmp" ;;
        *) fresh_clone "$source" "$output.tmp" ;;
    esac; then
        rm -f "$output.tmp"
        die "failed to materialize image: $source"
    fi
    test -s "$output.tmp" || die "materialized image is empty: $source"
    chmod a-w "$output.tmp"
    mv "$output.tmp" "$output"
}

fresh_clone() {
    local source=$1
    local output=$2
    test ! -e "$output" || die "refusing to overwrite clone: $output"
    if cp -c "$source" "$output" 2>/dev/null; then
        return
    fi
    if cp --reflink=auto "$source" "$output" 2>/dev/null; then
        return
    fi
    cp "$source" "$output"
}

master_for_arch() {
    case "$1" in
        rv) echo "$LOG_ROOT/masters/sdcard-rv-pub.img" ;;
        la) echo "$LOG_ROOT/masters/sdcard-la-pub.img" ;;
        *) die "unsupported arch: $1" ;;
    esac
}

input_for_arch() {
    case "$1" in
        rv) echo "$RV_IMAGE_INPUT" ;;
        la) echo "$LA_IMAGE_INPUT" ;;
        *) die "unsupported arch: $1" ;;
    esac
}

kernel_for_case() {
    echo "$LOG_ROOT/kernels/kernel-$1-smp$2"
}

record_source_identity() {
    mkdir -p "$LOG_ROOT"
    if [ -f "$LOG_ROOT/source-identity.env" ]; then
        local recorded_rv_path recorded_la_path recorded_head recorded_docker_id
        local current_head current_docker_id current_status current_diff
        recorded_rv_path=$(awk -F= '$1 == "RV_IMAGE_INPUT" {sub(/^[^=]*=/, ""); print}' "$LOG_ROOT/source-identity.env")
        recorded_la_path=$(awk -F= '$1 == "LA_IMAGE_INPUT" {sub(/^[^=]*=/, ""); print}' "$LOG_ROOT/source-identity.env")
        recorded_head=$(awk -F= '$1 == "REPO_HEAD" {print $2}' "$LOG_ROOT/source-identity.env")
        recorded_docker_id=$(awk -F= '$1 == "DOCKER_IMAGE_ID" {print $2}' "$LOG_ROOT/source-identity.env")
        current_head=$(git -C "$REPO_ROOT" rev-parse HEAD)
        current_docker_id=$(docker image inspect "$DOCKER_IMAGE" --format '{{.Id}}')
        test "$recorded_rv_path" = "$RV_IMAGE_INPUT" || \
            die "RYOS_LOG_DIR is already bound to a different RV image path"
        test "$recorded_la_path" = "$LA_IMAGE_INPUT" || \
            die "RYOS_LOG_DIR is already bound to a different LA image path"
        test "$(awk -F= '$1 == "RV_IMAGE_INPUT_SHA256" {print $2}' "$LOG_ROOT/source-identity.env")" = \
            "$(sha256_file "$RV_IMAGE_INPUT")" || die "RV image content changed after experiment lock"
        test "$(awk -F= '$1 == "LA_IMAGE_INPUT_SHA256" {print $2}' "$LOG_ROOT/source-identity.env")" = \
            "$(sha256_file "$LA_IMAGE_INPUT")" || die "LA image content changed after experiment lock"
        test "$recorded_head" = "$current_head" || die "repository HEAD changed after experiment lock"
        test "$recorded_docker_id" = "$current_docker_id" || die "Docker image ID changed after experiment lock"
        test "$(awk -F= '$1 == "REPO_ROOT" {sub(/^[^=]*=/, ""); print}' "$LOG_ROOT/source-identity.env")" = \
            "$REPO_ROOT" || die "repository path changed after experiment lock"
        test "$(awk -F= '$1 == "DOCKER_IMAGE" {sub(/^[^=]*=/, ""); print}' "$LOG_ROOT/source-identity.env")" = \
            "$DOCKER_IMAGE" || die "Docker image name changed after experiment lock"
        test "$(awk -F= '$1 == "MEMORY" {print $2}' "$LOG_ROOT/source-identity.env")" = \
            "$MEMORY" || die "guest memory changed after experiment lock"
        test "$(awk -F= '$1 == "CASES" {sub(/^[^=]*=/, ""); print}' "$LOG_ROOT/source-identity.env")" = \
            "$CASES" || die "case matrix changed after experiment lock"
        test "$(awk -F= '$1 == "SAMPLE_SECONDS" {print $2}' "$LOG_ROOT/source-identity.env")" = \
            "$SAMPLE_SECONDS" || die "resource sample interval changed after experiment lock"
        while read -r expected filename; do
            test "$(sha256_file "$TOOL_DIR/$filename")" = "$expected" || \
                die "core-scaling tool changed after experiment lock: $filename"
        done < "$LOG_ROOT/tool-SHA256SUMS"
        current_status="$LOG_ROOT/.source-worktree.status.current"
        current_diff="$LOG_ROOT/.source-worktree.diff.current"
        git -C "$REPO_ROOT" status --short > "$current_status"
        git -C "$REPO_ROOT" diff --binary > "$current_diff"
        cmp -s "$LOG_ROOT/source-worktree.status" "$current_status" || {
            rm -f "$current_status" "$current_diff"
            die "repository worktree status changed after experiment lock"
        }
        cmp -s "$LOG_ROOT/source-worktree.diff" "$current_diff" || {
            rm -f "$current_status" "$current_diff"
            die "repository worktree diff changed after experiment lock"
        }
        rm -f "$current_status" "$current_diff"
        return 0
    fi
    if find "$LOG_ROOT" -mindepth 1 -maxdepth 1 -print -quit | grep -q .; then
        die "RYOS_LOG_DIR is not empty and has no experiment identity"
    fi
    local docker_id
    docker_id=$(docker image inspect "$DOCKER_IMAGE" --format '{{.Id}}')
    {
        echo "CAPTURED_ISO=$(date -u +%Y-%m-%dT%H:%M:%SZ)"
        echo "REPO_ROOT=$REPO_ROOT"
        echo "REPO_HEAD=$(git -C "$REPO_ROOT" rev-parse HEAD)"
        echo "DOCKER_IMAGE=$DOCKER_IMAGE"
        echo "DOCKER_IMAGE_ID=$docker_id"
        echo "RV_IMAGE_INPUT=$RV_IMAGE_INPUT"
        echo "RV_IMAGE_INPUT_SHA256=$(sha256_file "$RV_IMAGE_INPUT")"
        echo "LA_IMAGE_INPUT=$LA_IMAGE_INPUT"
        echo "LA_IMAGE_INPUT_SHA256=$(sha256_file "$LA_IMAGE_INPUT")"
        echo "MEMORY=$MEMORY"
        echo "CASES=$CASES"
        echo "SAMPLE_SECONDS=$SAMPLE_SECONDS"
        echo "MODE=quiet-bare-no-plugin-no-probe"
    } > "$LOG_ROOT/source-identity.env.tmp"
    mv "$LOG_ROOT/source-identity.env.tmp" "$LOG_ROOT/source-identity.env"
    git -C "$REPO_ROOT" status --short > "$LOG_ROOT/source-worktree.status"
    git -C "$REPO_ROOT" diff --binary > "$LOG_ROOT/source-worktree.diff"
    for tool in "$TOOL_DIR"/README.md "$TOOL_DIR"/analyze.py "$TOOL_DIR"/*.sh; do
        printf '%s  %s\n' "$(sha256_file "$tool")" "$(basename "$tool")"
    done > "$LOG_ROOT/tool-SHA256SUMS"
}

prepare_masters() {
    local required available
    mkdir -p "$LOG_ROOT/masters"
    required=0
    if [ ! -e "$LOG_ROOT/masters/sdcard-rv-pub.img" ]; then
        required=$(( required + $(uncompressed_size "$RV_IMAGE_INPUT") ))
    fi
    if [ ! -e "$LOG_ROOT/masters/sdcard-la-pub.img" ]; then
        required=$(( required + $(uncompressed_size "$LA_IMAGE_INPUT") ))
    fi
    available=$(available_bytes "$LOG_ROOT")
    if [ "$required" -gt 0 ]; then
        test "$available" -gt "$required" || die "insufficient free space to materialize masters"
    fi
    materialize_image "$RV_IMAGE_INPUT" "$LOG_ROOT/masters/sdcard-rv-pub.img"
    materialize_image "$LA_IMAGE_INPUT" "$LOG_ROOT/masters/sdcard-la-pub.img"
    if [ ! -f "$LOG_ROOT/masters/SHA256SUMS" ]; then
        {
            printf '%s  %s\n' "$(sha256_file "$LOG_ROOT/masters/sdcard-rv-pub.img")" sdcard-rv-pub.img
            printf '%s  %s\n' "$(sha256_file "$LOG_ROOT/masters/sdcard-la-pub.img")" sdcard-la-pub.img
        } > "$LOG_ROOT/masters/SHA256SUMS"
    fi
    test "$(sha256_file "$LOG_ROOT/masters/sdcard-rv-pub.img")" = \
        "$(master_sha_for_arch rv)" || die "RV master checksum mismatch"
    test "$(sha256_file "$LOG_ROOT/masters/sdcard-la-pub.img")" = \
        "$(master_sha_for_arch la)" || die "LA master checksum mismatch"
    test ! -w "$LOG_ROOT/masters/sdcard-rv-pub.img" || die "RV master must be read-only"
    test ! -w "$LOG_ROOT/masters/sdcard-la-pub.img" || die "LA master must be read-only"
}

master_sha_for_arch() {
    local filename
    filename="sdcard-$1-pub.img"
    awk -v name="$filename" '$2 == name {print $1}' "$LOG_ROOT/masters/SHA256SUMS"
}

validate_kernel_assets() {
    local spec arch smp
    for spec in $CASES; do
        arch=${spec%%:*}
        smp=${spec##*:}
        require_file "$(kernel_for_case "$arch" "$smp")"
    done
    require_file "$LOG_ROOT/kernels/SHA256SUMS"
    while read -r expected filename; do
        test "$(sha256_file "$LOG_ROOT/kernels/$filename")" = "$expected" || \
            die "kernel checksum mismatch: $filename"
    done < "$LOG_ROOT/kernels/SHA256SUMS"
}

qemu_command_text() {
    local arch=$1
    local smp=$2
    if [ "$arch" = rv ]; then
        printf '%s\n' "qemu-system-riscv64 -machine virt -kernel /run/kernel-rv-smp${smp} -m $MEMORY -nographic -smp $smp -bios default -drive file=/run/sdcard.img,if=none,format=raw,id=x0 -device virtio-blk-device,drive=x0,bus=virtio-mmio-bus.0 -no-reboot -device virtio-net-device,netdev=net -netdev user,id=net -rtc base=utc"
    else
        printf '%s\n' "qemu-system-loongarch64 -kernel /run/kernel-la-smp${smp} -m $MEMORY -nographic -smp $smp -drive file=/run/sdcard.img,if=none,format=raw,id=x0 -device virtio-blk-pci,drive=x0 -no-reboot -device virtio-net-pci,netdev=net0 -netdev user,id=net0 -rtc base=utc"
    fi
}

start_qemu_container() {
    local arch=$1
    local smp=$2
    local run_dir=$3
    local container=$4
    if [ "$arch" = rv ]; then
        docker run -d --name "$container" --platform linux/amd64 \
            -v "$run_dir:/run" -w /run "$DOCKER_IMAGE" \
            qemu-system-riscv64 -machine virt \
            -kernel "/run/kernel-rv-smp${smp}" \
            -m "$MEMORY" -nographic -smp "$smp" -bios default \
            -drive file=/run/sdcard.img,if=none,format=raw,id=x0 \
            -device virtio-blk-device,drive=x0,bus=virtio-mmio-bus.0 \
            -no-reboot -device virtio-net-device,netdev=net \
            -netdev user,id=net -rtc base=utc >/dev/null
    else
        docker run -d --name "$container" --platform linux/amd64 \
            -v "$run_dir:/run" -w /run "$DOCKER_IMAGE" \
            qemu-system-loongarch64 \
            -kernel "/run/kernel-la-smp${smp}" \
            -m "$MEMORY" -nographic -smp "$smp" \
            -drive file=/run/sdcard.img,if=none,format=raw,id=x0 \
            -device virtio-blk-pci,drive=x0 -no-reboot \
            -device virtio-net-pci,netdev=net0 \
            -netdev user,id=net0 -rtc base=utc >/dev/null
    fi
}
