#!/bin/sh

# 只复现“新批次第一次 HTTP 正文读取返回 EINVAL”。配合 PROBE_VERBOSE=1，
# 让内核现有 syscall/TCP 日志精确显示错误产生层级。
set -u
fail_count=0

echo "[NETFIRST] begin"
command -v strace 2>/dev/null || true

timeout 15 wget -S -O /tmp/first.out http://10.0.2.2:18080/fixture.txt \
    >/tmp/first.log 2>&1
first_rc=$?
echo "[NETFIRST] wget-first rc=$first_rc bytes=$(wc -c </tmp/first.out 2>/dev/null || echo 0)"
cat /tmp/first.log 2>/dev/null || true
if [ "$first_rc" -ne 0 ] || ! grep -q '^RYOS_HTTP_FIXTURE_OK$' /tmp/first.out 2>/dev/null; then
    fail_count=$((fail_count + 1))
fi

timeout 15 wget -S -O /tmp/second.out http://10.0.2.2:18080/fixture.txt \
    >/tmp/second.log 2>&1
second_rc=$?
echo "[NETFIRST] wget-second rc=$second_rc bytes=$(wc -c </tmp/second.out 2>/dev/null || echo 0)"
cat /tmp/second.log 2>/dev/null || true
if [ "$second_rc" -ne 0 ] || ! grep -q '^RYOS_HTTP_FIXTURE_OK$' /tmp/second.out 2>/dev/null; then
    fail_count=$((fail_count + 1))
fi

printf 'nameserver 10.0.2.2\noptions timeout:2 attempts:1\n' > /etc/resolv.conf
cat >/tmp/gai.c <<'EOF'
#include <netdb.h>
#include <stdio.h>
#include <string.h>
#include <sys/socket.h>

int main(void) {
    struct addrinfo hints;
    struct addrinfo *result = NULL;
    memset(&hints, 0, sizeof(hints));
    hints.ai_family = AF_INET;
    hints.ai_socktype = SOCK_STREAM;
    int rc = getaddrinfo("ryos.test", "80", &hints, &result);
    printf("getaddrinfo rc=%d text=%s result=%p\n", rc, gai_strerror(rc), (void *)result);
    if (result != NULL)
        freeaddrinfo(result);
    return rc == 0 ? 0 : 1;
}
EOF
if gcc -O2 -o /tmp/gai /tmp/gai.c >/tmp/gcc-gai.log 2>&1 && timeout 15 /tmp/gai; then
    echo "[NETFIRST] getaddrinfo PASS"
else
    echo "[NETFIRST] getaddrinfo FAIL"
    cat /tmp/gcc-gai.log 2>/dev/null || true
    fail_count=$((fail_count + 1))
fi

(
    printf 'HTTP/1.0 200 OK\r\nContent-Length: 23\r\nConnection: close\r\n\r\nRYOS_HOSTFWD_INBOUND_OK\n' |
        nc -l -p 5555 > /tmp/nc-inbound-request
) >/tmp/nc-inbound.log 2>&1 &
inbound_pid=$!
sleep 5
kill "$inbound_pid" 2>/dev/null || true

if [ "$fail_count" -eq 0 ]; then
    echo "[RYOS_PROBE_RESULT] status=PASS probe=network-first-read"
    exit 0
fi
echo "[RYOS_PROBE_RESULT] status=FAIL probe=network-first-read fail=$fail_count"
exit 1
