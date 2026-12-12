#!/bin/bash
set -euo pipefail

if [ "$#" -ne 2 ]; then
    echo "usage: $0 IMAGE OUTPUT_DIR" >&2
    exit 2
fi

IMAGE="$1"
OUT="$2"
DOCKER_IMAGE="${RYOS_DOCKER_IMAGE:-zhouzhouyi/os-contest:20260510}"
OLD_TARGET='rm -rf "target/$AXTGT"'
NEW_TARGET=': # keep target cache '
OLD_AXBUILD='rm -rf tmp/axbuild'
NEW_AXBUILD=': # keep axbuild  '

mkdir -p "$OUT"
test -s "$IMAGE"
test "${#OLD_TARGET}" -eq "${#NEW_TARGET}"
test "${#OLD_AXBUILD}" -eq "${#NEW_AXBUILD}"

IMAGE_DIR=$(cd "$(dirname "$IMAGE")" && pwd)
IMAGE_NAME=$(basename "$IMAGE")
docker run --rm --platform linux/amd64 \
    -v "$IMAGE_DIR:/image:ro" -v "$OUT:/out" \
    "$DOCKER_IMAGE" sh -eu -c "
    debugfs -n -R 'dump /glibc/buildstorm_testcode.sh /out/buildstorm.before.sh' \
        /image/$IMAGE_NAME >/out/debugfs-dump-before.log 2>&1
    debugfs -n -R 'blocks /glibc/buildstorm_testcode.sh' \
        /image/$IMAGE_NAME >/out/buildstorm.blocks 2>/out/debugfs-blocks.log
    dumpe2fs -h /image/$IMAGE_NAME >/out/dumpe2fs-header.txt 2>/out/dumpe2fs.log
"

sh -n "$OUT/buildstorm.before.sh"
TARGET_MATCHES=$(grep -Foc "$OLD_TARGET" "$OUT/buildstorm.before.sh" || true)
AXBUILD_MATCHES=$(grep -Foc "$OLD_AXBUILD" "$OUT/buildstorm.before.sh" || true)
test "$TARGET_MATCHES" -ge 1
test "$TARGET_MATCHES" -le 2
test "$AXBUILD_MATCHES" -eq 1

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

patch_equal_length() {
    local old="$1"
    local replacement="$2"
    local offsets_file="$3"
    LC_ALL=C grep -Fabo "$old" "$OUT/buildstorm.before.sh" |
        cut -d: -f1 > "$offsets_file"
    while IFS= read -r file_offset; do
        test -n "$file_offset"
        local logical_block=$((file_offset / BLOCK_SIZE))
        local within_block=$((file_offset % BLOCK_SIZE))
        local physical_block
        physical_block=$(tr ' ' '\n' < "$OUT/buildstorm.blocks" |
            sed -n "$((logical_block + 1))p")
        test -n "$physical_block"
        case "$physical_block" in
            *[!0-9]*)
                echo "invalid physical block: $physical_block" >&2
                exit 1
                ;;
        esac
        local image_offset=$((physical_block * BLOCK_SIZE + within_block))
        printf '%s' "$replacement" |
            dd of="$IMAGE" bs=1 seek="$image_offset" conv=notrunc status=none
        printf '%s\t%s\t%s\t%s\n' \
            "$file_offset" "$logical_block" "$physical_block" "$image_offset" \
            >> "$OUT/patched-offsets.tsv"
    done < "$offsets_file"
}

BEFORE_SHA=$(shasum -a 256 "$IMAGE" | awk '{print $1}')
printf 'file_offset\tlogical_block\tphysical_block\timage_offset\n' \
    > "$OUT/patched-offsets.tsv"
patch_equal_length \
    "$OLD_TARGET" "$NEW_TARGET" "$OUT/target-offsets.txt"
patch_equal_length \
    "$OLD_AXBUILD" "$NEW_AXBUILD" "$OUT/axbuild-offsets.txt"
AFTER_SHA=$(shasum -a 256 "$IMAGE" | awk '{print $1}')
test "$BEFORE_SHA" != "$AFTER_SHA"

docker run --rm --platform linux/amd64 \
    -v "$IMAGE_DIR:/image:ro" -v "$OUT:/out" \
    "$DOCKER_IMAGE" sh -eu -c "
    debugfs -n -R 'dump /glibc/buildstorm_testcode.sh /out/buildstorm.after.sh' \
        /image/$IMAGE_NAME >/out/debugfs-dump-after.log 2>&1
"

sh -n "$OUT/buildstorm.after.sh"
test "$(grep -Foc "$OLD_TARGET" "$OUT/buildstorm.after.sh" || true)" -eq 0
test "$(grep -Foc "$OLD_AXBUILD" "$OUT/buildstorm.after.sh" || true)" -eq 0
test "$(grep -Foc "$NEW_TARGET" "$OUT/buildstorm.after.sh" || true)" -eq "$TARGET_MATCHES"
test "$(grep -Foc "$NEW_AXBUILD" "$OUT/buildstorm.after.sh" || true)" -eq 1

{
    echo "image=$IMAGE"
    echo "before_sha256=$BEFORE_SHA"
    echo "after_sha256=$AFTER_SHA"
    echo "target_replacements=$TARGET_MATCHES"
    echo "axbuild_replacements=$AXBUILD_MATCHES"
    echo "script_syntax=passed"
} > "$OUT/incremental-cache-patch.meta"

echo "LA_PHASE2_INCREMENTAL_CACHE_PATCH_OK image=$IMAGE"
