#!/bin/sh

# 验证 inject-image.sh 写入的盘内诊断器确实可执行，并检查公开盘自带工具。

doctor=/root/ryos/tool-doctor.sh
if [ ! -x "$doctor" ]; then
    echo "[TOOL_DOCTOR_TEST] missing or not executable: $doctor"
    echo "[RYOS_PROBE_RESULT] status=FAIL probe=tool-doctor-injected"
    exit 1
fi

if "$doctor" --strict git wget gcc make cargo rustc bash sh; then
    echo "[TOOL_DOCTOR_TEST] status=PASS"
    echo "[RYOS_PROBE_RESULT] status=PASS probe=tool-doctor-injected pass=1"
    exit 0
fi

echo "[TOOL_DOCTOR_TEST] status=FAIL"
echo "[RYOS_PROBE_RESULT] status=FAIL probe=tool-doctor-injected fail=1"
exit 1
