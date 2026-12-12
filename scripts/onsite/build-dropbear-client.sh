#!/usr/bin/env bash

# 为官方 RV/LA 镜像生成不依赖客户机共享库的 Dropbear SSH 工具组。
set -euo pipefail

VERSION=2025.88
SOURCE_SHA256=783f50ea27b17c16da89578fafdb6decfa44bb8f6590e5698a4e4d3672dc53d4
SOURCE_URL="https://matt.ucc.asn.au/dropbear/releases/dropbear-${VERSION}.tar.bz2"
DOCKER_IMAGE="${DOCKER_IMAGE:-zhouzhouyi/os-contest:20260510}"
script_dir="$(cd "$(dirname "$0")" && pwd -P)"

usage() {
    cat <<'EOF'
用法：
  scripts/onsite/build-dropbear-client.sh fetch CACHE_DIR
  scripts/onsite/build-dropbear-client.sh build CACHE_DIR OUTPUT_DIR
  scripts/onsite/build-dropbear-client.sh check OUTPUT_DIR

fetch 是唯一需要联网的步骤。build 只读取已校验的源码包，在竞赛 Docker 中
分别生成 RV64、LA64 静态 dropbear、dbclient、dropbearkey、dropbearconvert、scp；
OUTPUT_DIR 还会生成 SHA256SUMS.txt。随后可用 inject-image.sh 注入官方镜像副本。
EOF
}

sha256_file() {
    if command -v sha256sum >/dev/null 2>&1; then
        sha256sum "$1" | awk '{print $1}'
    else
        shasum -a 256 "$1" | awk '{print $1}'
    fi
}

[ "$#" -ge 1 ] || { usage >&2; exit 2; }
action="$1"
case "$action" in
    fetch)
        [ "$#" -eq 2 ] || { usage >&2; exit 2; }
        mkdir -p "$2"
        source_file="$2/dropbear-${VERSION}.tar.bz2"
        curl -fL --retry 3 -o "$source_file" "$SOURCE_URL"
        [ "$(sha256_file "$source_file")" = "$SOURCE_SHA256" ] || {
            echo "Dropbear source SHA-256 mismatch" >&2
            exit 1
        }
        printf 'verified %s\n' "$source_file"
        ;;
    build)
        [ "$#" -eq 3 ] || { usage >&2; exit 2; }
        source_file="$2/dropbear-${VERSION}.tar.bz2"
        [ -f "$source_file" ] || { echo "source archive not found: $source_file" >&2; exit 2; }
        [ "$(sha256_file "$source_file")" = "$SOURCE_SHA256" ] || {
            echo "Dropbear source SHA-256 mismatch" >&2
            exit 1
        }
        mkdir -p "$3/rv" "$3/la"
        for arch in rv la; do
            docker run --rm --platform linux/amd64 \
                -v "$source_file:/source/dropbear.tar.bz2:ro" \
                -v "$3/$arch:/output" \
                -v "$script_dir:/onsite:ro" \
                "$DOCKER_IMAGE" bash /onsite/build-dropbear-client-container.sh "$arch"
        done
        {
            printf 'source_url=%s\n' "$SOURCE_URL"
            printf 'source_sha256=%s\n' "$SOURCE_SHA256"
            for arch in rv la; do
                for program in dropbear dbclient dropbearkey dropbearconvert scp; do
                    printf '%s_%s_sha256=%s\n' \
                        "$arch" "$program" "$(sha256_file "$3/$arch/$program")"
                done
            done
        } > "$3/SHA256SUMS.txt"
        ;;
    check)
        [ "$#" -eq 2 ] || { usage >&2; exit 2; }
        for arch in rv la; do
            for program in dropbear dbclient dropbearkey dropbearconvert scp; do
                [ -x "$2/$arch/$program" ] || {
                    echo "missing executable output: $arch/$program" >&2
                    exit 1
                }
            done
        done
        docker run --rm --platform linux/amd64 -v "$2:/tools:ro" "$DOCKER_IMAGE" bash -lc '
            set -e
            for arch in rv la; do
                for program in dropbear dbclient dropbearkey dropbearconvert scp; do
                    file "/tools/$arch/$program"
                    ! readelf -l "/tools/$arch/$program" | grep -q INTERP
                done
            done
        '
        ;;
    -h|--help)
        usage
        ;;
    *)
        usage >&2
        exit 2
        ;;
esac
