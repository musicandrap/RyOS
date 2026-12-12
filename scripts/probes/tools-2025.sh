#!/bin/sh

# 2025 现场题工具链闭环：只访问 probe-container.sh 提供的离线端点。
# 覆盖 Wget HTTP/HTTPS、Git 本地对象库、smart HTTP/HTTPS/SSH push/pull，
# 以及 git:// upload-pack。任何一项失败都会保留对应日志并使探针失败。

pass_count=0
fail_count=0

pass() {
    pass_count=$((pass_count + 1))
    echo "[TOOLS2025 PASS] $1"
}

fail() {
    fail_count=$((fail_count + 1))
    echo "[TOOLS2025 FAIL] $1"
    if [ -n "${2:-}" ] && [ -f "$2" ]; then
        sed -n '1,120p' "$2"
    fi
}

run_logged() {
    log_file="$1"
    shift
    timeout 90 "$@" >"$log_file" 2>&1
}

git_identity() {
    git -C "$1" config user.name RyOS-Probe &&
        git -C "$1" config user.email probe@ryos.invalid
}

git_roundtrip() {
    transport="$1"
    url="$2"
    source_dir="/tmp/git-${transport}-source"
    verify_dir="/tmp/git-${transport}-verify"
    clone_log="/tmp/git-${transport}-clone.log"
    push_log="/tmp/git-${transport}-push.log"
    verify_log="/tmp/git-${transport}-verify.log"
    rm -rf "$source_dir" "$verify_dir"

    if ! run_logged "$clone_log" git clone "$url" "$source_dir"; then
        fail "git:${transport}:clone" "$clone_log"
        return
    fi
    if ! grep -q '^RYOS_GIT_FIXTURE_OK$' "$source_dir/README.txt"; then
        fail "git:${transport}:fixture-mismatch" "$clone_log"
        return
    fi
    if ! git_identity "$source_dir"; then
        fail "git:${transport}:identity"
        return
    fi
    marker="RYOS_${transport}_PUSH_OK"
    printf '%s\n' "$marker" >"$source_dir/${transport}.txt"
    if ! git -C "$source_dir" add "${transport}.txt" ||
            ! git -C "$source_dir" commit -q -m "${transport} roundtrip"; then
        fail "git:${transport}:commit"
        return
    fi
    if ! run_logged "$push_log" git -C "$source_dir" push origin HEAD:master; then
        fail "git:${transport}:push" "$push_log"
        return
    fi
    if ! run_logged "$verify_log" git clone "$url" "$verify_dir"; then
        fail "git:${transport}:reclone" "$verify_log"
        return
    fi
    if grep -q "^${marker}$" "$verify_dir/${transport}.txt"; then
        pass "git:${transport}:clone-commit-push-reclone"
    else
        fail "git:${transport}:remote-update-not-visible" "$verify_log"
    fi
}

echo '[TOOLS2025] begin'
for tool in busybox git wget timeout gcc make cargo rustc; do
    if command -v "$tool" >/dev/null 2>&1; then
        pass "tool:${tool}=$(command -v "$tool")"
    else
        fail "tool:${tool}:missing"
    fi
done

printf 'nameserver 10.0.2.2\noptions timeout:2 attempts:1\n' >/etc/resolv.conf

cat >/tmp/ryos-netlab-ca.crt <<'EOF'
-----BEGIN CERTIFICATE-----
MIIC6jCCAdKgAwIBAgIJAMsqf4QkSHBWMA0GCSqGSIb3DQEBCwUAMBQxEjAQBgNV
BAMMCXJ5b3MudGVzdDAeFw0yNjA4MDMwNTMxNThaFw0zNjA3MzEwNTMxNThaMBQx
EjAQBgNVBAMMCXJ5b3MudGVzdDCCASIwDQYJKoZIhvcNAQEBBQADggEPADCCAQoC
ggEBANoaYjAmNq/d2aXwrnO3732lVDHoho9yaRBqA4/dxYoaIX0AsCMIGsUmAAA3
CCvXdf04KnvdglR86+t8h1Zx1jAFSHZAKbkXSfojAnuWkPQVWwR+xEmjyo4QtEoT
/6q2gIL5grJIXr5rOCp47LLe0vyeYGGmtkc2yegcAylzLxNjT16gSN+kuBvvsgfd
wf+zWuwyjh5CCq1sxFoPCSc0ZsRgTgpriTD+r6H32sMjIKzYxLsyK818IWeteDRd
PivuB62Ts5FAtba+udoAUFz5Gkb0Na0srdmoy5xfT3Z2zuz9nEFeBicwwqt0In41
C8DiFvMoJ7dvLSYg/bmF+EUi0hECAwEAAaM/MD0wGgYDVR0RBBMwEYIJcnlvcy50
ZXN0hwQKAAICMA8GA1UdEwEB/wQFMAMBAf8wDgYDVR0PAQH/BAQDAgKkMA0GCSqG
SIb3DQEBCwUAA4IBAQAoEnCXpZ7534fnolC85jkBzU+WK/Ts5rZPhEwBH5iyA87A
wVm0qccnlwgwz/sTewDFQFued96YwX/zGnQnhy1OUCAa8k1jLZG2h/EzZ9/vTLw7
a46Zb6ucEMMS73fRiVuQrX8ybUpNFD9t8SGLr4x45CB2I8awlNHt3U4fU6ffScUz
tBCup1Ul+c9M9oBQwfGR82IivNUWStgBSJ5OntFKv3RP8NTDKEeKxKC276Hf3fnB
v9HcKjl7TRlSllJwcws++XiyZ2Yw/vdIjUCv/RWL6vvaTGcVmC0rp9QcQJFxwVzt
CLjzusw5Tku0odRvkM2sBY64XOvYwd2wDnCbpij6
-----END CERTIFICATE-----
EOF
export SSL_CERT_FILE=/tmp/ryos-netlab-ca.crt
export GIT_SSL_CAINFO=/tmp/ryos-netlab-ca.crt

