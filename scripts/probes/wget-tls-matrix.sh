#!/bin/sh

# 把 HTTPS 本身、timeout 包装和 shell 重定向三个变量拆开，避免把探针的
# fd 拓扑问题误判成 TLS/网络栈问题。
set -u

url='https://10.0.2.2:18443/fixture.git/info/refs?service=git-upload-pack'
fail=0

run_case() {
    name="$1"
    shift
    rm -f "/tmp/${name}.out" "/tmp/${name}.log"
    echo "[WGET_TLS] case=$name begin"
    "$@"
    rc=$?
    bytes=$(wc -c <"/tmp/${name}.out" 2>/dev/null || echo 0)
    echo "[WGET_TLS] case=$name rc=$rc bytes=$bytes"
    if [ "$rc" -eq 0 ] && [ "$bytes" -gt 0 ]; then
        echo "[WGET_TLS PASS] $name"
    else
        echo "[WGET_TLS FAIL] $name"
        fail=$((fail + 1))
    fi
}

echo '[WGET_TLS] binary'
ls -l /usr/bin/wget /bin/busybox 2>&1 || true
/usr/bin/wget --version 2>&1 | sed -n '1,12p' || true

run_case direct /usr/bin/wget --no-check-certificate -q -O /tmp/direct.out "$url"
run_case timeout timeout 25 /usr/bin/wget --no-check-certificate -q -O /tmp/timeout.out "$url"

echo '[WGET_TLS] case=redirect begin'
rm -f /tmp/redirect.out /tmp/redirect.log
timeout 25 /usr/bin/wget --no-check-certificate -S -O /tmp/redirect.out "$url" \
    >/tmp/redirect.log 2>&1
rc=$?
bytes=$(wc -c </tmp/redirect.out 2>/dev/null || echo 0)
cat /tmp/redirect.log 2>/dev/null || true
echo "[WGET_TLS] case=redirect rc=$rc bytes=$bytes"
if [ "$rc" -eq 0 ] && [ "$bytes" -gt 0 ]; then
    echo '[WGET_TLS PASS] redirect'
else
    echo '[WGET_TLS FAIL] redirect'
    fail=$((fail + 1))
fi

if /bin/busybox wget --help >/dev/null 2>&1; then
    rm -f /tmp/busybox.out
    /bin/busybox wget --no-check-certificate -q -O /tmp/busybox.out "$url"
    echo "[WGET_TLS INFO] busybox rc=$? bytes=$(wc -c </tmp/busybox.out 2>/dev/null || echo 0)"
else
    echo '[WGET_TLS INFO] busybox-wget-unavailable'
fi

(
    printf 'HTTP/1.0 200 OK\r\nContent-Length: 23\r\nConnection: close\r\n\r\nRYOS_HOSTFWD_INBOUND_OK\n' |
        nc -l -p 5555 >/tmp/wget-tls-inbound-request
) >/tmp/wget-tls-inbound.log 2>&1 &
inbound_pid=$!
sleep 20
kill "$inbound_pid" 2>/dev/null || true

if [ "$fail" -eq 0 ]; then
    echo '[RYOS_PROBE_RESULT] status=PASS probe=wget-tls-matrix'
    exit 0
fi
echo "[RYOS_PROBE_RESULT] status=FAIL probe=wget-tls-matrix fail=$fail"
exit 1
