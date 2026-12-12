#!/usr/bin/env bash

# probe-run.sh 的容器内执行器。不要直接在宿主机调用。
set -euo pipefail

if [ "$#" -ne 7 ]; then
    echo "probe-container.sh: expected 7 arguments" >&2
    exit 2
fi

target="$1"
image_var="$2"
probe_name="$3"
smp="$4"
mem="$5"
timeout_s="$6"
netlab="$7"

service_pids=()
stop_services() {
    local pid
    for pid in "${service_pids[@]:-}"; do
        [ -z "$pid" ] || kill "$pid" 2>/dev/null || true
    done
    for pid in "${service_pids[@]:-}"; do
        [ -z "$pid" ] || wait "$pid" 2>/dev/null || true
    done
}
trap stop_services EXIT HUP INT TERM

start_netlab() {
    local root=/run-image/netlab
    local hostfwd_mode="${PROBE_HOSTFWD_MODE:-http}"
    mkdir -p "$root/http" "$root/work" "$root/ssh" /run/sshd
    printf 'RYOS_HTTP_FIXTURE_OK\n' > "$root/http/fixture.txt"

    git -C "$root/work" init -q
    git -C "$root/work" config user.name RyOS-Probe
    git -C "$root/work" config user.email probe@ryos.invalid
    printf 'RYOS_GIT_FIXTURE_OK\n' > "$root/work/README.txt"
    git -C "$root/work" add README.txt
    git -C "$root/work" commit -q -m fixture
    git clone -q --bare "$root/work" "$root/http/fixture.git"
    git -C "$root/http/fixture.git" update-server-info
    git -C "$root/http/fixture.git" config http.receivepack true
    git -C "$root/http/fixture.git" config daemon.receivepack true

    python3 -m http.server 18080 --bind 0.0.0.0 --directory "$root/http" \
        > "$root/http-server.log" 2>&1 &
    service_pids+=("$!")
    python3 scripts/onsite/netlab-git-http.py 0.0.0.0 18082 "$root/http" \
        > "$root/git-http-server.log" 2>&1 &
    service_pids+=("$!")
    # 固定测试证书只用于完全离线的 ryos.test。SAN 同时覆盖 DNS 名与
    # 10.0.2.2，使客户机可执行真实 CA/主机名验证，而不是跳过 TLS 校验。
    install -m 644 scripts/onsite/netlab-tls.crt "$root/tls.crt"
    install -m 600 scripts/onsite/netlab-tls.key "$root/tls.key"
    python3 scripts/onsite/netlab-git-http.py 0.0.0.0 18443 "$root/http" \
        "$root/tls.crt" "$root/tls.key" > "$root/git-https-server.log" 2>&1 &
    service_pids+=("$!")
    git daemon --reuseaddr --export-all --base-path="$root/http" \
        --listen=0.0.0.0 --port=9418 "$root/http" \
        > "$root/git-daemon.log" 2>&1 &
    service_pids+=("$!")
    python3 scripts/onsite/netlab-dns.py 0.0.0.0 53 10.0.2.2 \
        > "$root/dns.log" 2>&1 &
    service_pids+=("$!")
    python3 scripts/onsite/netlab-http-edge.py 0.0.0.0 18083 \
        > "$root/http-edge.log" 2>&1 &
    service_pids+=("$!")

    if command -v sshd >/dev/null 2>&1; then
        id ryos >/dev/null 2>&1 || useradd -m -s /bin/bash ryos
        # useradd 在 Ubuntu 中默认创建锁定账户；sshd 会在公钥校验前直接拒绝。
        # 删除临时账户的密码字段，同时保持 PasswordAuthentication=no，故仍只能使用测试密钥。
        passwd -d ryos >/dev/null
        install -d -m 700 -o ryos -g ryos /home/ryos/.ssh
        install -m 600 -o ryos -g ryos scripts/onsite/netlab-test-key.pub \
            /home/ryos/.ssh/authorized_keys
        chmod -R a+rwX "$root/http/fixture.git"
        runuser -u ryos -- git config --global --add safe.directory "$root/http/fixture.git"
        ssh-keygen -q -t ed25519 -N '' -f "$root/ssh/host-key"
        cat > "$root/ssh/sshd_config" <<EOF
Port 2222
ListenAddress 0.0.0.0
HostKey $root/ssh/host-key
PidFile $root/ssh/sshd.pid
AuthorizedKeysFile .ssh/authorized_keys
PermitRootLogin no
PasswordAuthentication no
KbdInteractiveAuthentication no
UsePAM no
StrictModes yes
AllowUsers ryos
LogLevel VERBOSE
EOF
        sshd -t -f "$root/ssh/sshd_config"
        /usr/sbin/sshd -D -e -f "$root/ssh/sshd_config" > "$root/ssh-server.log" 2>&1 &
        service_pids+=("$!")
        local ssh_ready=0
        local attempt
        for attempt in {1..20}; do
            if ssh -i scripts/onsite/netlab-test-key -p 2222 \
                    -o BatchMode=yes -o StrictHostKeyChecking=no \
                    -o UserKnownHostsFile=/dev/null \
                    ryos@127.0.0.1 'git --version' > "$root/ssh-preflight.log" 2>&1; then
                ssh_ready=1
                break
            fi
            sleep 0.1
        done
        if [ "$ssh_ready" -ne 1 ]; then
            cat "$root/ssh-preflight.log" >&2 || true
            cat "$root/ssh-server.log" >&2 || true
            return 1
        fi
        printf 'enabled\n' > "$root/ssh.result"
    else
        printf 'unavailable\n' > "$root/ssh.result"
    fi

    case "$hostfwd_mode" in
        http)
            # QEMU 的 hostfwd 把容器 5555 转发到客户机 5555。这里持续等待
            # 客户机 HTTP 服务出现，验证 listen/accept/recv/send 完整路径。
            (
                if curl -fsS --connect-timeout 1 --max-time "$timeout_s" \
                        --retry "$timeout_s" --retry-delay 1 --retry-connrefused --retry-all-errors \
                        -o "$root/host-inbound.body" http://127.0.0.1:5555/inbound.txt \
                        > "$root/host-inbound-curl.log" 2>&1 && \
                        grep -q '^RYOS_HOSTFWD_INBOUND_OK$' "$root/host-inbound.body"; then
                    printf 'HOST_INBOUND_PASS\n' > "$root/host-inbound.result"
                    exit 0
                fi
                printf 'HOST_INBOUND_FAIL\n' > "$root/host-inbound.result"
                exit 1
            ) &
            service_pids+=("$!")
            ;;
        ssh)
            # 客户机在 5555 启动注入的 Dropbear。宿主 OpenSSH 必须完成登录、
            # 命令执行和双向 scp；这条路径不与 HTTP hostfwd 并发占端口。
            (
                printf 'RYOS_HOST_TO_GUEST_SCP_OK\n' > "$root/host-to-guest.txt"
                local attempt
                for attempt in $(seq 1 "$timeout_s"); do
                    if ssh -i scripts/onsite/netlab-test-key -p 5555 \
                            -o BatchMode=yes -o ConnectTimeout=1 \
                            -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null \
                            root@127.0.0.1 'printf RYOS_GUEST_SSHD_OK' \
                            > "$root/guest-sshd-exec.log" 2>&1; then
                        break
                    fi
                    sleep 1
                done
                if ! grep -q 'RYOS_GUEST_SSHD_OK' "$root/guest-sshd-exec.log" 2>/dev/null; then
                    printf 'HOST_INBOUND_FAIL\n' > "$root/host-inbound.result"
                    exit 1
                fi
                if ! scp -O -q -i scripts/onsite/netlab-test-key -P 5555 \
                        -o BatchMode=yes -o StrictHostKeyChecking=no \
                        -o UserKnownHostsFile=/dev/null \
                        "$root/host-to-guest.txt" root@127.0.0.1:/tmp/host-to-guest.txt \
                        > "$root/guest-sshd-scp-put.log" 2>&1; then
                    printf 'HOST_INBOUND_FAIL\n' > "$root/host-inbound.result"
                    exit 1
                fi
                if ! scp -O -q -i scripts/onsite/netlab-test-key -P 5555 \
                        -o BatchMode=yes -o StrictHostKeyChecking=no \
                        -o UserKnownHostsFile=/dev/null \
                        root@127.0.0.1:/tmp/guest-to-host.txt "$root/guest-to-host.txt" \
                        > "$root/guest-sshd-scp-get.log" 2>&1 ||
                        ! grep -q '^RYOS_GUEST_TO_HOST_SCP_OK$' "$root/guest-to-host.txt"; then
                    printf 'HOST_INBOUND_FAIL\n' > "$root/host-inbound.result"
                    exit 1
                fi
                ssh -i scripts/onsite/netlab-test-key -p 5555 \
                    -o BatchMode=yes -o StrictHostKeyChecking=no \
                    -o UserKnownHostsFile=/dev/null root@127.0.0.1 \
                    'touch /tmp/ryos-host-sshd.done' \
                    > "$root/guest-sshd-finish.log" 2>&1
                printf 'HOST_INBOUND_PASS\n' > "$root/host-inbound.result"
            ) &
            service_pids+=("$!")
            ;;
        off)
            printf 'HOST_INBOUND_SKIP\n' > "$root/host-inbound.result"
            ;;
    esac
    echo "[NETLAB] HTTP=10.0.2.2:18080 HTTP_EDGE=10.0.2.2:18083 GIT_HTTP=10.0.2.2:18082 HTTPS=10.0.2.2:18443 DNS=10.0.2.2:53 GIT=10.0.2.2:9418 SSH=10.0.2.2:2222 HOSTFWD=:5555/$hostfwd_mode"
}

