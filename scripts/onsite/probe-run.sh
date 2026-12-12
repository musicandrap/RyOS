#!/usr/bin/env bash

# 可直接填写多个任务；每项格式：
# 架构|官方母盘(.img/.img.xz/.img.gz)|探针脚本|SMP|内存|超时秒
PROBE_CASES=(
    # "rv|../2026OSImage-Pub/alpine-linux-riscv64-ext4fs.img.xz|scripts/probes/network.sh|8|16G|600"
)

DOCKER_IMAGE="${DOCKER_IMAGE:-zhouzhouyi/os-contest:20260510}"
DEFAULT_TIMEOUT="${PROBE_TIMEOUT:-600}"
KEEP_RUN_IMAGE="${KEEP_RUN_IMAGE:-0}"
PROBE_NETLAB="${PROBE_NETLAB:-0}"
PROBE_VERBOSE="${PROBE_VERBOSE:-0}"
PROBE_HOSTFWD_MODE="${PROBE_HOSTFWD_MODE:-http}"

set -euo pipefail

usage() {
    cat <<'EOF'
用法：
  scripts/onsite/probe-run.sh ARCH IMAGE PROBE [SMP] [MEM] [TIMEOUT]
  scripts/onsite/probe-run.sh              # 使用顶部 PROBE_CASES

ARCH 只能是 rv、riscv64、la 或 loongarch64。IMAGE 支持 .img、.img.xz、.img.gz。
相对路径以调用本脚本时的目录为准。每次运行都会：
  1. 校验母盘和探针；
  2. 创建临时运行盘，不让 QEMU 接触母盘；
  3. 在竞赛 Docker 中彻底 clean、构建并按单盘拓扑启动；
  4. 保存命令、SHA-256、起止时间、返回码和完整串口输出；
  5. 删除临时运行盘（KEEP_RUN_IMAGE=1 时保留）。

可用环境变量：
  DOCKER_IMAGE       Docker 镜像名
  PROBE_TIMEOUT      默认超时秒数
  RYOS_LOG_ROOT      日志根目录
  KEEP_RUN_IMAGE=1   将本轮运行盘保留到日志目录
  PROBE_NETLAB=1     启动离线 HTTP、DNS、Git 与反向 hostfwd 测试端点
  PROBE_VERBOSE=1    启用内核 INFO 日志（仅根因诊断，常规兼容性测试保持 0）
  PROBE_HOSTFWD_MODE hostfwd 校验方式：http（默认）、ssh 或 off
EOF
}

die() {
    printf '错误：%s\n' "$*" >&2
    exit 2
}

for required_command in docker git tee; do
    command -v "$required_command" >/dev/null 2>&1 || die "缺少命令：$required_command"
done
case "$KEEP_RUN_IMAGE" in 0|1) ;; *) die "KEEP_RUN_IMAGE 只能是 0 或 1" ;; esac
case "$PROBE_NETLAB" in 0|1) ;; *) die "PROBE_NETLAB 只能是 0 或 1" ;; esac
case "$PROBE_VERBOSE" in 0|1) ;; *) die "PROBE_VERBOSE 只能是 0 或 1" ;; esac
case "$PROBE_HOSTFWD_MODE" in http|ssh|off) ;; *) die "PROBE_HOSTFWD_MODE 只能是 http、ssh 或 off" ;; esac

script_dir="$(cd "$(dirname "$0")" && pwd -P)"
repo_root="$(cd "$script_dir/../.." && pwd -P)"
launch_dir="$(pwd -P)"

if [ -n "${RYOS_LOG_ROOT:-}" ]; then
    log_root="$RYOS_LOG_ROOT"
elif [ -d "$repo_root/../工作空间/测试日志" ]; then
    log_root="$repo_root/../工作空间/测试日志/现场赛兼容性"
else
    log_root="$repo_root/logs/onsite-probe"
fi