if getent hosts ryos.test >/tmp/dns-result 2>/tmp/dns.log &&
        grep -q '^10\.0\.2\.2[[:space:]]' /tmp/dns-result; then
    pass 'dns:getaddrinfo'
else
    fail 'dns:getaddrinfo' /tmp/dns.log
fi

# Transport tests use the numeric endpoint so DNS and transport failures stay
# separable.  The DNS ABI is tested immediately above with the same resolver.
if run_logged /tmp/wget-http.log wget -q -O /tmp/http-fixture http://10.0.2.2:18080/fixture.txt &&
        grep -q '^RYOS_HTTP_FIXTURE_OK$' /tmp/http-fixture; then
    pass 'wget:http'
else
    fail 'wget:http' /tmp/wget-http.log
fi

# 公开盘提供的是 BusyBox wget，不支持 GNU Wget 的 --ca-certificate。
# SSL_CERT_FILE 已在上文设置；HTTPS 使用证书 SAN 覆盖的数值地址，让 TLS
# 校验与 DNS ABI 分开归因，避免已知的 AF_INET6 不支持阻断 IPv4 传输测试。
if run_logged /tmp/wget-https.log wget -q -O /tmp/https-info \
        'https://10.0.2.2:18443/fixture.git/info/refs?service=git-upload-pack' &&
        test -s /tmp/https-info; then
    pass 'wget:https-tls'
else
    fail 'wget:https-tls' /tmp/wget-https.log
fi

rm -rf /tmp/git-local-2025
if mkdir /tmp/git-local-2025 && git -C /tmp/git-local-2025 init -q &&
        git_identity /tmp/git-local-2025 &&
        printf 'local-v1\n' >/tmp/git-local-2025/data.txt &&
        git -C /tmp/git-local-2025 add data.txt &&
        git -C /tmp/git-local-2025 commit -q -m first &&
        printf 'local-v2\n' >>/tmp/git-local-2025/data.txt &&
        git -C /tmp/git-local-2025 diff --exit-code --quiet --cached &&
        test "$(git -C /tmp/git-local-2025 rev-list --count HEAD)" = 1; then
    pass 'git:local-init-add-commit-diff-log'
else
    fail 'git:local-init-add-commit-diff-log'
fi

git_roundtrip http 'http://10.0.2.2:18082/fixture.git'
git_roundtrip https 'https://10.0.2.2:18443/fixture.git'

cat >/tmp/ryos-netlab-key <<'EOF'
-----BEGIN OPENSSH PRIVATE KEY-----
b3BlbnNzaC1rZXktdjEAAAAABG5vbmUAAAAEbm9uZQAAAAAAAAABAAAAMwAAAAtzc2gtZW
QyNTUxOQAAACA7rxKQubEMhnSsx/nxRtBrjiwO4M6K6pOeuAcuS922tQAAAJghFuTIIRbk
yAAAAAtzc2gtZWQyNTUxOQAAACA7rxKQubEMhnSsx/nxRtBrjiwO4M6K6pOeuAcuS922tQ
AAAEBEQK8cqRiLMK2T+nF6fCUSZTInrmJ/IK9nFveXZ7n2yTuvEpC5sQyGdKzH+fFG0GuO
LA7gzorqk564By5L3ba1AAAAFXJ5b3MtbmV0bGFiLXRlc3Qtb25seQ==
-----END OPENSSH PRIVATE KEY-----
EOF
chmod 600 /tmp/ryos-netlab-key
# dbclient 的 -i 只接受 Dropbear 二进制私钥，不能直接读取上面的 OpenSSH
# 文本封装。两份数据对应同一把 Ed25519 密钥，因此服务端只需维护一个
# authorized_keys 公钥。这里内嵌 Base64 是为了让探针仍保持纯文本、可审计。
printf '%s' \
    'AAAAC3NzaC1lZDI1NTE5AAAAQERArxypGIswrZP6cXp8JRJlMieuYn8gr2cW95dnufbJO68SkLmxDIZ0rMf58UbQa44sDuDOiuqTnrgHLkvdtrU=' |
    base64 -d >/tmp/ryos-netlab-key.dropbear
