#!/usr/bin/env bash
set -euo pipefail

image=${RYOS_DOCKER_IMAGE:-zhouzhouyi/os-contest:20260510}
backup_image=${RYOS_DOCKER_BACKUP_IMAGE:-ryos-local/os-contest-backup:20260510}
platform=${RYOS_DOCKER_PLATFORM:-linux/amd64}
container=${RYOS_DOCKER_CONTAINER_NAME:-ryos-dev-shared}
host_root=${RYOS_DOCKER_HOST_ROOT:-"$HOME/Desktop"}
guest_root=${RYOS_DOCKER_CONTAINER_ROOT:-/workspace}
host_here=$(pwd -P)
host_root=$(cd "$host_root" && pwd -P)

usage() {
    cat <<'EOF'
用法:
  scripts/onsite/docker.sh                  复用已有容器并进入当前目录
  scripts/onsite/docker.sh <命令> [参数]    在已有容器执行命令
  scripts/onsite/docker.sh origin           首次创建容器
  scripts/onsite/docker.sh origin --force   明确删除并重建容器
  scripts/onsite/docker.sh --status         查看状态
  scripts/onsite/docker.sh --stop           停止但不删除容器

默认模式绝不创建新容器；只有 origin 可以创建。
EOF
}

mode=reuse; force=0
case "${1:-}" in
    -h|--help) usage; exit 0 ;;
    --status) mode=status; shift ;;
    --stop) mode=stop; shift ;;
    origin) mode=origin; shift ;;
esac
if [ "${1:-}" = --force ]; then
    [ "$mode" = origin ] || { echo "错误：--force 只能跟在 origin 后。" >&2; exit 2; }
    force=1; shift
fi
[ "${1:-}" != -- ] || shift

command -v docker >/dev/null 2>&1 || { echo "错误：缺少 docker。" >&2; exit 127; }
docker info >/dev/null 2>&1 || { echo "错误：Docker 未运行。" >&2; exit 1; }

case "$host_here" in
    "$host_root") relative='' ;;
    "$host_root"/*) relative=${host_here#"$host_root"/} ;;
    *) echo "错误：当前目录不在共享根目录 $host_root 下。" >&2; exit 2 ;;
esac
guest_here=$guest_root${relative:+/$relative}
exists() { docker container inspect "$container" >/dev/null 2>&1; }

case "$mode" in
    status)
        if exists; then
            docker container inspect "$container" --format 'name={{.Name}} status={{.State.Status}} image={{.Config.Image}} created={{.Created}}'
        else
            echo "name=$container status=not-created"
        fi
        exit 0 ;;
    stop)
        if exists; then docker stop "$container" >/dev/null; echo "已停止但保留：$container"
        else echo "容器尚未创建：$container"; fi
        exit 0 ;;
esac

if [ "$mode" = origin ]; then
    if exists && [ "$force" = 1 ]; then
        docker rm --force "$container" >/dev/null
    elif exists; then
        echo "容器已经存在，直接复用：$container"
    fi
    if ! exists; then
        if ! docker image inspect "$image" >/dev/null 2>&1; then
            docker image inspect "$backup_image" >/dev/null 2>&1 || {
                echo "错误：主镜像与离线备用镜像都不存在。" >&2
                echo "主镜像：$image" >&2; echo "备用：$backup_image" >&2; exit 1;
            }
            image=$backup_image
        fi
        docker create --platform "$platform" --interactive --tty \
            --name "$container" --hostname ryos-dev \
            --env LANG=C.UTF-8 --env LC_ALL=C.UTF-8 \
            --volume "$host_root:$guest_root" --workdir "$guest_here" \
            "$image" sleep infinity >/dev/null
        echo "已创建唯一共享容器：$container"
    fi
elif ! exists; then
    echo "错误：容器不存在；默认模式不会新建。" >&2
    echo "首次使用请执行：$0 origin" >&2
    exit 3
fi

state=$(docker container inspect "$container" --format '{{.State.Status}}')
[ "$state" = running ] || docker start "$container" >/dev/null
tty=(--interactive); if [ -t 0 ] && [ -t 1 ]; then tty+=(--tty); fi
echo "[docker] container=$container workdir=$guest_here"
if [ "$#" -eq 0 ]; then
    exec docker exec "${tty[@]}" --env LANG=C.UTF-8 --env LC_ALL=C.UTF-8 --workdir "$guest_here" "$container" /bin/bash
else
    exec docker exec "${tty[@]}" --env LANG=C.UTF-8 --env LC_ALL=C.UTF-8 --workdir "$guest_here" "$container" "$@"
fi