absolute_path() {
    local input="$1" directory base
    case "$input" in
        /*) ;;
        *) input="$launch_dir/$input" ;;
    esac
    directory="$(dirname "$input")"
    base="$(basename "$input")"
    [ -d "$directory" ] || return 1
    directory="$(cd "$directory" && pwd -P)"
    printf '%s/%s\n' "$directory" "$base"
}

sha256_file() {
    if command -v sha256sum >/dev/null 2>&1; then
        sha256sum "$1" | awk '{print $1}'
    else
        shasum -a 256 "$1" | awk '{print $1}'
    fi
}

cleanup_dir=""
container_name=""
monitor_pid=""
cleanup() {
    if [ -n "$monitor_pid" ]; then
        kill "$monitor_pid" 2>/dev/null || true
        wait "$monitor_pid" 2>/dev/null || true
        monitor_pid=""
    fi
    if [ -n "$container_name" ]; then
        docker rm -f "$container_name" >/dev/null 2>&1 || true
        container_name=""
    fi
    case "$cleanup_dir" in
        "${TMPDIR:-/tmp}"/ryos-field-probe.*)
            [ ! -d "$cleanup_dir" ] || rm -rf -- "$cleanup_dir"
            ;;
    esac
}
trap cleanup EXIT HUP INT TERM

prepare_image() {
    local source="$1" destination="$2"
    case "$source" in
        *.img.xz)
            command -v xz >/dev/null 2>&1 || die "缺少 xz，无法解压 $source"
            xz -dc -- "$source" > "$destination"
            ;;
        *.img.gz)
            command -v gzip >/dev/null 2>&1 || die "缺少 gzip，无法解压 $source"
            gzip -dc -- "$source" > "$destination"
            ;;
        *.img)
            if cp -c "$source" "$destination" 2>/dev/null; then
                :
            elif cp --reflink=auto -- "$source" "$destination" 2>/dev/null; then
                :
            else
                cp "$source" "$destination"
            fi
            ;;
        *) die "IMAGE 只支持 .img、.img.xz 或 .img.gz：$source" ;;
    esac
}

run_case() {
    local arch_input="$1" image_input="$2" probe_input="$3"
    local smp_input="${4:-}" mem_input="${5:-}" timeout_input="${6:-$DEFAULT_TIMEOUT}"
    local arch target image_var default_smp default_mem
    case "$arch_input" in
        rv|riscv64)
            arch=rv; target=probe-rv; image_var=RV_IMG; default_smp=8; default_mem=16G ;;
        la|loongarch64)
            arch=la; target=probe-la; image_var=LA_IMG; default_smp=8; default_mem=16G ;;
        *) die "未知架构：$arch_input" ;;
    esac
    local smp="${smp_input:-$default_smp}" mem="${mem_input:-$default_mem}"
    case "$smp" in ''|*[!0-9]*) die "SMP 必须是整数：$smp" ;; esac
    case "$timeout_input" in ''|*[!0-9]*) die "TIMEOUT 必须是整数：$timeout_input" ;; esac
    case "$mem" in
        *[!0-9KMGkmg]*) die "MEM 格式无效：$mem" ;;
        *[KMGkmg]) ;;
        *) die "MEM 必须带 K/M/G 单位：$mem" ;;
    esac
    [ "$smp" -ge 1 ] && [ "$smp" -le 16 ] || die "SMP 必须在 1..16"
    [ "$timeout_input" -gt 0 ] || die "TIMEOUT 必须大于 0"

    local image_path probe_path
    image_path="$(absolute_path "$image_input")" || die "无法解析镜像路径：$image_input"
    probe_path="$(absolute_path "$probe_input")" || die "无法解析探针路径：$probe_input"
    [ -f "$image_path" ] || die "镜像不存在：$image_path"
    [ -f "$probe_path" ] || die "探针不存在：$probe_path"
    local probe_bytes
    probe_bytes="$(wc -c < "$probe_path" | tr -d ' ')"
    [ "$probe_bytes" -gt 0 ] || die "探针为空：$probe_path"
    [ "$probe_bytes" -le 65536 ] || die "探针超过 64 KiB：$probe_bytes bytes"

    local stamp run_id run_dir log_file metadata_file
    stamp="$(date '+%Y%m%d-%H%M%S')"
    run_id="${arch}-$(basename "$probe_path" .sh)-$stamp"
    run_dir="$log_root/$run_id"
    mkdir -p "$run_dir"
    log_file="$run_dir/console.log"
    metadata_file="$run_dir/metadata.txt"

    cleanup_dir="$(mktemp -d "${TMPDIR:-/tmp}/ryos-field-probe.XXXXXX")"
    local run_image="$cleanup_dir/rootfs.img"
    local image_hash probe_hash git_head start_time end_time
    image_hash="$(sha256_file "$image_path")"
    probe_hash="$(sha256_file "$probe_path")"
    git_head="$(git -C "$repo_root" rev-parse HEAD 2>/dev/null || printf unknown)"
    start_time="$(date '+%Y-%m-%d %H:%M:%S %z')"

    printf '[probe-run] preparing fresh run image from %s\n' "$image_path"
    prepare_image "$image_path" "$run_image"
    [ -s "$run_image" ] || die "运行盘生成失败"

    local probe_dir probe_name
    probe_dir="$(dirname "$probe_path")"
    probe_name="$(basename "$probe_path")"
    case "$probe_name" in
        *[!A-Za-z0-9._-]*) die "探针文件名只允许字母、数字、点、下划线和连字符：$probe_name" ;;
    esac
    container_name="ryos-probe-${run_id//_/-}"
    container_name="${container_name:0:63}"
    git -C "$repo_root" status --short > "$run_dir/git-status.txt"
    git -C "$repo_root" diff --binary > "$run_dir/worktree.diff"
    {
        printf 'run_id=%s\n' "$run_id"
        printf 'start=%s\n' "$start_time"
        printf 'repo=%s\n' "$repo_root"
        printf 'git_head=%s\n' "$git_head"
        printf 'arch=%s\n' "$arch"
        printf 'smp=%s\n' "$smp"
        printf 'mem=%s\n' "$mem"
        printf 'timeout_s=%s\n' "$timeout_input"
        printf 'docker_image=%s\n' "$DOCKER_IMAGE"
        printf 'source_image=%s\n' "$image_path"
        printf 'source_image_sha256=%s\n' "$image_hash"
        printf 'run_image_bytes=%s\n' "$(wc -c < "$run_image" | tr -d ' ')"
        printf 'probe=%s\n' "$probe_path"
        printf 'probe_bytes=%s\n' "$probe_bytes"
        printf 'probe_sha256=%s\n' "$probe_hash"
        printf 'topology=single-root-disk-x0\n'
        printf 'cargo_net_offline=true\n'
        printf 'probe_netlab=%s\n' "$PROBE_NETLAB"
        printf 'probe_verbose=%s\n' "$PROBE_VERBOSE"
        printf 'probe_hostfwd_mode=%s\n' "$PROBE_HOSTFWD_MODE"
        if [ "$PROBE_NETLAB" = 1 ]; then printf 'kernel_net_outbound=1\n'; fi
        printf 'container_name=%s\n' "$container_name"
        printf 'command=make %s %s=/run-image/rootfs.img PROBE=/probe-input/%s SMP=%s MEM=%s\n' \
            "$target" "$image_var" "$probe_name" "$smp" "$mem"
    } > "$metadata_file"

    printf '[probe-run] run=%s arch=%s smp=%s mem=%s timeout=%ss\n' \
        "$run_id" "$arch" "$smp" "$mem" "$timeout_input"
    {
        printf 'timestamp,cpu_percent,memory_usage\n'
        while :; do
            docker stats --no-stream --format '{{.CPUPerc}},{{.MemUsage}}' "$container_name" 2>/dev/null | \
                awk -v now="$(date '+%Y-%m-%dT%H:%M:%S%z')" 'NF { print now "," $0 }' || true
            sleep 10
        done
    } > "$run_dir/resource.csv" &
    monitor_pid=$!

    local start_epoch end_epoch
    start_epoch="$(date +%s)"
    set +e
    docker run --rm --name "$container_name" --platform linux/amd64 \
        -v "$repo_root:/workspace" \
        -v "$cleanup_dir:/run-image" \
        -v "$probe_dir:/probe-input:ro" \
        -w /workspace \
        -e CARGO_NET_OFFLINE=true \
        -e PROBE_VERBOSE="$PROBE_VERBOSE" \
        -e PROBE_HOSTFWD_MODE="$PROBE_HOSTFWD_MODE" \
        "$DOCKER_IMAGE" bash scripts/onsite/probe-container.sh \
        "$target" "$image_var" "$probe_name" "$smp" "$mem" "$timeout_input" "$PROBE_NETLAB" \
        2>&1 | tee "$log_file"
    local rc="${PIPESTATUS[0]}"
    set -e
    end_epoch="$(date +%s)"
    kill "$monitor_pid" 2>/dev/null || true
    wait "$monitor_pid" 2>/dev/null || true
    monitor_pid=""
    container_name=""

    end_time="$(date '+%Y-%m-%d %H:%M:%S %z')"
    if [ -d "$cleanup_dir/netlab" ]; then
        mkdir -p "$run_dir/netlab"
        cp -R "$cleanup_dir/netlab/." "$run_dir/netlab/"
    fi
    {
        printf 'end=%s\n' "$end_time"
        printf 'elapsed_s=%s\n' "$((end_epoch - start_epoch))"
        printf 'return_code=%s\n' "$rc"
        local image_hash_after verdict
        image_hash_after="$(sha256_file "$image_path")"
        printf 'source_image_sha256_after=%s\n' "$image_hash_after"
        if [ "$image_hash_after" != "$image_hash" ]; then
            verdict=INVALID_SOURCE_IMAGE_CHANGED
            rc=125
        elif [ "$rc" -eq 124 ]; then
            verdict=INVALID_TIMEOUT
        elif [ "$rc" -ne 0 ]; then
            verdict=INVALID_RUN_FAILED
        else
            # 组合探针会包含多个子结果，只能以最后一条总结果为准。旧逻辑只要
            # 任意位置出现 PASS 就判 VALID，会把末尾总 FAIL 掩盖掉。
            local final_probe_result
            final_probe_result="$(grep '^\[RYOS_PROBE_RESULT\] ' "$log_file" | tail -n 1 || true)"
            printf 'final_probe_result=%s\n' "$final_probe_result"
            case "$final_probe_result" in
                '[RYOS_PROBE_RESULT] status=PASS '*) verdict=VALID ;;
                *) verdict=INVALID_PROBE_DID_NOT_PASS; rc=126 ;;
            esac
        fi
        printf 'verdict=%s\n' "$verdict"
    } >> "$metadata_file"

    if [ "$KEEP_RUN_IMAGE" = 1 ]; then
        mv "$run_image" "$run_dir/rootfs-after.img"
        printf 'saved_run_image=%s\n' "$run_dir/rootfs-after.img" >> "$metadata_file"
    fi
    printf '[probe-run] rc=%s log=%s metadata=%s\n' "$rc" "$log_file" "$metadata_file"
    cleanup
    cleanup_dir=""
    return "$rc"
}

if [ "$#" -gt 0 ]; then
    [ "$#" -ge 3 ] && [ "$#" -le 6 ] || { usage >&2; exit 2; }
    run_case "$@"
    exit $?
fi

set +u
cases=("${PROBE_CASES[@]}")
set -u
[ "${#cases[@]}" -gt 0 ] || { usage >&2; die "请提供参数或填写 PROBE_CASES"; }

overall=0
for case_text in "${cases[@]}"; do
    IFS='|' read -r case_arch case_image case_probe case_smp case_mem case_timeout <<EOF
$case_text
EOF
    if ! run_case "$case_arch" "$case_image" "$case_probe" "$case_smp" "$case_mem" "$case_timeout"; then
        overall=1
    fi
done
exit "$overall"
