#!/usr/bin/env bash

# 一次运行现场赛基础能力矩阵。此脚本只组合并调用既有工具：母盘仍由
# probe-run.sh 校验并克隆，QEMU 仍只挂一块运行盘，所有服务均在离线容器内。
set -euo pipefail

usage() {
    cat >&2 <<'EOF'
usage: scripts/onsite/run-foundations.sh ARCH IMAGE [TIMEOUT]

ARCH: rv/riscv64 or la/loongarch64
IMAGE: official .img/.img.xz/.img.gz
TIMEOUT: whole clean-build-and-run timeout in seconds (default: 600)
EOF
    exit 2
}

[ "$#" -ge 2 ] && [ "$#" -le 3 ] || usage

arch=$1
image=$2
timeout_s=${3:-600}
case "$arch" in
    rv|riscv64) smp=8; mem=16G ;;
    la|loongarch64) smp=8; mem=16G ;;
    *) usage ;;
esac
case "$timeout_s" in ''|*[!0-9]*) usage ;; esac
[ "$timeout_s" -gt 0 ] || usage

script_dir=$(cd "$(dirname "$0")" && pwd -P)
repo_root=$(cd "$script_dir/../.." && pwd -P)
case "$image" in
    /*) ;;
    *) image="$(pwd -P)/$image" ;;
esac

temp_parent=${TMPDIR:-/tmp}
temp_parent=${temp_parent%/}
temp_dir=$(mktemp -d "$temp_parent/ryos-foundations.XXXXXX")
cleanup() {
    case "$temp_dir" in
        "$temp_parent"/ryos-foundations.*) rm -rf -- "$temp_dir" ;;
    esac
}
trap cleanup EXIT HUP INT TERM

bundle="$temp_dir/onsite-foundations.sh"
"$script_dir/bundle-probes.sh" "$bundle" \
    "$repo_root/scripts/probes/event-combo.sh" \
    "$repo_root/scripts/probes/process-supervision.sh" \
    "$repo_root/scripts/probes/pty-job-control.sh" \
    "$repo_root/scripts/probes/fs-consistency.sh" \
    "$repo_root/scripts/probes/build-ai-workflow.sh" \
    "$repo_root/scripts/probes/http-edge.sh"

PROBE_NETLAB=1 PROBE_HOSTFWD_MODE=off \
    "$script_dir/probe-run.sh" "$arch" "$image" "$bundle" "$smp" "$mem" "$timeout_s"
