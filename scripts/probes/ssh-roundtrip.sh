#!/bin/sh

# Dropbear + RyOS 非阻塞 TCP connect 专项：成功连接、拒绝连接和 Git SSH
# 写回都必须闭环。端点由 scripts/onsite/probe-container.sh 在离线容器内提供。

pass_count=0
fail_count=0

pass() {
    pass_count=$((pass_count + 1))
    echo "[SSH PASS] $1"
}

fail() {
    fail_count=$((fail_count + 1))
    echo "[SSH FAIL] $1"
    if [ -n "${2:-}" ] && [ -f "$2" ]; then
        sed -n '1,120p' "$2"
    fi
}

printf '%s' \
    'AAAAC3NzaC1lZDI1NTE5AAAAQERArxypGIswrZP6cXp8JRJlMieuYn8gr2cW95dnufbJO68SkLmxDIZ0rMf58UbQa44sDuDOiuqTnrgHLkvdtrU=' |
    base64 -d >/tmp/ryos-netlab-key.dropbear
chmod 600 /tmp/ryos-netlab-key.dropbear

ssh_command='dbclient -y -i /tmp/ryos-netlab-key.dropbear -p 2222'
if timeout 30 sh -c "$ssh_command ryos@10.0.2.2 'printf RYOS_SSH_EXEC_OK'" \
        >/tmp/ssh-exec.log 2>&1 && grep -q 'RYOS_SSH_EXEC_OK' /tmp/ssh-exec.log; then
    pass 'dbclient:connect-auth-exec'
else
    fail 'dbclient:connect-auth-exec' /tmp/ssh-exec.log
fi

# 未监听端口必须快速、明确失败，不能误报成功或永久挂在 EINPROGRESS。
if timeout 20 dbclient -y -p 2223 10.0.2.2 true >/tmp/ssh-refused.log 2>&1; then
    fail 'dbclient:refused-port-reported-success' /tmp/ssh-refused.log
else
    rc=$?
    if [ "$rc" -eq 124 ]; then
        fail 'dbclient:refused-port-timeout' /tmp/ssh-refused.log
    else
        pass 'dbclient:refused-port-fast-failure'
    fi
fi

export GIT_SSH_COMMAND="$ssh_command"
export GIT_SSH_VARIANT=simple
source_dir=/tmp/ssh-git-source
verify_dir=/tmp/ssh-git-verify
rm -rf "$source_dir" "$verify_dir"
remote='ryos@10.0.2.2:/run-image/netlab/http/fixture.git'
if timeout 60 git clone "$remote" "$source_dir" >/tmp/ssh-git-clone.log 2>&1 &&
        grep -q '^RYOS_GIT_FIXTURE_OK$' "$source_dir/README.txt" &&
        git -C "$source_dir" config user.name RyOS-Probe &&
        git -C "$source_dir" config user.email probe@ryos.invalid &&
        printf 'RYOS_SSH_PUSH_OK\n' >"$source_dir/ssh.txt" &&
        git -C "$source_dir" add ssh.txt &&
        git -C "$source_dir" commit -q -m 'ssh roundtrip' &&
        timeout 60 git -C "$source_dir" push origin HEAD:master >/tmp/ssh-git-push.log 2>&1 &&
        timeout 60 git clone "$remote" "$verify_dir" >/tmp/ssh-git-verify.log 2>&1 &&
        grep -q '^RYOS_SSH_PUSH_OK$' "$verify_dir/ssh.txt"; then
    pass 'git:ssh:clone-commit-push-reclone'
else
    fail 'git:ssh:roundtrip' /tmp/ssh-git-clone.log
    sed -n '1,120p' /tmp/ssh-git-push.log 2>/dev/null || true
    sed -n '1,120p' /tmp/ssh-git-verify.log 2>/dev/null || true
fi

# PROBE_NETLAB 同时验证 QEMU hostfwd 的宿主→客户机方向；专项脚本也必须
# 提供一次性监听端，不能让 SSH 全通过却被通用运行器判成无效实验。
(
    printf 'HTTP/1.0 200 OK\r\nContent-Length: 23\r\nConnection: close\r\n\r\nRYOS_HOSTFWD_INBOUND_OK\n' |
        nc -l -p 5555 >/tmp/ssh-inbound-request
) >/tmp/ssh-inbound.log 2>&1 &
inbound_pid=$!
sleep 5
kill "$inbound_pid" 2>/dev/null || true

echo "[SSH] summary pass=$pass_count fail=$fail_count"
if [ "$fail_count" -eq 0 ]; then
    echo "[RYOS_PROBE_RESULT] status=PASS probe=ssh-roundtrip pass=$pass_count"
    exit 0
fi
echo "[RYOS_PROBE_RESULT] status=FAIL probe=ssh-roundtrip pass=$pass_count fail=$fail_count"
exit 1
