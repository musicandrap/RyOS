#!/bin/sh

# TLS 与 Git smart-HTTP 专项。故意用 IP 排除 DNS 变量，同时打开 Git 自身的
# curl/transport trace；内核只打印 fd/网络 syscall 的硬错误出口。
set -u

fail=0
check() {
    if [ "$1" -eq 0 ]; then
        echo "[TLS_SMART PASS] $2"
    else
        echo "[TLS_SMART FAIL] $2"
        fail=$((fail + 1))
    fi
}

echo '[TLS_SMART] environment'
env | sort | sed -n '1,120p'
printf 'nameserver 10.0.2.2\noptions timeout:2 attempts:1\n' >/etc/resolv.conf

timeout 25 wget --no-check-certificate -S -O /tmp/tls-smart-wget.out \
    'https://10.0.2.2:18443/fixture.git/info/refs?service=git-upload-pack' \
    >/tmp/tls-smart-wget.log 2>&1
rc=$?
cat /tmp/tls-smart-wget.log
check "$rc" 'wget:https-ip'

rm -rf /tmp/tls-smart-http
GIT_TRACE=1 GIT_TRACE_CURL=1 GIT_CURL_VERBOSE=1 timeout 35 \
    git clone 'http://10.0.2.2:18082/fixture.git' /tmp/tls-smart-http \
    >/tmp/tls-smart-http.log 2>&1
rc=$?
sed -n '1,240p' /tmp/tls-smart-http.log
if [ "$rc" -eq 0 ] && grep -q '^RYOS_GIT_FIXTURE_OK$' /tmp/tls-smart-http/README.txt; then
    check 0 'git:smart-http-ip'
else
    check 1 'git:smart-http-ip'
fi

rm -rf /tmp/tls-smart-https
GIT_TRACE=1 GIT_TRACE_CURL=1 GIT_CURL_VERBOSE=1 GIT_SSL_NO_VERIFY=true timeout 35 \
    git clone 'https://10.0.2.2:18443/fixture.git' /tmp/tls-smart-https \
    >/tmp/tls-smart-https.log 2>&1
rc=$?
sed -n '1,260p' /tmp/tls-smart-https.log
if [ "$rc" -eq 0 ] && grep -q '^RYOS_GIT_FIXTURE_OK$' /tmp/tls-smart-https/README.txt; then
    check 0 'git:smart-https-ip'
else
    check 1 'git:smart-https-ip'
fi

(
    printf 'HTTP/1.0 200 OK\r\nContent-Length: 23\r\nConnection: close\r\n\r\nRYOS_HOSTFWD_INBOUND_OK\n' |
        nc -l -p 5555 >/tmp/tls-smart-inbound-request
) >/tmp/tls-smart-inbound.log 2>&1 &
inbound_pid=$!
sleep 8
kill "$inbound_pid" 2>/dev/null || true

if [ "$fail" -eq 0 ]; then
    echo '[RYOS_PROBE_RESULT] status=PASS probe=network-tls-smart'
    exit 0
fi
echo "[RYOS_PROBE_RESULT] status=FAIL probe=network-tls-smart fail=$fail"
exit 1
