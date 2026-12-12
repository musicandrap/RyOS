#!/usr/bin/env bash

# 安全地把现场脚本或交叉编译产物注入官方镜像的独立副本。
# 真正的文件系统修改在竞赛 Docker 中完成；宿主机只负责参数、哈希和暂存。
set -euo pipefail

DOCKER_IMAGE="${DOCKER_IMAGE:-zhouzhouyi/os-contest:20260510}"
force=0
source_image=""
output_image=""
declare -a put_hosts=()
declare -a put_guests=()

usage() {
    cat <<'EOF'
用法：
  scripts/onsite/inject-image.sh [选项] SOURCE OUTPUT \
      --put HOST_FILE /absolute/guest/path [--put ...]

SOURCE 支持 .img、.img.gz、.img.xz、.img.zip；OUTPUT 必须是新的 .img。
脚本永远不会修改 SOURCE。每个文件写入后都会从镜像读回并核对 SHA-256。

选项：
  --put HOST GUEST       注入一个普通文件，可重复；GUEST 必须是绝对路径
  --docker-image IMAGE   指定包含 debugfs、mtools 的 Docker 镜像
  --force                允许覆盖既有 OUTPUT（仍不允许 SOURCE=OUTPUT）
  -h, --help             显示帮助

示例：
  scripts/onsite/inject-image.sh official.img.xz work.img \
      --put scripts/probes/network.sh /root/ryos/network.sh \
      --put build/splice-test /root/ryos/splice-test

产物：
  work.img
  work.img.inject-manifest.txt
EOF
}

die() {
    printf '错误：%s\n' "$*" >&2
    exit 2
}

absolute_existing_file() {
    local input="$1" directory base
    case "$input" in
        /*) ;;
        *) input="$(pwd -P)/$input" ;;
    esac
    directory="$(dirname "$input")"
    base="$(basename "$input")"
    [ -d "$directory" ] || return 1
    directory="$(cd "$directory" && pwd -P)"
    [ -f "$directory/$base" ] || return 1
    printf '%s/%s\n' "$directory" "$base"
}

absolute_output() {
    local input="$1" directory base
    case "$input" in
        /*) ;;
        *) input="$(pwd -P)/$input" ;;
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

file_mode() {
    if stat -f '%Lp' "$1" >/dev/null 2>&1; then
        stat -f '%Lp' "$1"
    else
        stat -c '%a' "$1"
    fi
}

while [ "$#" -gt 0 ]; do
    case "$1" in
        --put)
            [ "$#" -ge 3 ] || die "--put 需要 HOST_FILE 和 GUEST_PATH"
            put_hosts+=("$2")
            put_guests+=("$3")
            shift 3
            ;;
        --docker-image)
            [ "$#" -ge 2 ] || die "--docker-image 缺少参数"
            DOCKER_IMAGE="$2"
            shift 2
            ;;
        --force)
            force=1
            shift
            ;;
        -h|--help)
            usage
            exit 0
            ;;
        --*) die "未知选项：$1" ;;
        *)
            if [ -z "$source_image" ]; then
                source_image="$1"
            elif [ -z "$output_image" ]; then
                output_image="$1"
            else
                die "多余参数：$1（文件映射请使用 --put HOST GUEST）"
            fi
            shift
            ;;
    esac
done

[ -n "$source_image" ] || { usage >&2; die "缺少 SOURCE"; }
[ -n "$output_image" ] || { usage >&2; die "缺少 OUTPUT"; }
[ "${#put_hosts[@]}" -gt 0 ] || die "至少需要一个 --put HOST GUEST"
command -v docker >/dev/null 2>&1 || die "缺少 docker"

source_image="$(absolute_existing_file "$source_image")" || die "SOURCE 不存在"
output_image="$(absolute_output "$output_image")" || die "OUTPUT 的父目录不存在"
case "$source_image" in *.img|*.img.gz|*.img.xz|*.img.zip) ;; *) die "SOURCE 只支持 .img/.img.gz/.img.xz/.img.zip" ;; esac
case "$output_image" in *.img) ;; *) die "OUTPUT 必须以 .img 结尾" ;; esac
[ "$source_image" != "$output_image" ] || die "SOURCE 与 OUTPUT 不能相同"
if [ -e "$output_image" ] && [ "$force" -ne 1 ]; then
    die "OUTPUT 已存在；请更换名称，或明确使用 --force"
fi

script_dir="$(cd "$(dirname "$0")" && pwd -P)"
staging="$(mktemp -d "${TMPDIR:-/tmp}/ryos-image-inject.XXXXXX")"
cleanup() {
    case "$staging" in
        "${TMPDIR:-/tmp}"/ryos-image-inject.*) rm -rf -- "$staging" ;;
    esac
}
trap cleanup EXIT HUP INT TERM
mkdir -p "$staging/files"

manifest="$staging/put.tsv"
: > "$manifest"
for index in "${!put_hosts[@]}"; do
    host="$(absolute_existing_file "${put_hosts[$index]}")" || die "注入文件不存在：${put_hosts[$index]}"
    guest="${put_guests[$index]}"
    case "$guest" in
        /*) ;;
        *) die "客户机路径必须是绝对路径：$guest" ;;
    esac
    case "$host" in *$'\n'*|*$'\t'*) die "宿主机文件名不能包含换行或制表符：$host" ;; esac
    case "$guest" in
        *$'\n'*|*$'\t'*|*' '*|"/.."|*/../*|*/..|*/./*|*/.|*//*)
            die "客户机路径包含不安全成分：$guest"
            ;;
    esac
    case "$guest" in
        *[!A-Za-z0-9_./+-]*) die "客户机路径只允许字母、数字、_ . / + -：$guest" ;;
    esac
    slot="$(printf '%04d' "$index")"
    cp -p -- "$host" "$staging/files/$slot"
    printf '%s\t%s\t%s\t%s\t%s\n' \
        "$slot" "$guest" "$(file_mode "$host")" "$(sha256_file "$host")" "$host" >> "$manifest"
