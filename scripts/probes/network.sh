#!/bin/sh

# 2025 Alpine 官方盘网络能力分层验证。服务端全部由 probe-run.sh 在 QEMU
# 所在容器内提供；除“公网软检查”外，不依赖互联网。
set -u

pass_count=0
fail_count=0

pass() {
    pass_count=$((pass_count + 1))
    echo "[NET PASS] $1"
}

fail() {
    fail_count=$((fail_count + 1))
    echo "[NET FAIL] $1"
}

require_command() {
    if command -v "$1" >/dev/null 2>&1; then
        pass "tool:$1 path=$(command -v "$1")"
    else
        fail "tool:$1 missing"
    fi
}

echo "[NET] begin"
for command_name in sh busybox git wget nc nslookup getent timeout; do
    require_command "$command_name"
done

echo "[NET INFO] proc-net-dev-begin"
cat /proc/net/dev 2>&1 || true
echo "[NET INFO] proc-net-dev-end"
if grep -q 'eth0:' /proc/net/dev 2>/dev/null; then
    echo "[NET COMPAT PASS] proc-net-dev:eth0"
else
    echo "[NET COMPAT GAP] proc-net-dev:eth0-not-reported"
fi

if getent hosts localhost >/tmp/net-localhost 2>&1 && grep -q '127.0.0.1' /tmp/net-localhost; then
    echo "[NET IMAGE PASS] hosts:localhost"
else
    echo "[NET IMAGE GAP] hosts:localhost-not-configured"
    cat /tmp/net-localhost 2>/dev/null || true
fi

# 纯客户机回环 TCP：用镜像已有 nc 构造一次性 HTTP 服务，覆盖
# socket/bind/listen/accept/connect/send/recv/close/wait，不依赖未安装的 httpd applet。
(
    printf 'HTTP/1.0 200 OK\r\nContent-Length: 22\r\nConnection: close\r\n\r\nRYOS_LOOPBACK_HTTP_OK\n' | \
        nc -l -p 18081 > /tmp/nc-loop-request
) >/tmp/nc-loop.log 2>&1 &
loop_pid=$!
sleep 1
if timeout 10 wget -q -O /tmp/loop.out http://127.0.0.1:18081/loop.txt && \
        grep -q '^RYOS_LOOPBACK_HTTP_OK$' /tmp/loop.out; then
    pass "tcp:http-loopback"
else
    fail "tcp:http-loopback"
    echo "[NET DETAIL] loopback-nc"
    cat /tmp/nc-loop.log 2>/dev/null || true
    echo "[NET DETAIL] loopback-wget"
    timeout 3 wget -O /tmp/loop.retry http://127.0.0.1:18081/loop.txt 2>&1 || true
fi
kill "$loop_pid" 2>/dev/null || true
wait "$loop_pid" 2>/dev/null || true

# 客户机到 QEMU 宿主的可控 HTTP 与 Git 端点。
if timeout 15 wget -q -O /tmp/fixture.out http://10.0.2.2:18080/fixture.txt && \
        grep -q '^RYOS_HTTP_FIXTURE_OK$' /tmp/fixture.out; then
    pass "tcp:http-outbound"
else
    fail "tcp:http-outbound"
    echo "[NET DETAIL] outbound-wget"
    timeout 3 wget -O /tmp/fixture.retry http://10.0.2.2:18080/fixture.txt 2>&1 || true
fi

if timeout 20 nslookup ryos.test 10.0.2.2 >/tmp/nslookup.out 2>&1 && \
        grep -q '10.0.2.2' /tmp/nslookup.out; then
    pass "udp:dns-explicit-server"
else
    fail "udp:dns-explicit-server"
    cat /tmp/nslookup.out 2>/dev/null || true
fi

cp /etc/resolv.conf /tmp/resolv.conf.before 2>/dev/null || true
printf 'nameserver 10.0.2.2\noptions timeout:2 attempts:1\n' > /etc/resolv.conf
if timeout 20 getent ahostsv4 ryos.test >/tmp/getent.out 2>&1 && grep -q '10.0.2.2' /tmp/getent.out; then
    pass "libc:getaddrinfo-via-resolv-conf"
else
    fail "libc:getaddrinfo-via-resolv-conf"
    cat /tmp/getent.out 2>/dev/null || true
fi
cp /tmp/resolv.conf.before /etc/resolv.conf 2>/dev/null || true

# Git 本地对象/索引/提交路径。
mkdir -p /tmp/git-local
if cd /tmp/git-local && git init -q && \
        git config user.name RyOS-Probe && git config user.email probe@ryos.invalid && \
        printf 'local-ok\n' > data.txt && git add data.txt && \
        git commit -q -m local && git rev-parse --verify HEAD >/tmp/git-local-head; then
    pass "git:local-repository"
else
    fail "git:local-repository"
fi
cd /tmp || exit 1

if timeout 30 git clone http://10.0.2.2:18080/fixture.git /tmp/git-http >/tmp/git-http.log 2>&1 && \
        grep -q '^RYOS_GIT_FIXTURE_OK$' /tmp/git-http/README.txt; then
    pass "git:http-transport"
else
    fail "git:http-transport"
    cat /tmp/git-http.log 2>/dev/null || true
fi

if timeout 30 git clone git://10.0.2.2:9418/fixture.git /tmp/git-native >/tmp/git-native.log 2>&1 && \
        grep -q '^RYOS_GIT_FIXTURE_OK$' /tmp/git-native/README.txt; then
    pass "git:native-transport"
else
    fail "git:native-transport"
    cat /tmp/git-native.log 2>/dev/null || true
fi

# 反向连接：宿主经 QEMU hostfwd 访问客户机监听端口。最终是否命中由容器侧
# probe-container.sh 独立判定，避免客户机伪造宿主观测结果。
(
    printf 'HTTP/1.0 200 OK\r\nContent-Length: 23\r\nConnection: close\r\n\r\nRYOS_HOSTFWD_INBOUND_OK\n' | \
        nc -l -p 5555 > /tmp/nc-inbound-request
) >/tmp/nc-inbound.log 2>&1 &
inbound_pid=$!
sleep 5
kill "$inbound_pid" 2>/dev/null || true
pass "tcp:guest-listen-completed-host-verdict-follows"

# 公网只作软检查，不影响离线核心结论；它用于确认 slirp→宿主真实网络、
# 公网 DNS、TLS 与 CA 链在当前环境是否同时可用。
printf 'nameserver 10.0.2.3\noptions timeout:2 attempts:1\n' > /etc/resolv.conf
if timeout 20 nslookup example.com >/tmp/public-dns.out 2>&1; then
    echo "[NET SOFT PASS] public-dns"
else
    echo "[NET SOFT SKIP] public-dns unavailable"
fi
if timeout 30 wget -q -O /tmp/public-https.out https://example.com/; then
    echo "[NET SOFT PASS] public-https"
else
    echo "[NET SOFT SKIP] public-https unavailable"
fi
cp /tmp/resolv.conf.before /etc/resolv.conf 2>/dev/null || true

echo "[NET] summary pass=$pass_count fail=$fail_count"
if [ "$fail_count" -eq 0 ]; then
    echo "[RYOS_PROBE_RESULT] status=PASS probe=network pass=$pass_count fail=0"
    exit 0
fi
echo "[RYOS_PROBE_RESULT] status=FAIL probe=network pass=$pass_count fail=$fail_count"
exit 1
