#!/bin/sh

# 2024 现场赛 splice 原版五个测试点。
pass=0
fail=0
for case_id in 1 2 3 4 5; do
    printf '[HISTORY2024] begin=splice-%s\n' "$case_id"
    if /root/ryos/test_splice "$case_id"; then
        pass=$((pass + 1))
        printf '[HISTORY2024] pass=splice-%s\n' "$case_id"
    else
        rc=$?
        fail=$((fail + 1))
        printf '[HISTORY2024] fail=splice-%s rc=%s\n' "$case_id" "$rc"
    fi
done

printf '[HISTORY2024] summary pass=%s fail=%s\n' "$pass" "$fail"
if [ "$fail" -eq 0 ]; then
    printf '[RYOS_PROBE_RESULT] status=PASS probe=history-2024-splice pass=%s\n' "$pass"
    exit 0
fi
printf '[RYOS_PROBE_RESULT] status=FAIL probe=history-2024-splice pass=%s fail=%s\n' "$pass" "$fail"
exit 1