done

source_hash_before="$(sha256_file "$source_image")"
output_dir="$(dirname "$output_image")"
output_base="$(basename "$output_image")"
source_base="$(basename "$source_image")"

docker run --rm --platform linux/amd64 \
    -v "$source_image:/input/$source_base:ro" \
    -v "$output_dir:/output" \
    -v "$staging:/staging:ro" \
    -v "$script_dir:/onsite:ro" \
    -e INJECT_FORCE="$force" \
    "$DOCKER_IMAGE" bash /onsite/inject-image-container.sh \
    "/input/$source_base" "/output/$output_base" /staging/put.tsv /staging/files

source_hash_after="$(sha256_file "$source_image")"
[ "$source_hash_before" = "$source_hash_after" ] || die "母盘哈希发生变化，结果无效"
[ -s "$output_image" ] || die "输出镜像不存在或为空"

report="$output_image.inject-manifest.txt"
{
    printf 'source=%s\n' "$source_image"
    printf 'source_sha256_before=%s\n' "$source_hash_before"
    printf 'source_sha256_after=%s\n' "$source_hash_after"
    printf 'output=%s\n' "$output_image"
    printf 'output_sha256=%s\n' "$(sha256_file "$output_image")"
    printf 'docker_image=%s\n' "$DOCKER_IMAGE"
    printf 'created=%s\n' "$(date '+%Y-%m-%d %H:%M:%S %z')"
    printf '\nfiles:\n'
    while IFS=$'\t' read -r slot guest mode hash host; do
        printf '%s  mode=%s  %s -> %s\n' "$hash" "$mode" "$host" "$guest"
    done < "$manifest"
    printf '\nverification:\n'
    sed -n '1,200p' "$output_image.inject-verification.tmp"
} > "$report"
rm -f -- "$output_image.inject-verification.tmp"
printf '注入完成：%s\n清单：%s\n' "$output_image" "$report"
