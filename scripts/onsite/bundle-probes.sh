#!/usr/bin/env bash

# 将多份已经独立审查的客户机探针合并成一个 FIELD_PROBE 脚本，使一次干净
# 内核启动能够覆盖完整组合矩阵。输出是可审计文本，不修改任何 IMG。
set -euo pipefail

usage() {
    echo "usage: $0 OUTPUT PROBE.sh [PROBE.sh ...]" >&2
    exit 2
}

[ "$#" -ge 2 ] || usage
output=$1
shift

case "$output" in
    /*) ;;
    *) output="$(pwd -P)/$output" ;;
esac
output_dir=$(dirname "$output")
[ -d "$output_dir" ] || { echo "output directory missing: $output_dir" >&2; exit 2; }
[ ! -e "$output" ] || { echo "refusing to overwrite: $output" >&2; exit 2; }

for probe in "$@"; do
    [ -f "$probe" ] || { echo "probe missing: $probe" >&2; exit 2; }
    sh -n "$probe"
done

tmp=$(mktemp "$output_dir/.probe-bundle.XXXXXX")
cleanup() { rm -f -- "$tmp"; }
trap cleanup EXIT HUP INT TERM

{
    echo '#!/bin/sh'
    echo 'set -u'
    echo 'bundle_root=/tmp/ryos-probe-bundle'
    echo 'rm -rf "$bundle_root"'
    echo 'mkdir -p "$bundle_root"'
    echo 'bundle_failed=0'
    index=0
    for probe in "$@"; do
        index=$((index + 1))
        name=$(basename "$probe")
        case "$name" in
            *[!A-Za-z0-9._-]*) echo "unsafe probe name: $name" >&2; exit 2 ;;
        esac
        delimiter="RYOS_PROBE_${index}_EOF"
        if grep -qx "$delimiter" "$probe"; then
            echo "probe contains reserved delimiter: $probe" >&2
            exit 2
        fi
        printf "cat >\"\$bundle_root/%s\" <<'%s'\n" "$name" "$delimiter"
        cat "$probe"
        printf '\n%s\n' "$delimiter"
        printf "echo '[PROBE_BUNDLE_BEGIN] %s'\n" "$name"
        printf "if sh \"\$bundle_root/%s\"; then\n" "$name"
        printf "  echo '[PROBE_BUNDLE_END] %s rc=0'\n" "$name"
        echo 'else'
        echo '  probe_rc=$?'
        printf "  echo \"[PROBE_BUNDLE_END] %s rc=\$probe_rc\"\n" "$name"
        echo '  bundle_failed=1'
        echo 'fi'
    done
    echo 'if [ "$bundle_failed" -ne 0 ]; then'
    echo "  echo '[RYOS_PROBE_RESULT] status=FAIL probe=onsite-foundations reason=subprobe-error'"
    echo '  exit 2'
    echo 'fi'
    echo "echo '[RYOS_PROBE_RESULT] status=PASS probe=onsite-foundations meaning=all-measurements-complete'"
} >"$tmp"

bytes=$(wc -c <"$tmp" | tr -d ' ')
if [ "$bytes" -gt 65536 ]; then
    echo "bundle exceeds FIELD_PROBE limit: $bytes bytes" >&2
    exit 2
fi
sh -n "$tmp"
chmod 755 "$tmp"
mv "$tmp" "$output"
trap - EXIT HUP INT TERM
printf 'created %s (%s bytes, %s probes)\n' "$output" "$bytes" "$#"
