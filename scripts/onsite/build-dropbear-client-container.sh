#!/usr/bin/env bash

# build-dropbear-client.sh 的容器内构建器：生成完整的静态 SSH 工具组。
set -euo pipefail

[ "$#" -eq 1 ] || { echo "expected architecture: rv or la" >&2; exit 2; }
case "$1" in
    rv)
        host=riscv64-linux-musl
        strip=riscv64-linux-musl-strip
        ;;
    la)
        host=loongarch64-linux-musl
        strip=loongarch64-linux-musl-strip
        ;;
    *)
        echo "unknown architecture: $1" >&2
        exit 2
        ;;
esac

work="$(mktemp -d)"
tar -xjf /source/dropbear.tar.bz2 -C "$work" --strip-components=1
cd "$work"
./configure \
    --host="$host" \
    --disable-harden \
    --disable-zlib --disable-shadow --disable-lastlog \
    --disable-utmp --disable-utmpx --disable-wtmp --disable-wtmpx \
    --disable-loginfunc --disable-syslog --disable-pam \
    CFLAGS='-Os -fno-pie' LDFLAGS='-static -no-pie' > /output/configure.log 2>&1
make -j"$(nproc)" \
    PROGRAMS='dropbear dbclient dropbearkey dropbearconvert scp' \
    MULTI=0 STATIC=1 > /output/build.log 2>&1

for program in dropbear dbclient dropbearkey dropbearconvert scp; do
    install -m 755 "$program" "/output/$program"
    "$strip" "/output/$program"
    file "/output/$program"
    if readelf -l "/output/$program" | grep -q INTERP; then
        echo "$program is dynamically linked" >&2
        exit 1
    fi
done | tee /output/file.txt
