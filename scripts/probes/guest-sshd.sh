#!/bin/sh

# 在客户机内启动注入的 Dropbear 服务端；宿主侧通过 QEMU hostfwd 完成
# OpenSSH 登录与双向 scp。此脚本只用于官方镜像副本，不修改压缩母盘。

pass_count=0
fail_count=0

pass() {
    pass_count=$((pass_count + 1))
    echo "[GUEST SSHD PASS] $1"
}

fail() {
    fail_count=$((fail_count + 1))
    echo "[GUEST SSHD FAIL] $1"
    if [ -n "${2:-}" ] && [ -f "$2" ]; then
        sed -n '1,160p' "$2"
    fi
}

for tool in dropbear dropbearkey scp; do
    if command -v "$tool" >/dev/null 2>&1; then
        pass "tool:$tool"
    else
        fail "tool:$tool"
    fi
done

mkdir -p /root/.ssh
chmod 700 /root/.ssh
cat >/root/.ssh/authorized_keys <<'EOF'
ssh-ed25519 AAAAC3NzaC1lZDI1NTE5AAAAIDuvEpC5sQyGdKzH+fFG0GuOLA7gzorqk564By5L3ba1 ryos-netlab-test-only
EOF
chmod 600 /root/.ssh/authorized_keys

rm -f /tmp/ryos-dropbear-host-key /tmp/ryos-dropbear.log \
    /tmp/ryos-host-sshd.done /tmp/host-to-guest.txt
printf 'RYOS_GUEST_TO_HOST_SCP_OK\n' >/tmp/guest-to-host.txt

if dropbearkey -t ed25519 -f /tmp/ryos-dropbear-host-key \
        >/tmp/ryos-dropbear-key.log 2>&1; then
    pass 'host-key:generate-ed25519'
else
    fail 'host-key:generate-ed25519' /tmp/ryos-dropbear-key.log
fi

dropbear -F -s -p 5555 -r /tmp/ryos-dropbear-host-key \
    >/tmp/ryos-dropbear.log 2>&1 &
server_pid=$!

ready=0
for _ in $(seq 1 120); do
    if [ -f /tmp/ryos-host-sshd.done ]; then
        ready=1
        break
    fi
    if ! kill -0 "$server_pid" 2>/dev/null; then
        break
    fi
    sleep 1
done

if [ "$ready" -eq 1 ]; then
    pass 'hostfwd:ssh-exec-finished'
else
    fail 'hostfwd:ssh-exec-finished' /tmp/ryos-dropbear.log
fi

if grep -q '^RYOS_HOST_TO_GUEST_SCP_OK$' /tmp/host-to-guest.txt 2>/dev/null; then
    pass 'hostfwd:scp-host-to-guest'
else
    fail 'hostfwd:scp-host-to-guest' /tmp/ryos-dropbear.log
fi

kill "$server_pid" 2>/dev/null || true
wait "$server_pid" 2>/dev/null || true

echo "[GUEST SSHD] summary pass=$pass_count fail=$fail_count"
if [ "$fail_count" -eq 0 ]; then
    echo "[RYOS_PROBE_RESULT] status=PASS probe=guest-sshd pass=$pass_count"
    exit 0
fi
echo "[RYOS_PROBE_RESULT] status=FAIL probe=guest-sshd pass=$pass_count fail=$fail_count"
exit 1
