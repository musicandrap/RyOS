#!/usr/bin/env bash

# inject-image.sh 的 Docker 内执行器。不要直接在宿主机调用。
set -euo pipefail

[ "$#" -eq 4 ] || { echo "inject-image-container.sh: expected 4 arguments" >&2; exit 2; }
source_image="$1"
output_image="$2"
manifest="$3"
files_dir="$4"
force="${INJECT_FORCE:-0}"
verification="$output_image.inject-verification.tmp"

for command_name in blkid debugfs mcopy mmd mdel sfdisk sha256sum python3 dd xz gzip; do
    command -v "$command_name" >/dev/null 2>&1 || {
        echo "missing image tool in Docker: $command_name" >&2
        exit 2
    }
done
[ -f "$source_image" ] || { echo "source image missing" >&2; exit 2; }
[ -s "$manifest" ] || { echo "empty injection manifest" >&2; exit 2; }
case "$force" in 0|1) ;; *) echo "invalid INJECT_FORCE" >&2; exit 2 ;; esac
if [ -e "$output_image" ]; then
    [ "$force" = 1 ] || { echo "output already exists" >&2; exit 2; }
    rm -f -- "$output_image" "$verification"
fi

case "$source_image" in
    *.img.xz) xz -dc -- "$source_image" > "$output_image" ;;
    *.img.gz) gzip -dc -- "$source_image" > "$output_image" ;;
    *.img.zip)
        python3 - "$source_image" "$output_image" <<'PY'
import shutil
import sys
import zipfile

with zipfile.ZipFile(sys.argv[1]) as archive:
    members = [
        name for name in archive.namelist()
        if not name.startswith("__MACOSX/") and not name.endswith("/") and name.lower().endswith(".img")
    ]
    if len(members) != 1:
        raise SystemExit(f"expected exactly one .img in ZIP, found {members!r}")
    with archive.open(members[0]) as source, open(sys.argv[2], "wb") as output:
        shutil.copyfileobj(source, output, length=1024 * 1024)
PY
        ;;
    *.img) cp --reflink=auto -- "$source_image" "$output_image" ;;
    *) echo "unsupported source suffix: $source_image" >&2; exit 2 ;;
esac
[ -s "$output_image" ] || { echo "failed to create output image" >&2; exit 2; }

fs_type="$(blkid -p -o value -s TYPE "$output_image" 2>/dev/null || true)"
partition_start=0
partition_size=0
sector_size=512

if [ -z "$fs_type" ]; then
    while read -r start size logical_sector; do
        [ -n "$start" ] || continue
        candidate="$(blkid -p -O "$((start * logical_sector))" -o value -s TYPE "$output_image" 2>/dev/null || true)"
        case "$candidate" in
            ext2|ext3|ext4|vfat|fat|msdos)
                fs_type="$candidate"
                partition_start="$start"
                partition_size="$size"
                sector_size="$logical_sector"
                break
                ;;
        esac
    done < <(python3 - "$output_image" <<'PY'
import json
import subprocess
import sys

try:
    table = json.loads(subprocess.check_output(["sfdisk", "--json", sys.argv[1]], stderr=subprocess.DEVNULL))["partitiontable"]
except Exception:
    raise SystemExit(0)
sector = int(table.get("sectorsize", 512))
for part in table.get("partitions", []):
    if "start" in part and "size" in part:
        print(int(part["start"]), int(part["size"]), sector)
PY
)
fi

case "$fs_type" in
    ext2|ext3|ext4) fs_family=ext ;;
    vfat|fat|msdos) fs_family=fat ;;
    *) echo "could not find a supported ext/FAT filesystem in output image" >&2; exit 3 ;;
esac

fs_work="$output_image"
partition_copy=""
cleanup() {
    [ -z "$partition_copy" ] || rm -f -- "$partition_copy"
}
trap cleanup EXIT HUP INT TERM

if [ "$partition_start" -ne 0 ]; then
    required_kib="$(((partition_size * sector_size + 1023) / 1024))"
    available_kib="$(df -Pk "$(dirname "$output_image")" | awk 'NR==2 {print $4}')"
    [ "$available_kib" -gt "$((required_kib + 262144))" ] || {
        echo "not enough space for safe partition extraction: need ${required_kib} KiB" >&2
        exit 4
    }
    partition_copy="$output_image.partition.tmp"
    dd if="$output_image" of="$partition_copy" bs="$sector_size" \
        skip="$partition_start" count="$partition_size" status=none
    fs_work="$partition_copy"
fi

mkdir_ext_parents() {
    local guest="$1" parent component current=""
    parent="$(dirname "$guest")"
    IFS='/' read -r -a components <<< "${parent#/}"
    for component in "${components[@]}"; do
        [ -n "$component" ] || continue
        current="$current/$component"
        debugfs -w -R "mkdir $current" "$fs_work" >/dev/null 2>&1 || true
    done
}

mkdir_fat_parents() {
    local guest="$1" parent component current=""
    parent="$(dirname "$guest")"
    IFS='/' read -r -a components <<< "${parent#/}"
    for component in "${components[@]}"; do
        [ -n "$component" ] || continue
        current="$current/$component"
        mmd -i "$fs_work" "::$current" >/dev/null 2>&1 || true
    done
}

: > "$verification"
verify_dir="$(mktemp -d /tmp/ryos-image-verify.XXXXXX)"
trap 'rm -rf -- "$verify_dir"; cleanup' EXIT HUP INT TERM

while IFS=$'\t' read -r slot guest mode expected_hash original_host; do
    [ -f "$files_dir/$slot" ] || { echo "staged file missing: $slot" >&2; exit 5; }
    case "$fs_family" in
        ext)
            mkdir_ext_parents "$guest"
            debugfs -w -R "rm $guest" "$fs_work" >/dev/null 2>&1 || true
            debugfs -w -R "write $files_dir/$slot $guest" "$fs_work" >/dev/null
            debugfs -w -R "set_inode_field $guest mode 0100$mode" "$fs_work" >/dev/null
            debugfs -R "dump -p $guest $verify_dir/$slot" "$fs_work" >/dev/null
            ;;
        fat)
            mkdir_fat_parents "$guest"
            mdel -i "$fs_work" "::$guest" >/dev/null 2>&1 || true
            mcopy -o -i "$fs_work" "$files_dir/$slot" "::$guest"
            mcopy -i "$fs_work" "::$guest" "$verify_dir/$slot"
            ;;
    esac
    actual_hash="$(sha256sum "$verify_dir/$slot" | awk '{print $1}')"
    [ "$actual_hash" = "$expected_hash" ] || {
        echo "read-back hash mismatch: $guest expected=$expected_hash actual=$actual_hash" >&2
        exit 6
    }
    printf 'PASS fs=%s sha256=%s guest=%s source=%s\n' \
        "$fs_type" "$actual_hash" "$guest" "$original_host" >> "$verification"
done < "$manifest"

if [ -n "$partition_copy" ]; then
    dd if="$partition_copy" of="$output_image" bs="$sector_size" \
        seek="$partition_start" conv=notrunc status=none
fi

sync
printf 'filesystem=%s\npartition_start_sector=%s\npartition_size_sector=%s\n' \
    "$fs_type" "$partition_start" "$partition_size" >> "$verification"
