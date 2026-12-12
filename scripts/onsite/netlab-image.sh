#!/usr/bin/env bash

# 构建、导出或导入带 OpenSSH 服务端的离线网络实验镜像。
set -euo pipefail

IMAGE="${RYOS_NETLAB_IMAGE:-ryos-onsite-netlab:20260803}"
script_dir="$(cd "$(dirname "$0")" && pwd -P)"

usage() {
    cat <<'EOF'
用法：
  scripts/onsite/netlab-image.sh build
  scripts/onsite/netlab-image.sh save ARCHIVE.tar
  scripts/onsite/netlab-image.sh load ARCHIVE.tar
  scripts/onsite/netlab-image.sh check

build 需要一次网络连接以安装 openssh-server；完成后可用 save 导出，
在断网现场用 load 恢复。归档文件体积较大，不应提交进 Git 仓库。
可通过 RYOS_NETLAB_IMAGE 修改镜像名。
EOF
}

[ "$#" -ge 1 ] || { usage >&2; exit 2; }
case "$1" in
    build)
        [ "$#" -eq 1 ] || { usage >&2; exit 2; }
        docker build --platform linux/amd64 -t "$IMAGE" -f "$script_dir/Dockerfile.netlab" "$script_dir"
        ;;
    save)
        [ "$#" -eq 2 ] || { usage >&2; exit 2; }
        docker image inspect "$IMAGE" >/dev/null
        docker save -o "$2" "$IMAGE"
        ;;
    load)
        [ "$#" -eq 2 ] || { usage >&2; exit 2; }
        [ -f "$2" ] || { echo "archive not found: $2" >&2; exit 2; }
        docker load -i "$2"
        ;;
    check)
        [ "$#" -eq 1 ] || { usage >&2; exit 2; }
        docker run --rm --platform linux/amd64 "$IMAGE" bash -lc \
            'sshd -V 2>&1; command -v git; command -v python3; command -v openssl'
        ;;
    -h|--help)
        usage
        ;;
    *)
        usage >&2
        exit 2
        ;;
esac
