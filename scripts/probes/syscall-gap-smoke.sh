#!/bin/sh

echo '[SYSCALL_GAP_SMOKE_BEGIN]'
/root/ryos/syscall-gap-smoke
rc=$?
echo "[SYSCALL_GAP_SMOKE_END] rc=$rc"
if [ "$rc" -eq 0 ]; then
    echo '[RYOS_PROBE_RESULT] status=PASS name=syscall-gap-smoke'
else
    echo '[RYOS_PROBE_RESULT] status=FAIL name=syscall-gap-smoke'
fi
exit "$rc"
