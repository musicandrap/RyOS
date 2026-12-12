#!/bin/sh

# 2023 现场赛原题：/proc/interrupts 与 copy_file_range。
set -u

pass=0
fail=0
run_case() {
    name="$1"
    shift
    printf '[HISTORY2023] begin=%s\n' "$name"
    if "$@"; then
        pass=$((pass + 1))
        printf '[HISTORY2023] pass=%s\n' "$name"
    else
        rc=$?
        fail=$((fail + 1))
        printf '[HISTORY2023] fail=%s rc=%s\n' "$name" "$rc"
    fi
}

run_case interrupts-readonly /RYOS/interrupts-test-1
run_case interrupts-count /RYOS/interrupts-test-2
for case_id in 1 2 3 4; do
    run_case "copy-file-range-$case_id" "/RYOS/copy-file-range-test-$case_id"
done

printf '[HISTORY2023] summary pass=%s fail=%s\n' "$pass" "$fail"
if [ "$fail" -eq 0 ]; then
    printf '[RYOS_PROBE_RESULT] status=PASS probe=history-2023 pass=%s\n' "$pass"
    exit 0
fi
printf '[RYOS_PROBE_RESULT] status=FAIL probe=history-2023 pass=%s fail=%s\n' "$pass" "$fail"
exit 1
