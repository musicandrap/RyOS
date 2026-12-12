#!/bin/bash
set -euo pipefail

if [ "$#" -ne 1 ]; then
    echo "usage: $0 OUTPUT_DIR" >&2
    exit 2
fi

OUT="$1"
SCRIPT_DIR="$(cd "$(dirname "$0")" && pwd)"
PLUGIN_DIR="$(cd "$SCRIPT_DIR/../plugins" && pwd)"
DOCKER_IMAGE="${RYOS_DOCKER_IMAGE:-zhouzhouyi/os-contest:20260510}"

if [ -e "$OUT" ]; then
    test -d "$OUT"
else
    mkdir -p "$OUT"
fi

for name in rv64_overview rv64_syscall_cost; do
    test -s "$PLUGIN_DIR/$name.c"
    test ! -e "$OUT/$name.c"
    test ! -e "$OUT/$name.so"
    cp "$PLUGIN_DIR/$name.c" "$OUT/$name.c"
done

docker image inspect "$DOCKER_IMAGE" >/dev/null
docker run --rm --platform linux/amd64 \
    -v "$OUT:/workspace" "$DOCKER_IMAGE" sh -eu -c '
    for name in rv64_overview rv64_syscall_cost; do
        cc -O2 -Wall -Wextra -Werror -Wno-unused-parameter -fPIC -shared \
            -I/opt/qemu-bin-10.0.2/include \
            $(pkg-config --cflags --libs glib-2.0) \
            "/workspace/$name.c" -o "/workspace/$name.so"
        file "/workspace/$name.so"
    done
' > "$OUT/plugin-build.log" 2>&1

if command -v sha256sum >/dev/null 2>&1; then
    sha256sum "$OUT"/*.c "$OUT"/*.so > "$OUT/SHA256SUMS.plugin"
else
    shasum -a 256 "$OUT"/*.c "$OUT"/*.so > "$OUT/SHA256SUMS.plugin"
fi

echo "RV64_PLUGIN_BUILD_OK out=$OUT"
