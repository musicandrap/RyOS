#!/bin/bash
set -euo pipefail

if [ "$#" -ne 2 ]; then
    echo "usage: $0 IMAGE OUTPUT_DIR" >&2
    exit 2
fi

IMAGE="$1"
OUT="$2"
DOCKER_IMAGE="${RYOS_DOCKER_IMAGE:-zhouzhouyi/os-contest:20260510}"
OLD_COMMAND="timeout 14400 target/debug/tg-xtask arceos build"
NEW_TOOL_PADDED="cargo xtask          "

mkdir -p "$OUT"
test -s "$IMAGE"
test "${#NEW_TOOL_PADDED}" -eq 21

IMAGE_DIR=$(cd "$(dirname "$IMAGE")" && pwd)
IMAGE_NAME=$(basename "$IMAGE")
docker run --rm --platform linux/amd64 \
    -v "$IMAGE_DIR:/image" -v "$OUT:/out" \
    "$DOCKER_IMAGE" sh -eu -c "
    debugfs -n -R 'dump /glibc/buildstorm_testcode.sh /out/buildstorm.before.sh' \
        /image/$IMAGE_NAME >/out/debugfs-dump-before.log 2>&1
    debugfs -n -R 'blocks /glibc/buildstorm_testcode.sh' \
        /image/$IMAGE_NAME >/out/buildstorm.blocks 2>/out/debugfs-blocks.log
    dumpe2fs -h /image/$IMAGE_NAME >/out/dumpe2fs-header.txt 2>/out/dumpe2fs.log
"

sh -n "$OUT/buildstorm.before.sh"
MATCHES=$(grep -Foc "$OLD_COMMAND" "$OUT/buildstorm.before.sh" || true)
test "$MATCHES" -eq 1
FILE_OFFSET=$(LC_ALL=C grep -Fabo "$OLD_COMMAND" \
    "$OUT/buildstorm.before.sh" | cut -d: -f1)
test -n "$FILE_OFFSET"
TOOL_OFFSET=$((FILE_OFFSET + ${#"timeout 14400 "}))

BLOCK_SIZE=$(awk -F: '
    /^Block size:/ {
        gsub(/[[:space:]]/, "", $2)
        print $2
        exit
    }
' "$OUT/dumpe2fs-header.txt")
test -n "$BLOCK_SIZE"
case "$BLOCK_SIZE" in
    *[!0-9]*) echo "invalid block size: $BLOCK_SIZE" >&2; exit 1 ;;
esac

LOGICAL_BLOCK=$((TOOL_OFFSET / BLOCK_SIZE))
WITHIN_BLOCK=$((TOOL_OFFSET % BLOCK_SIZE))
PHYSICAL_BLOCK=$(tr ' ' '\n' < "$OUT/buildstorm.blocks" |
    sed -n "$((LOGICAL_BLOCK + 1))p")
test -n "$PHYSICAL_BLOCK"
case "$PHYSICAL_BLOCK" in
    *[!0-9]*) echo "invalid physical block: $PHYSICAL_BLOCK" >&2; exit 1 ;;
esac
IMAGE_OFFSET=$((PHYSICAL_BLOCK * BLOCK_SIZE + WITHIN_BLOCK))

BEFORE_SHA=$(shasum -a 256 "$IMAGE" | awk '{print $1}')
printf '%s' "$NEW_TOOL_PADDED" |
    dd of="$IMAGE" bs=1 seek="$IMAGE_OFFSET" conv=notrunc status=none
AFTER_SHA=$(shasum -a 256 "$IMAGE" | awk '{print $1}')
test "$BEFORE_SHA" != "$AFTER_SHA"

docker run --rm --platform linux/amd64 \
    -v "$IMAGE_DIR:/image:ro" -v "$OUT:/out" \
    "$DOCKER_IMAGE" sh -eu -c "
    debugfs -n -R 'dump /glibc/buildstorm_testcode.sh /out/buildstorm.after.sh' \
        /image/$IMAGE_NAME >/out/debugfs-dump-after.log 2>&1
"

sh -n "$OUT/buildstorm.after.sh"
grep -Fq 'timeout 14400 cargo xtask' "$OUT/buildstorm.after.sh"
test "$(grep -Foc 'cargo xtask' "$OUT/buildstorm.after.sh" || true)" -eq 1
test "$(grep -Foc "$OLD_COMMAND" "$OUT/buildstorm.after.sh" || true)" -eq 0

{
    echo "image=$IMAGE"
    echo "before_sha256=$BEFORE_SHA"
    echo "after_sha256=$AFTER_SHA"
    echo "file_offset=$FILE_OFFSET"
    echo "logical_block=$LOGICAL_BLOCK"
    echo "physical_block=$PHYSICAL_BLOCK"
    echo "within_block=$WITHIN_BLOCK"
    echo "image_offset=$IMAGE_OFFSET"
    echo "replacement=target/debug/tg-xtask -> cargo xtask plus ten spaces"
    echo "script_syntax=passed"
} > "$OUT/phase2-command-patch.meta"

echo "LA_PHASE2_COMMAND_PATCH_OK image=$IMAGE"
