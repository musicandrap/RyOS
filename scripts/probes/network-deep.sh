#!/bin/sh

# 只覆盖上一轮已经证明有问题的路径；配合 PROBE_VERBOSE=1 与自动 PCAP，
# 用一次短跑同时取得用户态、内核态和链路层信息。
set -u
fail_count=0

failed() {
    fail_count=$((fail_count + 1))
    echo "[NETDEEP FAIL] $1"
}

echo "[NETDEEP] begin"

# 基础 TCP 对照组：若它失败，后续 Git HTTP 不能单独归因给 libcurl/poll/EOF。
if timeout 10 wget -S -O /tmp/fixture.out http://10.0.2.2:18080/fixture.txt \
        >/tmp/wget-http.log 2>&1 && grep -q '^RYOS_HTTP_FIXTURE_OK$' /tmp/fixture.out; then
    echo "[NETDEEP PASS] wget-http"
else
    failed wget-http
fi
cat /tmp/wget-http.log 2>/dev/null || true

# UDP/DNS：显式指定服务器，绕开镜像 resolv.conf 配置，把问题缩到
# UDP sendto/recvfrom、VirtIO 收发、slirp 与 DNS 报文四者。
if timeout 8 nslookup ryos.test 10.0.2.2 >/tmp/dns.log 2>&1; then
    echo "[NETDEEP PASS] udp-dns"
else
    failed udp-dns
fi
cat /tmp/dns.log 2>/dev/null || true

# Git HTTP：同时打开 Git 与 libcurl trace。服务端是静态 dumb-HTTP 仓库，
# 不涉及 TLS、认证或公网，能单独观察 HTTP 响应结束/FIN/ppoll 生命周期。
GIT_TRACE=1 GIT_CURL_VERBOSE=1 timeout 15 \
    git clone http://10.0.2.2:18080/fixture.git /tmp/git-http \
    >/tmp/git-http.log 2>&1
git_rc=$?
cat /tmp/git-http.log 2>/dev/null || true
if [ "$git_rc" -eq 0 ] && grep -q '^RYOS_GIT_FIXTURE_OK$' /tmp/git-http/README.txt; then
    echo "[NETDEEP PASS] git-http"
else
    failed "git-http rc=$git_rc"
fi

# 不依赖 httpd applet的一次性回环 HTTP。
(
    printf 'HTTP/1.0 200 OK\r\nContent-Length: 22\r\nConnection: close\r\n\r\nRYOS_LOOPBACK_HTTP_OK\n' | \
        nc -l -p 18081 > /tmp/nc-loop-request
) >/tmp/nc-loop.log 2>&1 &
loop_pid=$!
sleep 1
if timeout 8 wget -S -O /tmp/loop.out http://127.0.0.1:18081/ \
        >/tmp/loop-wget.log 2>&1 && grep -q '^RYOS_LOOPBACK_HTTP_OK$' /tmp/loop.out; then
    echo "[NETDEEP PASS] loopback-tcp"
else
    failed loopback-tcp
fi
cat /tmp/nc-loop.log /tmp/loop-wget.log 2>/dev/null || true
kill "$loop_pid" 2>/dev/null || true
wait "$loop_pid" 2>/dev/null || true

# 宿主反向经 hostfwd 连接客户机。
(
    printf 'HTTP/1.0 200 OK\r\nContent-Length: 23\r\nConnection: close\r\n\r\nRYOS_HOSTFWD_INBOUND_OK\n' | \
        nc -l -p 5555 > /tmp/nc-inbound-request
) >/tmp/nc-inbound.log 2>&1 &
inbound_pid=$!
sleep 5
kill "$inbound_pid" 2>/dev/null || true
cat /tmp/nc-inbound.log 2>/dev/null || true

echo "[NETDEEP] proc-net-tcp"
cat /proc/net/tcp 2>/dev/null || true
echo "[NETDEEP] proc-net-udp"
cat /proc/net/udp 2>/dev/null || true

if [ "$fail_count" -eq 0 ]; then
    echo "[RYOS_PROBE_RESULT] status=PASS probe=network-deep"
    exit 0
fi
echo "[RYOS_PROBE_RESULT] status=FAIL probe=network-deep fail=$fail_count"
exit 1