make clean
if [ "$netlab" = 1 ]; then
    start_netlab
fi

make_args=(
    "$target"
    "$image_var=/run-image/rootfs.img"
    "PROBE=/probe-input/$probe_name"
    "SMP=$smp"
    "MEM=$mem"
)
if [ "$netlab" = 1 ]; then
    make_args+=(
        "NET_OUTBOUND=1"
        "PCAP=1"
        "PCAP_FILE=/run-image/netlab/net.pcap"
        "PROBE_VERBOSE=${PROBE_VERBOSE:-0}"
    )
fi

set +e
timeout --foreground "${timeout_s}s" make "${make_args[@]}"
rc=$?
set -e

if [ "$netlab" = 1 ]; then
    if grep -q '^HOST_INBOUND_SKIP$' /run-image/netlab/host-inbound.result 2>/dev/null; then
        echo "[NETLAB_HOST_INBOUND] status=SKIP"
    elif grep -q '^HOST_INBOUND_PASS$' /run-image/netlab/host-inbound.result 2>/dev/null; then
        echo "[NETLAB_HOST_INBOUND] status=PASS mode=${PROBE_HOSTFWD_MODE:-http}"
    else
        echo "[NETLAB_HOST_INBOUND] status=FAIL"
        [ "$rc" -ne 0 ] || rc=20
    fi
fi
exit "$rc"
