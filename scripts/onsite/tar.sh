#!/usr/bin/env bash
set -euo pipefail

usage() {
    cat >&2 <<'EOF'
用法: tar.sh <压缩包> [解压后的路径]
示例:
  scripts/onsite/tar.sh 镜像.img.gz 工作盘/镜像.img
  scripts/onsite/tar.sh 源码.tar.gz 解压后的源码
不写目标时解压到压缩包旁边；已有目标绝不覆盖。
EOF
}
case "${1:-}" in -h|--help) usage; exit 0 ;; '') echo "错误：请指定压缩包。" >&2; usage; exit 2 ;; esac
[ "$#" -le 2 ] || { echo "错误：参数过多。" >&2; usage; exit 2; }
archive=$1
[ -f "$archive" ] || { echo "错误：压缩包不存在：$archive" >&2; exit 1; }
name=$(basename "$archive")
case "$name" in
    *.tar.gz) kind=tar; default=${name%.tar.gz} ;; *.tar.xz) kind=tar; default=${name%.tar.xz} ;;
    *.tar.bz2) kind=tar; default=${name%.tar.bz2} ;; *.tar.zst) kind=tar; default=${name%.tar.zst} ;;
    *.tgz) kind=tar; default=${name%.tgz} ;; *.txz) kind=tar; default=${name%.txz} ;;
    *.tbz2) kind=tar; default=${name%.tbz2} ;; *.tzst) kind=tar; default=${name%.tzst} ;;
    *.tar) kind=tar; default=${name%.tar} ;; *.zip) kind=zip; default=${name%.zip} ;;
    *.gz) kind=gzip; default=${name%.gz} ;; *.xz) kind=xz; default=${name%.xz} ;;
    *.bz2) kind=bzip2; default=${name%.bz2} ;; *.zst) kind=zstd; default=${name%.zst} ;;
    *) echo "错误：不支持的压缩格式：$archive" >&2; exit 2 ;;
esac
destination=${2:-"$(dirname "$archive")/$default"}
[ "$archive" != "$destination" ] || { echo "错误：输入和输出不能相同。" >&2; exit 2; }
[ ! -e "$destination" ] || { echo "错误：目标已存在，不会覆盖：$destination" >&2; exit 1; }
parent=$(dirname "$destination"); mkdir -p "$parent"
temporary=''
cleanup() { [ -z "$temporary" ] || rm -rf -- "$temporary"; }
trap cleanup EXIT INT TERM HUP
printf '正在解压：%s\n目标路径：%s\n' "$archive" "$destination" >&2
case "$kind" in
    tar) temporary=$(mktemp -d "$parent/.tar-sh.XXXXXX"); tar -xf "$archive" -C "$temporary"; mv "$temporary" "$destination" ;;
    zip) command -v python3 >/dev/null 2>&1 || { echo "错误：zip 需要 python3。" >&2; exit 127; }
         temporary=$(mktemp -d "$parent/.tar-sh.XXXXXX"); python3 -m zipfile -e "$archive" "$temporary"; mv "$temporary" "$destination" ;;
    gzip|xz|bzip2|zstd) temporary=$(mktemp "$parent/.tar-sh.XXXXXX"); "$kind" -dc "$archive" >"$temporary"; mv "$temporary" "$destination" ;;
esac
temporary=''; trap - EXIT INT TERM HUP
echo "解压完成：$destination" >&2
