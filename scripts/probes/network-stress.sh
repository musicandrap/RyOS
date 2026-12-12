#!/bin/sh

# 对网络工具常用的“短连接风暴”做确定性复测。服务端由
# PROBE_NETLAB=1 在 QEMU 所在容器中提供，不依赖公网。
set -u

pass_count=0
fail_count=0

pass() {
    pass_count=$((pass_count + 1))
    echo "[NETSTRESS PASS] $1"
}

fail() {
    fail_count=$((fail_count + 1))
    echo "[NETSTRESS FAIL] $1"
}

wget_batch() {
    label="$1"
    index=1
    while [ "$index" -le 20 ]; do
        output="/tmp/wget-${label}-${index}.out"
        log="/tmp/wget-${label}-${index}.log"
        if timeout 10 wget -S -O "$output" \
                http://10.0.2.2:18080/fixture.txt >"$log" 2>&1 &&
                grep -q '^RYOS_HTTP_FIXTURE_OK$' "$output"; then
            :
        else
            fail "wget:${label}:iteration=${index}"
            cat "$log" 2>/dev/null || true
        fi
        index=$((index + 1))
    done
    [ "$fail_count" -ne 0 ] || pass "wget:${label}:20/20"
}

echo "[NETSTRESS] begin"
wget_batch before-loopback

# 在两批出站连接中间插入回环 listen/connect/close，检查回环连接的关闭状态
# 是否会污染下一条真实 VirtIO TCP 连接。
(
    printf 'HTTP/1.0 200 OK\r\nContent-Length: 22\r\nConnection: close\r\n\r\nRYOS_LOOPBACK_HTTP_OK\n' |
        nc -l -p 18081 > /tmp/nc-loop-request
) >/tmp/nc-loop.log 2>&1 &
loop_pid=$!
sleep 1
if timeout 10 wget -q -O /tmp/loop.out http://127.0.0.1:18081/ &&
        grep -q '^RYOS_LOOPBACK_HTTP_OK$' /tmp/loop.out; then
    pass loopback-between-batches
else
    fail loopback-between-batches
    cat /tmp/nc-loop.log 2>/dev/null || true
fi
kill "$loop_pid" 2>/dev/null || true
wait "$loop_pid" 2>/dev/null || true

wget_batch after-loopback

printf 'nameserver 10.0.2.2\noptions timeout:2 attempts:1\n' > /etc/resolv.conf
index=1
dns_failed=0
while [ "$index" -le 10 ]; do
    if timeout 10 getent ahostsv4 ryos.test >"/tmp/getent-${index}.out" 2>&1 &&
            grep -q '10.0.2.2' "/tmp/getent-${index}.out"; then
        :
    else
        dns_failed=$((dns_failed + 1))
        fail "getaddrinfo:iteration=${index}"
        cat "/tmp/getent-${index}.out" 2>/dev/null || true
    fi
    index=$((index + 1))
done
[ "$dns_failed" -ne 0 ] || pass getaddrinfo-10/10

index=1
git_failed=0
while [ "$index" -le 5 ]; do
    destination="/tmp/git-http-${index}"
    if timeout 20 git clone -q http://10.0.2.2:18080/fixture.git "$destination" &&
            grep -q '^RYOS_GIT_FIXTURE_OK$' "$destination/README.txt"; then
        :
    else
        git_failed=$((git_failed + 1))
        fail "git-http:iteration=${index}"
    fi
    index=$((index + 1))
done
[ "$git_failed" -ne 0 ] || pass git-http-5/5

# 与容器侧 hostfwd 检查器闭合；该结果由宿主侧独立裁决。
(
    printf 'HTTP/1.0 200 OK\r\nContent-Length: 23\r\nConnection: close\r\n\r\nRYOS_HOSTFWD_INBOUND_OK\n' |
        nc -l -p 5555 > /tmp/nc-inbound-request
) >/tmp/nc-inbound.log 2>&1 &
inbound_pid=$!
sleep 5
kill "$inbound_pid" 2>/dev/null || true

echo "[NETSTRESS] summary pass=$pass_count fail=$fail_count"
if [ "$fail_count" -eq 0 ]; then
    echo "[RYOS_PROBE_RESULT] status=PASS probe=network-stress"
    exit 0
fi
echo "[RYOS_PROBE_RESULT] status=FAIL probe=network-stress fail=$fail_count"
exit 1