chmod 600 /tmp/ryos-netlab-key.dropbear
ssh_transport_ready=0
if command -v ssh >/dev/null 2>&1; then
    export GIT_SSH_COMMAND='ssh -i /tmp/ryos-netlab-key -p 2222 -o BatchMode=yes -o StrictHostKeyChecking=no -o UserKnownHostsFile=/dev/null'
    unset GIT_SSH_VARIANT
    pass "tool:ssh=$(command -v ssh)"
    ssh_transport_ready=1
elif command -v dbclient >/dev/null 2>&1; then
    export GIT_SSH_COMMAND='dbclient -y -i /tmp/ryos-netlab-key.dropbear -p 2222'
    export GIT_SSH_VARIANT=simple
    pass "tool:ssh=dbclient:$(command -v dbclient)"
    ssh_transport_ready=1
else
    fail 'tool:ssh-client:missing'
fi
if [ "$ssh_transport_ready" -eq 1 ]; then
    # simple 变体不允许 Git 再从 URL 解析端口；2222 已由 GIT_SSH_COMMAND 持有。
    git_roundtrip ssh 'ryos@10.0.2.2:/run-image/netlab/http/fixture.git'
fi

rm -rf /tmp/git-native-2025
if run_logged /tmp/git-native-2025.log git clone git://10.0.2.2:9418/fixture.git /tmp/git-native-2025 &&
        grep -q '^RYOS_GIT_FIXTURE_OK$' /tmp/git-native-2025/README.txt; then
    pass 'git:native-clone'
else
    fail 'git:native-clone' /tmp/git-native-2025.log
fi

# 现场题不是版本检查：编辑器必须真正落盘，编译器必须生成并执行新 ELF。
app_work=/tmp/ryos-onsite-apps
rm -rf "$app_work"
mkdir -p "$app_work"
printf 'before\n' > "$app_work/vim-test.txt"
if vim -Nu NONE -n -es -c '%s/before/after/' -c 'wq' "$app_work/vim-test.txt" \
        > /tmp/vim-edit.log 2>&1 && grep -qx after "$app_work/vim-test.txt"; then
    pass 'app:vim-edit-save'
else
    fail 'app:vim-edit-save' /tmp/vim-edit.log
fi

printf '#include <stdio.h>\nint main(void){puts("RYOS_GCC_OK");return 0;}\n' > "$app_work/hello.c"
if gcc -O2 "$app_work/hello.c" -o "$app_work/hello-c" > /tmp/gcc-build.log 2>&1 &&
        "$app_work/hello-c" > /tmp/gcc-run.log 2>&1 &&
        grep -qx RYOS_GCC_OK /tmp/gcc-run.log; then
    pass 'app:gcc-compile-run'
else
    fail 'app:gcc-compile-run' /tmp/gcc-build.log
    sed -n '1,80p' /tmp/gcc-run.log 2>/dev/null || true
fi

printf 'fn main() { println!("RYOS_RUSTC_OK"); }\n' > "$app_work/hello.rs"
if rustc -O "$app_work/hello.rs" -o "$app_work/hello-rust" > /tmp/rustc-build.log 2>&1 &&
        "$app_work/hello-rust" > /tmp/rustc-run.log 2>&1 &&
        grep -qx RYOS_RUSTC_OK /tmp/rustc-run.log; then
    pass 'app:rustc-compile-run'
else
    fail 'app:rustc-compile-run' /tmp/rustc-build.log
    sed -n '1,80p' /tmp/rustc-run.log 2>/dev/null || true
fi

# 反向验证由容器侧 curl 给最终结论；客户机只负责建立真实监听端。
(
    printf 'HTTP/1.0 200 OK\r\nContent-Length: 23\r\nConnection: close\r\n\r\nRYOS_HOSTFWD_INBOUND_OK\n' |
        nc -l -p 5555 >/tmp/tools2025-inbound-request
) >/tmp/tools2025-inbound.log 2>&1 &
inbound_pid=$!
sleep 20
kill "$inbound_pid" 2>/dev/null || true

echo "[TOOLS2025] summary pass=$pass_count fail=$fail_count"
if [ "$fail_count" -eq 0 ]; then
    echo "[RYOS_PROBE_RESULT] status=PASS probe=tools-2025 pass=$pass_count"
    exit 0
fi
echo "[RYOS_PROBE_RESULT] status=FAIL probe=tools-2025 pass=$pass_count fail=$fail_count"
exit 1
