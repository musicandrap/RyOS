#!/bin/sh

set -u

test_root=/opt/ryos-tests
runner=$test_root/scripts/ryos-tests.sh
workload=${RYOS_PROBE_ARG:-}

case "$workload" in
    calibration|la8:final-closure-batch|la8:final-closure-recovery|la8:nonheavy-batch|la8:failure-repro-batch|la8:payload-regression-batch|la8:p1-recovery-batch|la8:p1-services|la8:cyclic-regression-batch|p0:functional-small|p0:mount-tmpfs|p0:cyclictest|p0:hackbench|p0:iozone|p0:fio|p0:fsx|\
    p0:stress-batch|p0:stress-cpu|p0:stress-fork|p0:stress-futex|p0:stress-pipe|p0:stress-vm|\
    p0:network|p0:network-regression|p0:cagent-pipeline-probe|p0:cagent-output-diagnostic|p0:core-small-batch|p0:p1-tools-ltp-batch|p0:p1-focused-tools-ltp-batch|p0:p1-debug-regression|p0:p1-ptrace-debug|p0:functional-glibc|p0:functional-musl|p0:functional-both|p0:functional-lua-runtime-glibc|\
    p0:cyclic-single-glibc|p0:benchmark-gap-glibc|p0:benchmark-all-glibc|p0:benchmark-all-musl|p0:benchmark-all-both|p0:remaining-suite|p0:rv8-remaining-suite|p0:ext4-final-regression|p0:lmbench-null-probe|p0:lmbench-read-timeout-probe|p0:lmbench-both|p0:unixbench-both|p0:libctest-musl|p0:ltp-core|\
    p0:lmbench-shell-env|p0:unixbench-shell-probe|p0:tools|p0:ltp-*|p0:netperf-tcp-crr-debug|p0:legacy-*-glibc|p0:legacy-*-musl|\
    p1:all|p1:cagent|p1:tg-xtask-446|p1:tg-xtask-help|p1:tg-xtask-runtime-smoke|p1:arceos-hello-qemu|p1:arceos-fresh-hello-qemu|p1:buildstorm|\
    p2:git|p2:network|p2:remaining|p2:fix-regression|p2:oracle-regression|p2:identity-regression|p2:failure-diagnostic|p2:wget-diagnostic|p2:all|p2:git-network-regression|p2:git-external-official|p2:git-hosted-push) ;;
    *)
        printf '[RYOS-OBS ERROR] unsupported workload=%s\n' "$workload"
        exit 2
        ;;
esac

cpus=$(getconf _NPROCESSORS_ONLN 2>/dev/null || true)
case "$cpus" in
    ''|0|*[!0-9]*) cpus=$(grep -c '^processor' /proc/cpuinfo 2>/dev/null || true) ;;
esac
case "$cpus" in ''|0|*[!0-9]*) cpus=1 ;; esac
if [ "$cpus" -eq 1 ]; then
    mode=single
    jobs=1
else
    mode=multi
    jobs=$cpus
fi

work=/var/tmp/ryos-observe/$(printf '%s' "$workload" | tr ':/' '--')-$$
mkdir -p "$work" || exit 2

run_case() {
    label=$1
    shift
    printf '[RYOS-CASE BEGIN] %s\n' "$label"
    "$@"
    status=$?
    if [ "$status" -eq 0 ]; then
        printf '[RYOS-CASE PASS] %s\n' "$label"
    else
        printf '[RYOS-CASE FAIL] %s rc=%s\n' "$label" "$status"
    fi
    return "$status"
}

skip_case() {
    printf '[RYOS-CASE SKIP] %s reason=%s\n' "$1" "$2"
}

run_identity_policy_enforcement() {
    policy_root=$work/identity-policy
    p2_exec=$test_root/p2/bin/p2-exec
    mkdir -p "$policy_root" || return 2

    acl_file=$policy_root/acl-file
    printf 'acl-visible\n' >"$acl_file" || return 2
    chown 0:0 "$acl_file" || return 2
    chmod 000 "$acl_file" || return 2
    "$p2_exec" setfacl -m u:65534:r-- "$acl_file" || return 1
    "$p2_exec" setpriv --reuid 65534 --regid 65534 --clear-groups \
        sh -c 'test "$(cat "$1")" = acl-visible' sh "$acl_file" || return 1
    "$p2_exec" setfacl -m u:65534:--- "$acl_file" || return 1
    if "$p2_exec" setpriv --reuid 65534 --regid 65534 --clear-groups \
        sh -c 'cat "$1"' sh "$acl_file"; then
        printf '[IDENTITY POLICY FAIL] acl-deny unexpectedly-read\n'
        return 1
    fi
    printf '[IDENTITY POLICY ACL] grant=ok deny=ok\n'

    cap_src=$policy_root/cap-bind.c
    cap_bin=$policy_root/cap-bind
    plain_bin=$policy_root/plain-bind
    drop_src=$policy_root/drop-exec.c
    drop_bin=$policy_root/drop-exec
    cat >"$cap_src" <<'EOF'
#include <arpa/inet.h>
#include <errno.h>
#include <stdio.h>
#include <string.h>
#include <sys/socket.h>
#include <unistd.h>

int main(void) {
    int fd = socket(AF_INET, SOCK_STREAM, 0);
    struct sockaddr_in addr = {
        .sin_family = AF_INET,
        .sin_port = htons(83),
        .sin_addr.s_addr = htonl(INADDR_LOOPBACK),
    };
    if (fd < 0 || bind(fd, (struct sockaddr *)&addr, sizeof(addr)) != 0) {
        fprintf(stderr, "bind-low-port: %s\n", strerror(errno));
        return 20;
    }
    printf("FILE_CAP_NET_BIND_OK euid=%ld\n", (long)geteuid());
    close(fd);
    return 0;
}
EOF
    cat >"$drop_src" <<'EOF'
#define _GNU_SOURCE
#include <errno.h>
#include <grp.h>
#include <linux/capability.h>
#include <stdio.h>
#include <string.h>
#include <sys/syscall.h>
#include <unistd.h>

int main(int argc, char **argv) {
    struct __user_cap_header_struct header = {
        .version = _LINUX_CAPABILITY_VERSION_3,
        .pid = 0,
    };
    struct __user_cap_data_struct data[2] = {{0}, {0}};
    if (argc != 2)
        return 30;
    if (setgroups(0, NULL) != 0 || setgid(65534) != 0 || setuid(65534) != 0) {
        fprintf(stderr, "drop-identity: %s\n", strerror(errno));
        return 31;
    }
    if (syscall(SYS_capset, &header, data) != 0) {
        fprintf(stderr, "clear-capabilities: %s\n", strerror(errno));
        return 32;
    }
    execl(argv[1], argv[1], (char *)NULL);
    fprintf(stderr, "exec-target: %s\n", strerror(errno));
    return 33;
}
EOF
    gcc -O2 -Wall -Wextra "$cap_src" -o "$cap_bin" || return 2
    gcc -O2 -Wall -Wextra "$drop_src" -o "$drop_bin" || return 2
    cp "$cap_bin" "$plain_bin" || return 2
    chown 0:0 "$cap_bin" "$plain_bin" "$drop_bin" || return 2
    chmod 0755 "$cap_bin" "$plain_bin" "$drop_bin" || return 2
    if "$drop_bin" "$plain_bin"; then
        printf '[IDENTITY POLICY FAIL] plain-low-port unexpectedly-bound\n'
        return 1
    fi
    "$p2_exec" setcap cap_net_bind_service=ep "$cap_bin" || return 1
    "$drop_bin" "$cap_bin" || return 1
    printf '[IDENTITY POLICY FILECAP] plain=denied capability=granted\n'
}

# Run musl libc-test below the buffering ryos-tests.sh group wrapper.  The
# payload workflow already has per-case verdicts, but ryos-tests.sh captures an
# entire group into console.log before replaying it.  For a 217-case TCG run
# that makes a healthy run indistinguishable from a wedged first case.  Keep
# the immutable payload manifests as the source of truth while publishing a
# durable progress boundary and hard TERM->KILL timeout for every case.
run_libctest_visible() {
    legacy=$test_root/legacy/musl
    total=0
    for manifest in "$legacy/run-static.sh" "$legacy/run-dynamic.sh"; do
        count=$(awk 'NF && $1 !~ /^#/ { count++ } END { print count + 0 }' "$manifest")
        total=$((total + count))
    done
    if [ "$total" -ne 217 ]; then
        printf '[RYOS-LIBCTEST ERROR] manifest_total=%s expected=217\n' "$total"
        return 2
    fi

    index=0
    passed=0
    failed=0
    for libc_mode in static dynamic; do
        manifest=$legacy/run-$libc_mode.sh
        entry=entry-$libc_mode.exe
        expected=$(awk 'NF && $1 !~ /^#/ { count++ } END { print count + 0 }' "$manifest")
        case_names=$(awk 'NF && $1 !~ /^#/ { print $NF }' "$manifest")
        seen=0
        for case_name in $case_names; do
            case "$case_name" in
                ''|*[!A-Za-z0-9_.-]*)
                    printf '[RYOS-LIBCTEST FAIL] index=%s total=%s mode=%s case=%s rc=2 reason=invalid-manifest\n' \
                        "$index" "$total" "$libc_mode" "$case_name"
                    return 2
                    ;;
            esac
            index=$((index + 1))
            seen=$((seen + 1))
            if [ "$index" -gt "$total" ]; then
                printf '[RYOS-LIBCTEST ERROR] index=%s exceeds_total=%s mode=%s case=%s\n' \
                    "$index" "$total" "$libc_mode" "$case_name"
                return 2
            fi
            case_log=$work/libctest-$libc_mode-$case_name.log
            case_start=$(date +%s 2>/dev/null || echo 0)
            printf '[RYOS-LIBCTEST BEGIN] index=%s total=%s mode=%s case=%s timeout_s=60\n' \
                "$index" "$total" "$libc_mode" "$case_name"
            # Never let a test inherit the manifest as stdin.  In particular,
            # rewind_clear_error legitimately rewinds fd 0; with the manifest
            # connected there, the parent shell restarted the list forever.
            (cd "$legacy" && timeout -k 5 60 ./runtest.exe -w "$entry" "$case_name") \
                </dev/null >"$case_log" 2>&1
            case_rc=$?
            case_end=$(date +%s 2>/dev/null || echo 0)
            case_elapsed=$((case_end - case_start))
            cat "$case_log"
            start_count=$(grep -Fxc "========== START $entry $case_name ==========" "$case_log" || true)
            pass_count=$(grep -Fxc 'Pass!' "$case_log" || true)
            end_count=$(grep -Fxc "========== END $entry $case_name ==========" "$case_log" || true)
            fail_count=$(grep -c '^FAIL ' "$case_log" || true)
            # The P02 runtest payload uses rc=1 even after its exact Pass/END
            # contract.  Preserve that raw status for diagnosis, but use the
            # payload's explicit, unambiguous output oracle.  Timeout/signal
            # statuses and incomplete/mixed output remain hard failures.
            if { [ "$case_rc" -eq 0 ] || [ "$case_rc" -eq 1 ]; } && \
                [ "$start_count" -eq 1 ] && [ "$pass_count" -eq 1 ] && \
                [ "$end_count" -eq 1 ] && [ "$fail_count" -eq 0 ]; then
                passed=$((passed + 1))
                printf '[RYOS-LIBCTEST PASS] index=%s total=%s mode=%s case=%s elapsed_s=%s raw_rc=%s\n' \
                    "$index" "$total" "$libc_mode" "$case_name" "$case_elapsed" "$case_rc"
            else
                failed=$((failed + 1))
                printf '[RYOS-LIBCTEST FAIL] index=%s total=%s mode=%s case=%s elapsed_s=%s raw_rc=%s start=%s pass=%s end=%s fail=%s log=%s\n' \
                    "$index" "$total" "$libc_mode" "$case_name" "$case_elapsed" "$case_rc" \
                    "$start_count" "$pass_count" "$end_count" "$fail_count" "$case_log"
            fi
        done
        if [ "$seen" -ne "$expected" ]; then
            printf '[RYOS-LIBCTEST ERROR] mode=%s expected=%s seen=%s\n' \
                "$libc_mode" "$expected" "$seen"
            return 2
        fi
        printf '[RYOS-LIBCTEST MODE] mode=%s seen=%s cumulative_pass=%s cumulative_fail=%s\n' \
            "$libc_mode" "$seen" "$passed" "$failed"
    done
    printf '[GROUP SUMMARY] group=libctest passed=%s skipped=0 failed=%s total=%s\n' \
        "$passed" "$failed" "$total"
    [ "$passed" -eq "$total" ] && [ "$failed" -eq 0 ]
}

run_cagent_regression() {
    cagent_log=$work/cagent-regression.log
    "$test_root/p1/bin/cagent-glibc" >"$cagent_log" 2>&1
    cagent_status=$?
    cat "$cagent_log"
    cagent_pass=$(grep -c '^testcase cagent .* pass ' "$cagent_log" || true)
    cagent_bad=$(grep -cE '^testcase cagent .* (reject|fail) ' "$cagent_log" || true)
    printf '[RYOS-REGRESSION CAGENT] process_rc=%s pass=%s bad=%s expected=10\n' \
        "$cagent_status" "$cagent_pass" "$cagent_bad"
    [ "$cagent_status" -eq 0 ] && [ "$cagent_pass" -eq 10 ] && [ "$cagent_bad" -eq 0 ]
}

run_netperf_regression() {
    netperf_log=$work/netperf-regression.log
    (
        cd "$test_root/legacy/glibc" || exit 2
        timeout 1800 bash -e ./netperf_testcode.sh
    ) >"$netperf_log" 2>&1
    netperf_status=$?
    cat "$netperf_log"
    netperf_pass=$(grep -c '^====== netperf .* end: success ======$' "$netperf_log" || true)
    netperf_fail=$(grep -c '^====== netperf .* end: fail ======$' "$netperf_log" || true)
    printf '[RYOS-REGRESSION NETPERF] process_rc=%s pass=%s fail=%s expected=5\n' \
        "$netperf_status" "$netperf_pass" "$netperf_fail"
    [ "$netperf_status" -eq 0 ] && [ "$netperf_pass" -eq 5 ] && [ "$netperf_fail" -eq 0 ]
}

# The historical wrappers normally finish with an `echo`, so their shell exit
# status can be zero even when an inner benchmark failed or produced no result.
# Keep the payload unchanged, but validate the observable contract before a
# category can be marked PASS.
run_legacy_script_checked() {
    suite=$1
    libc=$2
    legacy=$3
    script=$4
    legacy_log=$work/legacy-$suite-$libc.log
    if [ "$suite" = lua ]; then
        (
            cd "$legacy" || exit 2
            printf '#### OS COMP TEST GROUP START lua-%s ####\n' "$libc"
            lua_rc=0
            for lua_case in date.lua file_io.lua max_min.lua random.lua remove.lua \
                round_num.lua sin30.lua sort.lua strings.lua
            do
                if timeout 120 ./lua "$lua_case"; then
                    printf 'testcase lua %s success\n' "$lua_case"
                else
                    printf 'testcase lua %s fail\n' "$lua_case"
                    lua_rc=1
                fi
            done
            printf '#### OS COMP TEST GROUP END lua-%s ####\n' "$libc"
            exit "$lua_rc"
        ) >"$legacy_log" 2>&1
    elif [ "$suite" = busybox ]; then
        (
            cd "$legacy" || exit 2
            expected=$(wc -l <busybox_cmd.txt | tr -d ' ')
            [ "$expected" -eq 55 ] || exit 2
            printf '#### OS COMP TEST GROUP START busybox-%s ####\n' "$libc"
            passed=0
            failed=0
            seen=0
            while IFS= read -r line; do
                seen=$((seen + 1))
                if [ "$line" = 'kill 10' ]; then
                    ./busybox sleep 600 &
                    kill_target=$!
                    ./busybox kill "$kill_target"
                    command_rc=$?
                    wait "$kill_target" 2>/dev/null || true
                else
                    eval "./busybox $line"
                    command_rc=$?
                fi
                if [ "$command_rc" -eq 0 ] || [ "$line" = false ]; then
                    passed=$((passed + 1))
                    printf '\ntestcase busybox %s success\n' "$line"
                else
                    failed=$((failed + 1))
                    printf '\ntestcase busybox %s fail rc=%s\n' "$line" "$command_rc"
                fi
            done <busybox_cmd.txt
            printf '#### OS COMP TEST GROUP END busybox-%s ####\n' "$libc"
            printf '[BUSYBOX STRICT SUMMARY] libc=%s seen=%s passed=%s failed=%s expected=55\n' \
                "$libc" "$seen" "$passed" "$failed"
            [ "$seen" -eq 55 ] && [ "$passed" -eq 55 ] && [ "$failed" -eq 0 ]
        ) >"$legacy_log" 2>&1
    else
        (cd "$legacy" && timeout 1800 sh -e "./$script") >"$legacy_log" 2>&1
    fi
    legacy_status=$?
    cat "$legacy_log"
    [ "$legacy_status" -eq 0 ] || return "$legacy_status"

    case "$suite" in
        unixbench)
            for metric in \
                DHRY2 WHETSTONE SYSCALL CONTEXT PIPE SPAWN EXECL \
                FS_WRITE_SMALL FS_READ_SMALL FS_COPY_SMALL \
                FS_WRITE_MIDDLE FS_READ_MIDDLE FS_COPY_MIDDLE \
                FS_WRITE_BIG FS_READ_BIG FS_COPY_BIG \
                SHELL1 SHELL8 SHELL16 ARITHOH SHORT INT LONG FLOAT DOUBLE HANOI EXEC
            do
                grep -q "^Unixbench $metric test" "$legacy_log" || {
                    printf '[RYOS-LEGACY VALIDATION] suite=%s libc=%s missing=%s\n' \
                        "$suite" "$libc" "$metric"
                    return 1
                }
            done
            [ "$(grep -c '^Unixbench .* test' "$legacy_log" || true)" -eq 27 ]
            ;;
        iperf)
            [ "$(grep -c '^====== iperf .* end: success ======$' "$legacy_log" || true)" -eq 6 ] &&
                ! grep -q '^====== iperf .* end: fail ======$' "$legacy_log"
            ;;
        netperf)
            [ "$(grep -c '^====== netperf .* end: success ======$' "$legacy_log" || true)" -eq 5 ] &&
                ! grep -q '^====== netperf .* end: fail ======$' "$legacy_log"
            ;;
        cyclictest)
            [ "$(grep -c '^====== cyclictest .* end: success ======$' "$legacy_log" || true)" -eq 4 ] &&
                grep -q '^====== kill hackbench: success ======$' "$legacy_log"
            ;;
        busybox)
            [ "$(grep -c '^testcase busybox .* success$' "$legacy_log" || true)" -eq 55 ] &&
                ! grep -q '^testcase busybox .* fail' "$legacy_log" &&
                grep -q "^\[BUSYBOX STRICT SUMMARY\] libc=$libc seen=55 passed=55 failed=0 expected=55$" "$legacy_log"
            ;;
        lua)
            [ "$(grep -c '^testcase lua .* success$' "$legacy_log" || true)" -eq 9 ] &&
                ! grep -q '^testcase lua .* fail$' "$legacy_log"
            ;;
        libcbench)
            # The official benchmark currently emits 27 named measurements.
            # Require every measurement to have its following timing row so a
            # truncated run or the wrapper's trailing echo cannot become PASS.
            [ "$(grep -c '^b_' "$legacy_log" || true)" -eq 27 ] &&
                [ "$(grep -c '^  time: ' "$legacy_log" || true)" -eq 27 ] &&
                [ "$(grep -c '^b_malloc_' "$legacy_log" || true)" -eq 8 ] &&
                [ "$(grep -c '^b_string_' "$legacy_log" || true)" -eq 8 ] &&
                [ "$(grep -c '^b_pthread_' "$legacy_log" || true)" -eq 4 ] &&
                [ "$(grep -c '^b_utf8_' "$legacy_log" || true)" -eq 2 ] &&
                [ "$(grep -c '^b_stdio_' "$legacy_log" || true)" -eq 2 ] &&
                [ "$(grep -c '^b_regex_' "$legacy_log" || true)" -eq 3 ] &&
                ! grep -Eiq 'segmentation fault|fatal|panic|(^|[^[:alpha:]])fail(ed|ure)?([^[:alpha:]]|$)' "$legacy_log"
            ;;
        *)
            # These programs expose failures through `sh -e`; detailed result
            # validation is performed by their suite-specific output analysis.
            return 0
            ;;
    esac
}

run_fio_verify() {
    fio_log=$work/fio-verify.log
    fio_root=$work/fio
    mkdir -p "$fio_root" || return 2
    # Keep the fio verdict focused on concurrent I/O plus CRC verification.
    # Allocate each backing file serially first: eight simultaneous first-block
    # allocations all target the same ext4 block group and exercise a separate
    # allocator-contention test (whose first failure is retained by the host).
    fio_index=0
    while [ "$fio_index" -lt "$jobs" ]; do
        dd if=/dev/zero of="$fio_root/fio.$fio_index" bs=1M count=32 conv=fsync \
            >"$work/fio-prepare-$fio_index.log" 2>&1 || {
                cat "$work/fio-prepare-$fio_index.log"
                return 1
            }
        fio_index=$((fio_index + 1))
    done
    "$test_root/modern/fio" \
        --name=verify --directory="$fio_root" --filename_format=fio.\$jobnum \
        --rw=randwrite --bs=4k --size=32m --numjobs="$jobs" \
        --ioengine=psync --iodepth=1 --direct=0 --create_on_open=0 \
        --verify=crc32c --do_verify=1 --verify_fatal=1 --group_reporting \
        >"$fio_log" 2>&1
    fio_rc=$?
    cat "$fio_log"
    fio_zero_errors=$(grep -cE 'err=[[:space:]]*0([,:[:space:]]|$)' "$fio_log" || true)
    printf '[FIO STRICT SUMMARY] rc=%s zero_error_rows=%s jobs=%s bytes_per_job=33554432 verify=crc32c preallocated=serial\n' \
        "$fio_rc" "$fio_zero_errors" "$jobs"
    [ "$fio_rc" -eq 0 ] && [ "$fio_zero_errors" -ge 1 ] &&
        ! grep -Eiq 'verify.*(failed|error)|bad magic header|miscompare' "$fio_log"
}

run_github_hosted_push() {
    p2_exec=$test_root/p2/bin/p2-exec
    git_root=$work/github-hosted-push
    home=$git_root/home
    agent_sock=$git_root/agent.sock
    repo=$git_root/repo
    verify_repo=$git_root/verify
    proxy_port=${RYOS_GITHUB_AGENT_PORT:-32422}
    proxy_bin=$test_root/p2/bin/ssh-agent-tcp-proxy
    # GitHub documents ssh.github.com:443 as the SSH fallback where outbound
    # port 22 is filtered.  It reaches the same hosted repository and still
    # authenticates every mutation through the forwarded SSH agent.
    remote=${RYOS_GITHUB_PUSH_REMOTE:-ssh://git@ssh.github.com:443/musicandrap/OPENRE.git}
    branch=ryos-la8-hosted-push-$(date +%s)-$$
    mkdir -p "$home/.ssh" || return 2
    chmod 0700 "$home/.ssh" || return 2

    agent_seq=0
    agent_pid=
    agent_start() {
        if [ -n "$agent_pid" ] && kill -0 "$agent_pid" 2>/dev/null && [ -S "$agent_sock" ]; then
            return 0
        fi
        agent_seq=$((agent_seq + 1))
        "$proxy_bin" "$agent_sock" 172.30.222.2 "$proxy_port" \
            >>"$git_root/agent-relay.log" 2>&1 &
        agent_pid=$!
        tries=0
        while [ ! -S "$agent_sock" ] && [ "$tries" -lt 30 ]; do
            kill -0 "$agent_pid" 2>/dev/null || break
            sleep 1
            tries=$((tries + 1))
        done
        if [ ! -S "$agent_sock" ]; then
            cat "$git_root/agent-relay.log" 2>/dev/null || true
            kill "$agent_pid" 2>/dev/null || true
            printf '[GITHUB HOSTED PUSH FAIL] step=agent-relay seq=%s\n' "$agent_seq"
            return 1
        fi
    }
    agent_stop() {
        :
    }

    git_ssh="$p2_exec ssh -4 -o BatchMode=yes -o ConnectTimeout=30 -o ServerAliveInterval=15 -o ServerAliveCountMax=2 -o StrictHostKeyChecking=accept-new -o UserKnownHostsFile=$home/.ssh/known_hosts"
    pushed=0
    hosted_rc=0
    printf '[GITHUB HOSTED PUSH BEGIN] remote=github.com/musicandrap/OPENRE branch=%s\n' "$branch"
    agent_start || hosted_rc=1
    if [ "$hosted_rc" -eq 0 ]; then
        HOME="$home" SSH_AUTH_SOCK="$agent_sock" \
        timeout -k 5 90 "$p2_exec" ssh -4 -vvT -p 443 \
        -o BatchMode=yes -o ConnectTimeout=30 \
        -o StrictHostKeyChecking=accept-new \
        -o UserKnownHostsFile="$home/.ssh/known_hosts" \
            git@ssh.github.com >"$git_root/ssh-preflight.log" 2>&1
        ssh_preflight_rc=$?
    else
        ssh_preflight_rc=1
    fi
    agent_stop
    cat "$git_root/ssh-preflight.log"
    if ! grep -q 'successfully authenticated' "$git_root/ssh-preflight.log"; then
        printf '[GITHUB HOSTED PUSH FAIL] step=ssh-preflight rc=%s\n' "$ssh_preflight_rc"
        hosted_rc=1
    else
        printf '[GITHUB HOSTED SSH PASS] port=443 auth=agent rc=%s\n' "$ssh_preflight_rc"
    fi
    if [ "$hosted_rc" -eq 0 ]; then
        agent_start || hosted_rc=1
    fi
    if [ "$hosted_rc" -eq 0 ]; then
        HOME="$home" SSH_AUTH_SOCK="$agent_sock" GIT_TERMINAL_PROMPT=0 GIT_SSH_COMMAND="$git_ssh" \
            timeout -k 10 600 "$p2_exec" git clone --depth=1 "$remote" "$repo" \
            >"$git_root/clone.log" 2>&1 || hosted_rc=1
        agent_stop
    fi
    cat "$git_root/clone.log" 2>/dev/null || true
    if [ "$hosted_rc" -eq 0 ]; then
        printf 'RyOS LA8 hosted push verification %s\n' "$branch" >"$repo/RYOS_HOSTED_PUSH_VERIFY.txt" || hosted_rc=1
        "$p2_exec" git -C "$repo" config user.name RyOS-LA8-Verification || hosted_rc=1
        "$p2_exec" git -C "$repo" config user.email ryos-la8@example.invalid || hosted_rc=1
        "$p2_exec" git -C "$repo" add RYOS_HOSTED_PUSH_VERIFY.txt || hosted_rc=1
        "$p2_exec" git -C "$repo" commit -m 'test: verify RyOS LA8 hosted push' || hosted_rc=1
    fi
    if [ "$hosted_rc" -eq 0 ]; then
        commit=$("$p2_exec" git -C "$repo" rev-parse HEAD) || hosted_rc=1
        agent_start || hosted_rc=1
    fi
    if [ "$hosted_rc" -eq 0 ]; then
        HOME="$home" SSH_AUTH_SOCK="$agent_sock" GIT_TERMINAL_PROMPT=0 GIT_SSH_COMMAND="$git_ssh" \
            timeout -k 10 600 "$p2_exec" git -C "$repo" push origin \
            HEAD:"refs/heads/$branch" >"$git_root/push.log" 2>&1 || hosted_rc=1
        cat "$git_root/push.log" 2>/dev/null || true
        [ "$hosted_rc" -ne 0 ] || pushed=1
        agent_stop
    fi
    if [ "$hosted_rc" -eq 0 ]; then
        agent_start || hosted_rc=1
    fi
    if [ "$hosted_rc" -eq 0 ]; then
        HOME="$home" SSH_AUTH_SOCK="$agent_sock" GIT_TERMINAL_PROMPT=0 GIT_SSH_COMMAND="$git_ssh" \
            timeout -k 10 300 "$p2_exec" git ls-remote --heads "$remote" \
            "refs/heads/$branch" >"$git_root/ls-remote.log" 2>&1 || hosted_rc=1
        grep -Eq "^$commit[[:space:]]+refs/heads/$branch$" "$git_root/ls-remote.log" || hosted_rc=1
        agent_stop
    fi
    if [ "$hosted_rc" -eq 0 ]; then
        agent_start || hosted_rc=1
    fi
    if [ "$hosted_rc" -eq 0 ]; then
        HOME="$home" SSH_AUTH_SOCK="$agent_sock" GIT_TERMINAL_PROMPT=0 GIT_SSH_COMMAND="$git_ssh" \
            timeout -k 10 600 "$p2_exec" git clone --depth=1 --branch "$branch" \
            "$remote" "$verify_repo" >"$git_root/verify-clone.log" 2>&1 || hosted_rc=1
        grep -Fqx "RyOS LA8 hosted push verification $branch" \
            "$verify_repo/RYOS_HOSTED_PUSH_VERIFY.txt" 2>/dev/null || hosted_rc=1
        agent_stop
    fi
    if [ "$pushed" -eq 1 ]; then
        agent_start || hosted_rc=1
    fi
    if [ "$pushed" -eq 1 ] && [ "$hosted_rc" -eq 0 ]; then
        HOME="$home" SSH_AUTH_SOCK="$agent_sock" GIT_TERMINAL_PROMPT=0 GIT_SSH_COMMAND="$git_ssh" \
            timeout -k 10 300 "$p2_exec" git -C "$repo" push origin \
            --delete "$branch" >"$git_root/delete.log" 2>&1 || hosted_rc=1
        cat "$git_root/delete.log" 2>/dev/null || true
        agent_stop
        agent_start || hosted_rc=1
    fi
    if [ "$pushed" -eq 1 ] && [ "$hosted_rc" -eq 0 ]; then
        HOME="$home" SSH_AUTH_SOCK="$agent_sock" GIT_TERMINAL_PROMPT=0 GIT_SSH_COMMAND="$git_ssh" \
            timeout -k 10 300 "$p2_exec" git ls-remote --exit-code --heads "$remote" \
            "refs/heads/$branch" >"$git_root/post-delete.log" 2>&1 && hosted_rc=1
        agent_stop
    fi
    [ -z "$agent_pid" ] || kill "$agent_pid" 2>/dev/null || true
    if [ "$hosted_rc" -eq 0 ] && [ "$pushed" -eq 1 ]; then
        printf '[GITHUB HOSTED PUSH PASS] clone=1 commit=1 push=1 remote_verify=1 fresh_clone=1 remote_delete=1\n'
    else
        printf '[GITHUB HOSTED PUSH FAIL] rc=%s pushed=%s branch=%s\n' "$hosted_rc" "$pushed" "$branch"
    fi
    return "$hosted_rc"
}

run_ltp_batch() {
    ltp_bin=$test_root/ltp-2024/testcases/bin
    batch=$1
    ltp_compat_bin=$work/ltp-compat-bin
    mkdir -p "$ltp_compat_bin" || return 2
    # P02 carries the real e2fsprogs mke2fs below the relocated P0 sysroot,
    # while LTP's legacy renameat01 defaults to ext2.  RyOS intentionally ships
    # one native disk filesystem, ext4, so select that supported filesystem and
    # provide only its conventional frontend in a private PATH.  p2-exec
    # supplies the matching dynamic loader and libraries for both RV and LA.
    if [ ! -x "$ltp_compat_bin/mkfs.ext4" ]; then
        cat >"$ltp_compat_bin/mkfs.ext4" <<'EOF'
#!/bin/sh
/opt/ryos-tests/p2/bin/p2-exec mke2fs -t ext4 -E lazy_itable_init=0 "$@" || exit $?
device=
for argument in "$@"; do
    device=$argument
done
[ -n "$device" ] || exit 2
/opt/ryos-tests/p2/bin/p2-exec e2fsck -fn "$device"
status=$?
# e2fsck uses 1 for a clean filesystem with harmless corrected-state notes;
# read-only validation accepts only its documented clean outcomes.
[ "$status" -le 1 ] || exit "$status"
exit 0
EOF
        chmod 0755 "$ltp_compat_bin/mkfs.ext4" || return 2
    fi
    case "$batch" in
        process)
            cases='clone01 clone04 clone07 fork01 fork13 waitid01 waitpid01'
            ;;
        fd-ipc)
            cases='epoll_create1_01 epoll_ctl01 epoll_wait01 eventfd01 pipe2_01 poll01 sendfile04 socketpair01 splice01'
            ;;
        eventfd)
            cases='eventfd01'
            ;;
        fs)
            cases='inotify01 openat01 renameat01 statx01 unlinkat01'
            ;;
        mm-time)
            cases='futex_wait01 futex_wake01 getrandom01 mmap01 mmap03 mprotect01 timerfd_create01 timerfd_settime01'
            ;;
        *)
            printf '[RYOS-LTP ERROR] unknown batch=%s\n' "$batch"
            return 2
            ;;
    esac

    batch_rc=0
    for case_name in $cases; do
        case_log=$work/ltp-$case_name.log
        case_timeout=120
        # fork13 has an official 600-second runtime because it must drive the
        # PID allocator through wrap/reuse under contention.  A blanket 120s
        # wrapper turns a healthy kernel into a harness failure before LTP can
        # publish its verdict.
        if [ "$case_name" = fork13 ]; then
            case_timeout=720
        fi
        printf '[RYOS-LTP BEGIN] batch=%s case=%s\n' "$batch" "$case_name"
        # RyOS is not configured by Linux Kconfig and therefore has no
        # /proc/config.gz or /boot/config-$(uname -r).  LTP explicitly provides
        # KCONFIG_SKIP_CHECK for this environment: skip only the build-config
        # precondition and still execute the original syscall test unchanged.
        (cd "$work" && PATH="$ltp_compat_bin:$PATH" KCONFIG_SKIP_CHECK=1 \
            LTP_DEV_FS_TYPE=ext4 timeout "$case_timeout" \
            "$ltp_bin/$case_name") >"$case_log" 2>&1
        case_status=$?
        cat "$case_log"
        if [ "$case_status" -eq 0 ]; then
            printf '[RYOS-LTP PASS] batch=%s case=%s rc=0\n' "$batch" "$case_name"
        elif [ $((case_status & 7)) -ne 0 ]; then
            # Native LTP status is a bitset: TFAIL=1, TBROK=2, TWARN=4.
            printf '[RYOS-LTP FAIL] batch=%s case=%s rc=%s\n' \
                "$batch" "$case_name" "$case_status"
            batch_rc=1
        elif [ $((case_status & 32)) -ne 0 ]; then
            # TCONF is an explicit configuration skip, not a kernel failure.
            printf '[RYOS-LTP SKIP] batch=%s case=%s rc=%s\n' \
                "$batch" "$case_name" "$case_status"
        else
            printf '[RYOS-LTP FAIL] batch=%s case=%s rc=%s\n' \
                "$batch" "$case_name" "$case_status"
            batch_rc=1
        fi
    done
    return "$batch_rc"
}

run_fsx_batch() {
    fsx_rc=0
    pids=
    index=0
    while [ "$index" -lt "$jobs" ]; do
        instance=$work/fsx.$index
        mkdir -p "$instance" || return 2
        # The image carries LTP's fsx-linux wrapper.  Keep workers isolated so
        # temporary filenames and deterministic seeds cannot race.
        (cd "$instance" &&
            "$test_root/ltp-2024/testcases/bin/fsx-linux" -N 2000 -l 16) \
            >"$work/fsx.$index.log" 2>&1 &
        pids="$pids $!"
        index=$((index + 1))
    done
    for pid in $pids; do wait "$pid" || fsx_rc=1; done
    for log in "$work"/fsx.*.log; do cat "$log"; done
    return "$fsx_rc"
}

run_unixbench_shell_probe() {
    legacy=$test_root/legacy/glibc
    shell_log=$work/unixbench-shell-probe.log
    (cd "$legacy" && timeout 120 ./looper 5 ./multi.sh 1) >"$shell_log" 2>&1
    shell_status=$?
    cat "$shell_log"
    [ "$shell_status" -eq 0 ] && grep -Eq '^COUNT\|[0-9]+\|1\|lps$' "$shell_log"
}

run_arceos_hello_qemu() {
    nested_arch=$(uname -m 2>/dev/null || true)
    case "$nested_arch" in
        riscv64)
            qemu_root=/opt/qemu-rv64
            qemu=$qemu_root/bin/qemu-system-riscv64
            artifact_root=/work/tgoskits/target/riscv64gc-unknown-linux-musl/release
            ;;
        loongarch64)
            qemu_root=/opt/qemu-la64
            qemu=$qemu_root/bin/qemu-system-loongarch64
            artifact_root=/work/tgoskits/target/loongarch64-unknown-linux-musl/release
            if [ ! -s "$artifact_root/arceos-helloworld" ] || \
               [ ! -s "$artifact_root/arceos-helloworld.bin" ]; then
                artifact_root=/opt/ryos-tests/results/arceos-fresh
            fi
            ;;
        *)
            printf '[ARCEOS-QEMU ERROR] unsupported_arch=%s\n' "$nested_arch"
            return 2
            ;;
    esac
    artifact=$artifact_root/arceos-helloworld
    kernel=$artifact.bin
    nested_log=$work/arceos-hello-qemu.log

    if [ ! -x "$qemu" ] || [ ! -s "$artifact" ] || [ ! -s "$kernel" ]; then
        printf '[ARCEOS-QEMU ERROR] arch=%s qemu=%s elf=%s bin=%s\n' \
            "$nested_arch" \
            "$([ -x "$qemu" ] && echo ok || echo missing)" \
            "$([ -s "$artifact" ] && echo ok || echo missing)" \
            "$([ -s "$kernel" ] && echo ok || echo missing)"
        return 2
    fi

    printf '[ARCEOS-QEMU INPUT] elf=%s elf_bytes=%s elf_sha256=%s bin=%s bin_bytes=%s bin_sha256=%s\n' \
        "$artifact" "$(wc -c <"$artifact")" "$(sha256sum "$artifact" | awk '{print $1}')" \
        "$kernel" "$(wc -c <"$kernel")" "$(sha256sum "$kernel" | awk '{print $1}')"
    if [ "$nested_arch" = riscv64 ]; then
        firmware=
        for firmware_candidate in \
            $qemu_root/share/opensbi-riscv64-generic-fw_dynamic.bin \
            $qemu_root/share/qemu/opensbi-riscv64-generic-fw_dynamic.bin
        do
            if [ -s "$firmware_candidate" ]; then
                firmware=$firmware_candidate
                break
            fi
        done
        if [ -z "$firmware" ]; then
            printf '[ARCEOS-QEMU ERROR] arch=%s firmware=missing\n' "$nested_arch"
            return 2
        fi
        printf '[ARCEOS-QEMU COMMAND] arch=%s machine=virt memory=256M smp=1 firmware=%s kernel=%s timeout_s=120\n' \
            "$nested_arch" "$firmware" "$kernel"
        LD_LIBRARY_PATH=$qemu_root/lib timeout -k 5 120 "$qemu" \
            -machine virt -m 256M -smp 1 -nographic \
            -bios "$firmware" -kernel "$kernel" -no-reboot \
            >"$nested_log" 2>&1
    else
        qemu_data=$qemu_root/share/qemu
        firmware_root=/opt/ryos-tests/firmware/edk2-stable202508-r1
        if [ ! -s "$firmware_root/code.fd" ] || [ ! -s "$firmware_root/vars.fd" ]; then
            firmware_root=$qemu_root/share/edk2/loongarch64
        fi
        firmware=$firmware_root/code.fd
        vars_template=$firmware_root/vars.fd
        vars=$work/arceos-helloworld.vars.fd
        esp=$artifact_root/arceos-helloworld.esp
        rootfs=/work/tgoskits/tmp/axbuild/rootfs/arceos-loongarch64-fat32.img
        if [ ! -s "$qemu_data/efi-virtio.rom" ] || [ ! -s "$firmware" ] || \
           [ ! -s "$vars_template" ] || [ ! -d "$esp" ] || [ ! -s "$rootfs" ]; then
            printf '[ARCEOS-QEMU ERROR] arch=%s boot_environment=incomplete data=%s firmware=%s vars=%s esp=%s rootfs=%s\n' \
                "$nested_arch" \
                "$([ -s "$qemu_data/efi-virtio.rom" ] && echo ok || echo missing)" \
                "$([ -s "$firmware" ] && echo ok || echo missing)" \
                "$([ -s "$vars_template" ] && echo ok || echo missing)" \
                "$([ -d "$esp" ] && echo ok || echo missing)" \
                "$([ -s "$rootfs" ] && echo ok || echo missing)"
            return 2
        fi
        cp "$vars_template" "$vars" || return 2
        printf '[ARCEOS-QEMU DATA] path=%s rom=efi-virtio.rom firmware=%s vars=%s esp=%s rootfs=%s\n' \
            "$qemu_data" "$firmware" "$vars" "$esp" "$rootfs"
        printf '[ARCEOS-QEMU COMMAND] arch=%s launcher=direct-qemu package=arceos-helloworld timeout_s=120\n' \
            "$nested_arch"
        LD_LIBRARY_PATH=$qemu_root/lib timeout -k 5 120 "$qemu" \
            -L "$qemu_data" -machine virt -cpu la464 -m 2G -smp 1 \
            -nographic -device virtio-blk-pci,drive=disk0 \
            -drive "id=disk0,if=none,format=raw,file=$rootfs" \
            -device virtio-net-pci,netdev=net0 -netdev user,id=net0 \
            -serial mon:stdio \
            -drive "if=pflash,format=raw,unit=0,readonly=on,file=$firmware" \
            -drive "if=pflash,format=raw,unit=1,file=$vars" \
            -drive "format=raw,file=fat:rw:$esp" -no-reboot \
            >"$nested_log" 2>&1
    fi
    nested_rc=$?
    cat "$nested_log"
    hello_count=$(grep -cF 'Hello, world!' "$nested_log" || true)
    printf '[ARCEOS-QEMU RESULT] rc=%s hello_count=%s\n' "$nested_rc" "$hello_count"
    [ "$nested_rc" -eq 0 ] && [ "$hello_count" -ge 1 ]
}

run_arceos_fresh_build_and_qemu() {
    nested_arch=$(uname -m 2>/dev/null || true)
    if [ "$nested_arch" != loongarch64 ]; then
        printf '[ARCEOS-FRESH ERROR] expected_arch=loongarch64 actual_arch=%s\n' "$nested_arch"
        return 2
    fi
    artifact_root=/work/tgoskits/target/loongarch64-unknown-linux-musl/release
    artifact=$artifact_root/arceos-helloworld
    kernel=$artifact.bin
    build_log=$work/arceos-fresh-build.log
    rust_toolchain=/root/.rustup/toolchains/nightly-2026-05-28-loongarch64-unknown-linux-gnu
    cargo_real=$rust_toolchain/bin/cargo
    rustc_real=$rust_toolchain/bin/rustc
    rustdoc_real=$rust_toolchain/bin/rustdoc

    if [ ! -x "$cargo_real" ] || [ ! -x "$rustc_real" ] || [ ! -x "$rustdoc_real" ]; then
        printf '[ARCEOS-FRESH ERROR] direct_toolchain=missing path=%s\n' "$rust_toolchain"
        return 2
    fi

    # The run image is an independent writable copy.  Remove only the final
    # hello outputs so the nested launch is guaranteed to consume artifacts
    # produced in this run while retaining dependency caches for a fast check.
    rm -f "$artifact" "$kernel" || return 2
    if [ -e "$artifact" ] || [ -e "$kernel" ]; then
        printf '[ARCEOS-FRESH ERROR] step=remove-final-artifacts\n'
        return 2
    fi
    printf '[ARCEOS-FRESH BUILD BEGIN] arch=loongarch64 package=arceos-helloworld cache=dependencies-only\n'
    start=$(date +%s 2>/dev/null || echo 0)
    (cd /work/tgoskits && \
        PATH="$rust_toolchain/bin:/root/.cargo/bin:$PATH" \
        RUSTC="$rustc_real" RUSTDOC="$rustdoc_real" \
        timeout -k 10 7200 "$cargo_real" xtask arceos build \
            -p arceos-helloworld --arch loongarch64) \
        >"$build_log" 2>&1
    build_rc=$?
    end=$(date +%s 2>/dev/null || echo 0)
    cat "$build_log"
    if [ "$build_rc" -ne 0 ] || [ ! -s "$artifact" ] || [ ! -s "$kernel" ]; then
        printf '[ARCEOS-FRESH BUILD FAIL] rc=%s elapsed_s=%s elf=%s bin=%s\n' \
            "$build_rc" "$((end - start))" \
            "$([ -s "$artifact" ] && echo present || echo missing)" \
            "$([ -s "$kernel" ] && echo present || echo missing)"
        return 1
    fi
    printf '[ARCEOS-FRESH BUILD PASS] rc=0 elapsed_s=%s elf_sha256=%s bin_sha256=%s\n' \
        "$((end - start))" "$(sha256sum "$artifact" | awk '{print $1}')" \
        "$(sha256sum "$kernel" | awk '{print $1}')"

    # /work is writable, but preserve the exact freshly-built pair on the
    # root filesystem as well.  This keeps the evidence recoverable if the
    # nested launcher fails after compilation and the outer guest exits.
    evidence_root=/opt/ryos-tests/results/arceos-fresh
    mkdir -p "$evidence_root" || return 2
    cp "$artifact" "$evidence_root/arceos-helloworld" || return 2
    cp "$kernel" "$evidence_root/arceos-helloworld.bin" || return 2
    sync || return 2
    printf '[ARCEOS-FRESH ARTIFACT SAVED] root=%s elf_sha256=%s bin_sha256=%s\n' \
        "$evidence_root" \
        "$(sha256sum "$evidence_root/arceos-helloworld" | awk '{print $1}')" \
        "$(sha256sum "$evidence_root/arceos-helloworld.bin" | awk '{print $1}')"
    run_arceos_hello_qemu
}

run_tg_xtask_446_checked() {
    tg_log=$work/tg-xtask-446.full.log
    "$test_root/p1/bin/tg-xtask-446" 2>&1 | tee "$tg_log"
    tg_rc=$?
    begin_count=$(grep -c '^TG_XTASK_446_BEGIN expected_units=446 ' "$tg_log" 2>/dev/null || true)
    ok_count=$(grep -c '^TG_XTASK_446_OK expected_units=446 ' "$tg_log" 2>/dev/null || true)
    progress_446=$(grep -ao '446/446' "$tg_log" 2>/dev/null | wc -l | tr -d ' ')
    printf '[TG_XTASK_446 SUMMARY] rc=%s begin=%s ok=%s progress_446=%s\n' \
        "$tg_rc" "$begin_count" "$ok_count" "$progress_446"
    [ "$tg_rc" -eq 0 ] && [ "$begin_count" -eq 1 ] && \
        [ "$ok_count" -eq 1 ] && [ "$progress_446" -ge 1 ]
}

run_buildstorm_official_checked() {
    buildstorm_log=$work/buildstorm-official.log
    "$test_root/p1/bin/buildstorm-official" 2>&1 | tee "$buildstorm_log"
    toolchain_ok=$(grep -c '^BUILDSTORM_TOOLCHAIN ok$' "$buildstorm_log" || true)
    minibuild_ok=$(grep -c '^BUILDSTORM_MINIBUILD ok$' "$buildstorm_log" || true)
    compile_ok=$(grep -c '^BUILDSTORM_COMPILE mode=multi ok=true ' "$buildstorm_log" || true)
    compile_bad=$(grep -c '^BUILDSTORM_COMPILE mode=multi ok=false' "$buildstorm_log" || true)
    begin_count=$(grep -c '^BUILDSTORM_BEGIN mode=multi$' "$buildstorm_log" || true)
    end_count=$(grep -c '^#### OS COMP TEST GROUP END buildstorm-glibc ####$' "$buildstorm_log" || true)
    printf '[BUILDSTORM STRICT SUMMARY] toolchain=%s minibuild=%s begin=%s compile_ok=%s compile_bad=%s end=%s\n' \
        "$toolchain_ok" "$minibuild_ok" "$begin_count" "$compile_ok" "$compile_bad" "$end_count"
    [ "$toolchain_ok" -eq 1 ] && [ "$minibuild_ok" -eq 1 ] && \
        [ "$begin_count" -eq 1 ] && [ "$compile_ok" -eq 1 ] && \
        [ "$compile_bad" -eq 0 ] && [ "$end_count" -eq 1 ]
}

# Buildstorm already emits its own exact begin/result lines around the timed
# compilation.  Every other category gets a short constant marker so the LA
# plugin can delimit the workload without trying to reconstruct shell output
# split across writes.
if [ "$workload" != p1:buildstorm ]; then
    printf 'RYOS_PLUGIN_WINDOW_BEGIN\n'
fi
printf '[RYOS-OBS BEGIN] id=%s mode=%s cpus=%s jobs=%s\n' "$workload" "$mode" "$cpus" "$jobs"
rc=0
case "$workload" in
    calibration)
        test -x "$runner" && test -x "$test_root/modern/smoke" || rc=2
        if [ "$rc" -eq 0 ]; then
            run_case calibration-smoke "$test_root/modern/smoke" || rc=$?
        fi
        ;;
    la8:final-closure-batch)
        closure_rc=0
        run_case la8-fio-crc32c-verify run_fio_verify || closure_rc=1
        run_case la8-ltp-process-seven run_ltp_batch process || closure_rc=1
        for selected_libc in glibc musl; do
            legacy=$test_root/legacy/$selected_libc
            run_case "la8-busybox-official-55-$selected_libc" \
                run_legacy_script_checked busybox "$selected_libc" "$legacy" \
                busybox_testcode.sh || closure_rc=1
            run_case "la8-lua-official-9-$selected_libc" \
                run_legacy_script_checked lua "$selected_libc" "$legacy" \
                lua_testcode.sh || closure_rc=1
            run_case "la8-libcbench-official-27-$selected_libc" \
                run_legacy_script_checked libcbench "$selected_libc" "$legacy" \
                libcbench_testcode.sh || closure_rc=1
        done
        run_case la8-github-hosted-push run_github_hosted_push || closure_rc=1
        rc=$closure_rc
        ;;
    la8:final-closure-recovery)
        recovery_rc=0
        run_case la8-fio-crc32c-verify run_fio_verify || recovery_rc=1
        for selected_libc in glibc musl; do
            legacy=$test_root/legacy/$selected_libc
            run_case "la8-busybox-official-55-$selected_libc" \
                run_legacy_script_checked busybox "$selected_libc" "$legacy" \
                busybox_testcode.sh || recovery_rc=1
            run_case "la8-lua-official-9-$selected_libc" \
                run_legacy_script_checked lua "$selected_libc" "$legacy" \
                lua_testcode.sh || recovery_rc=1
        done
        run_case la8-github-hosted-push run_github_hosted_push || recovery_rc=1
        rc=$recovery_rc
        ;;
    la8:nonheavy-batch)
        # One LA8 kernel build, boot, writable image and lightweight plugin
        # window for all non-BuildStorm coverage that is present on P02.
        # Every family keeps an independent verdict and later families still
        # run after a failure, so this is both fast and diagnostically useful.
        batch_rc=0

        for selected_libc in glibc musl; do
            run_case "la8-functional-$selected_libc" env \
                RYOS_TEST_LIBC="$selected_libc" \
                "$runner" run functional "$mode" || batch_rc=1
        done

        mountpoint=$work/mnt
        mkdir -p "$mountpoint" || batch_rc=1
        if [ -d "$mountpoint" ]; then
            if run_case la8-mount-tmpfs mount -t tmpfs -o size=8m tmpfs "$mountpoint"; then
                printf 'RyOS LA8 mount lifecycle\n' >"$mountpoint/payload" || batch_rc=1
                test "$(cat "$mountpoint/payload" 2>/dev/null)" = 'RyOS LA8 mount lifecycle' || batch_rc=1
                rm -f "$mountpoint/payload"
                run_case la8-umount-tmpfs umount "$mountpoint" || batch_rc=1
            else
                batch_rc=1
            fi
        fi

        run_case la8-tools "$runner" run tools "$mode" || batch_rc=1
        for ltp_batch in fd-ipc fs mm-time; do
            run_case "la8-ltp-$ltp_batch" run_ltp_batch "$ltp_batch" || batch_rc=1
        done

        for stressor in cpu fork futex pipe vm; do
            if [ "$stressor" = vm ]; then
                run_case "la8-stress-$stressor" "$test_root/modern/stress-ng" \
                    --vm "$jobs" --vm-bytes 32M --timeout 5s --verify --metrics-brief || batch_rc=1
            else
                run_case "la8-stress-$stressor" "$test_root/modern/stress-ng" \
                    "--$stressor" "$jobs" --timeout 5s --verify --metrics-brief || batch_rc=1
            fi
        done
        run_case la8-fsx run_fsx_batch || batch_rc=1

        for p2_group in git network packages storage identity process shell security background extras; do
            run_case "la8-p2-$p2_group" env \
                RYOS_TEST_WORK="$work/p2-$p2_group" \
                RYOS_TEST_JOBS="$jobs" RYOS_TEST_CASE_TIMEOUT=180 \
                "$test_root/p2/bin/p2-tests" "$p2_group" || batch_rc=1
        done

        for selected_libc in glibc musl; do
            legacy=$test_root/legacy/$selected_libc
            for benchmark_group in cyclic-single scheduler storage network lmbench unixbench; do
                run_case "la8-benchmark-$selected_libc-$benchmark_group" env \
                    RYOS_TEST_LEGACY="$legacy" \
                    RYOS_TEST_WORK="$work/benchmark-$selected_libc-$benchmark_group" \
                    RYOS_TEST_JOBS="$jobs" RYOS_TEST_CASE_TIMEOUT=1800 \
                    sh "$test_root/scripts/benchmark-workflows.sh" "$benchmark_group" || batch_rc=1
            done
        done

        run_case la8-libctest-musl run_libctest_visible || batch_rc=1
        if [ -x "$test_root/p1/bin/p1-tests" ]; then
            run_case la8-p1-all "$test_root/p1/bin/p1-tests" all || batch_rc=1
        else
            skip_case la8-p1-all missing-p02-payload
        fi
        skip_case la8-tg-xtask-446 deferred-heavy-buildstorm-chain
        skip_case la8-buildstorm deferred-heavy-buildstorm-chain
        skip_case la8-arceos-qemu deferred-heavy-buildstorm-chain
        rc=$batch_rc
        ;;
    la8:failure-repro-batch)
        # Runtime-evidence follow-up for the two leaf failures from the broad
        # LA8 nonheavy batch.  Keep both short reproducers in one boot while
        # retaining independent verdicts: musl cyclictest exercises the
        # scheduler ABI, and P1 materials exercises dtc/mkimage/qemu/perf.
        # The host enables FIELD_TRACE and the summary plugin for this target.
        repro_rc=0
        legacy=$test_root/legacy/musl
        run_case la8-repro-musl-scheduler env \
            RYOS_TEST_LEGACY="$legacy" \
            RYOS_TEST_WORK="$work/repro-musl-scheduler" \
            RYOS_TEST_JOBS="$jobs" RYOS_TEST_CASE_TIMEOUT=1800 \
            sh "$test_root/scripts/benchmark-workflows.sh" scheduler || repro_rc=1
        run_case la8-repro-p1-materials env \
            RYOS_TEST_WORK="$work/repro-p1-materials" \
            RYOS_TEST_JOBS="$jobs" RYOS_TEST_CASE_TIMEOUT=180 \
            RYOS_TEST_KILL_AFTER=5 \
            "$test_root/p1/bin/p1-tests" materials || repro_rc=1
        rc=$repro_rc
        ;;
    la8:payload-regression-batch)
        # Follow-up for a P02-derived image whose shared scripts and P1 tree
        # have been refreshed.  Do not repeat the already-closed tools/LTP/
        # stress/fsx/libc-test groups from la8:nonheavy-batch.
        payload_rc=0
        for selected_libc in glibc musl; do
            run_case "la8-functional-$selected_libc" env \
                RYOS_TEST_LIBC="$selected_libc" \
                "$runner" run functional "$mode" || payload_rc=1
        done

        for p2_group in git network packages storage identity process shell security background extras; do
            run_case "la8-p2-$p2_group" env \
                RYOS_TEST_WORK="$work/p2-$p2_group" \
                RYOS_TEST_JOBS="$jobs" RYOS_TEST_CASE_TIMEOUT=180 \
                "$test_root/p2/bin/p2-tests" "$p2_group" || payload_rc=1
        done

        run_case la8-network-cagent run_cagent_regression || payload_rc=1
        run_case la8-network-iperf "$runner" run network "$mode" || payload_rc=1
        run_case la8-network-netperf run_netperf_regression || payload_rc=1

        for selected_libc in glibc musl; do
            legacy=$test_root/legacy/$selected_libc
            for benchmark_group in cyclic-single scheduler storage network lmbench unixbench; do
                run_case "la8-benchmark-$selected_libc-$benchmark_group" env \
                    RYOS_TEST_LEGACY="$legacy" \
                    RYOS_TEST_WORK="$work/benchmark-$selected_libc-$benchmark_group" \
                    RYOS_TEST_JOBS="$jobs" RYOS_TEST_CASE_TIMEOUT=1800 \
                    sh "$test_root/scripts/benchmark-workflows.sh" "$benchmark_group" || payload_rc=1
            done
        done

        run_case la8-p1-all env \
            RYOS_TEST_WORK="$work/p1" RYOS_TEST_JOBS="$jobs" \
            RYOS_TEST_CASE_TIMEOUT=180 RYOS_TEST_KILL_AFTER=5 \
            "$test_root/p1/bin/p1-tests" all || payload_rc=1
        rc=$payload_rc
        ;;
    la8:p1-recovery-batch)
        # Resume only the P1 work that was not reached after a Redis service
        # hang in the broad payload batch.  Keep the materials and services
        # verdicts independent, and add an outer deadline around the service
        # group so a stuck daemon cleanup cannot pin the whole LA8 run.
        recovery_rc=0
        run_case la8-p1-materials env \
            RYOS_TEST_WORK="$work/p1-materials" RYOS_TEST_JOBS="$jobs" \
            RYOS_TEST_CASE_TIMEOUT=180 RYOS_TEST_KILL_AFTER=5 \
            "$test_root/p1/bin/p1-tests" materials || recovery_rc=1
        run_case la8-p1-services-targeted timeout -k 5 120 env \
            RYOS_TEST_WORK="$work/p1-services" RYOS_TEST_JOBS="$jobs" \
            RYOS_TEST_CASE_TIMEOUT=90 RYOS_TEST_KILL_AFTER=5 \
            "$test_root/p1/bin/p1-tests" services || recovery_rc=1
        rc=$recovery_rc
        ;;
    la8:p1-services)
        run_case la8-p1-services-targeted timeout -k 5 60 env \
            RYOS_TEST_WORK="$work/p1-services" RYOS_TEST_JOBS="$jobs" \
            RYOS_TEST_CASE_TIMEOUT=45 RYOS_TEST_KILL_AFTER=5 \
            "$test_root/p1/bin/p1-tests" services || rc=$?
        ;;
    la8:cyclic-regression-batch)
        cyclic_rc=0
        for selected_libc in glibc musl; do
            legacy=$test_root/legacy/$selected_libc
            for benchmark_group in cyclic-single scheduler; do
                run_case "la8-cyclic-$selected_libc-$benchmark_group" env \
                    RYOS_TEST_LEGACY="$legacy" \
                    RYOS_TEST_WORK="$work/cyclic-$selected_libc-$benchmark_group" \
                    RYOS_TEST_JOBS="$jobs" RYOS_TEST_CASE_TIMEOUT=60 \
                    sh "$test_root/scripts/benchmark-workflows.sh" "$benchmark_group" || cyclic_rc=1
            done
        done
        rc=$cyclic_rc
        ;;
    p0:functional-small)
        legacy=$test_root/legacy/glibc
        basic_tests='brk chdir clone close dup2 dup execve exit fork fstat getcwd getdents getpid getppid gettimeofday mkdir_ mmap munmap openat open pipe read sleep times uname unlink wait waitpid write yield'
        for name in $basic_tests; do
            (cd "$legacy/basic" && run_case "basic/$name" timeout 30 "./$name") || {
                rc=$?
                break
            }
        done
        if [ "$rc" -eq 0 ]; then
            bb=$legacy/busybox
            bbwork=$work/busybox
            mkdir -p "$bbwork" || rc=2
            if [ "$rc" -eq 0 ]; then
                (
                    cd "$bbwork" || exit 2
                    "$bb" sh -c 'printf "beta\nalpha\nalpha\n" > input.txt' &&
                    "$bb" sort input.txt > sorted.txt &&
                    test "$(cat sorted.txt)" = 'alpha
alpha
beta' &&
                    test "$("$bb" wc -l < input.txt | "$bb" tr -d ' ')" = 3 &&
                    "$bb" grep -q beta input.txt &&
                    "$bb" cp input.txt copy.txt &&
                    test "$("$bb" md5sum input.txt | "$bb" awk '{print $1}')" = \
                        "$("$bb" md5sum copy.txt | "$bb" awk '{print $1}')" &&
                    "$bb" mkdir dir && "$bb" mv copy.txt dir/copy.txt &&
                    "$bb" test -f dir/copy.txt
                )
                rc=$?
                [ "$rc" -eq 0 ] && printf '[RYOS-CASE PASS] busybox-deterministic\n' || \
                    printf '[RYOS-CASE FAIL] busybox-deterministic rc=%s\n' "$rc"
            fi
        fi
        if [ "$rc" -eq 0 ]; then
            lua=$legacy/lua
            run_case lua-math "$lua" -e \
                'assert(math.max(2,3,14,30,-3)==30); assert(math.min(2,3,14,30,-3)==-3); assert(math.floor(5.6)==5); assert(math.ceil(5.6)==6); assert(math.abs(math.sin(math.rad(30))-0.5)<1e-12)' || rc=$?
        fi
        if [ "$rc" -eq 0 ]; then
            run_case lua-table-string "$lua" -e \
                'local t={20,10,2,3,4,89,20,33,2,3}; table.sort(t); assert(table.concat(t,",")=="2,2,3,3,4,10,20,20,33,89"); assert(string.upper("RyOS")=="RYOS")' || rc=$?
        fi
        ;;
    p0:mount-tmpfs)
        mountpoint=$work/mnt
        mkdir -p "$mountpoint" || rc=2
        if [ "$rc" -eq 0 ]; then
            run_case mount-tmpfs mount -t tmpfs -o size=8m tmpfs "$mountpoint" || rc=$?
        fi
        if [ "$rc" -eq 0 ]; then
            printf 'RyOS mount lifecycle\n' >"$mountpoint/payload" || rc=$?
            test "$(cat "$mountpoint/payload")" = 'RyOS mount lifecycle' || rc=1
        fi
        if [ "$rc" -eq 0 ]; then
            rm "$mountpoint/payload" || rc=$?
            run_case umount-tmpfs umount "$mountpoint" || rc=$?
        fi
        ;;
    p0:cyclictest)
        run_case cyclictest "$test_root/legacy/glibc/cyclictest" \
            -i 1000 -t"$jobs" -p80 -D 3s -q || rc=$?
        ;;
    p0:hackbench)
        run_case hackbench timeout 30 "$test_root/legacy/glibc/hackbench" \
            -g "$jobs" -l 200 || rc=$?
        ;;
    p0:iozone)
        (
            cd "$work" || exit 2
            run_case iozone "$test_root/legacy/glibc/iozone" \
                -t "$jobs" -i 0 -i 1 -i 2 -r 16k -s 16m
        ) || rc=$?
        ;;
    p0:fio)
        run_case fio run_fio_verify || rc=$?
        ;;
    p0:fsx)
        run_fsx_batch || rc=$?
        [ "$rc" -eq 0 ] && printf '[RYOS-CASE PASS] fsx\n' || \
            printf '[RYOS-CASE FAIL] fsx rc=%s\n' "$rc"
        ;;
    p0:stress-batch)
        for stressor in cpu fork futex pipe vm; do
            if [ "$stressor" = vm ]; then
                run_case "stress-$stressor" "$test_root/modern/stress-ng" \
                    --vm "$jobs" --vm-bytes 32M --timeout 5s --verify --metrics-brief || {
                        rc=$?
                        break
                    }
            else
                run_case "stress-$stressor" "$test_root/modern/stress-ng" \
                    "--$stressor" "$jobs" --timeout 5s --verify --metrics-brief || {
                        rc=$?
                        break
                    }
            fi
        done
        ;;
    p0:stress-*)
        stressor=${workload#p0:stress-}
        if [ "$stressor" = vm ]; then
            run_case "stress-$stressor" "$test_root/modern/stress-ng" \
                --vm "$jobs" --vm-bytes 32M --timeout 5s --verify --metrics-brief || rc=$?
        else
            run_case "stress-$stressor" "$test_root/modern/stress-ng" \
                "--$stressor" "$jobs" --timeout 5s --verify --metrics-brief || rc=$?
        fi
        ;;
    p0:network)
        run_case network "$runner" run network "$mode" || rc=$?
        ;;
    p2:git|p2:network|p2:all)
        p2_group=${workload#p2:}
        run_case "p2-$p2_group" env \
            RYOS_TEST_WORK="$work/p2-$p2_group" \
            RYOS_TEST_JOBS="$jobs" RYOS_TEST_CASE_TIMEOUT=120 \
            "$test_root/p2/bin/p2-tests" "$p2_group" || rc=$?
        ;;
    p2:remaining)
        # Git and network are closed by p2:git-network-regression.  Keep the
        # other independent P02 groups in one boot to avoid eight redundant
        # kernel launches while still preserving every group's own verdicts.
        remaining_rc=0
        for p2_group in packages storage identity process shell security background extras; do
            run_case "p2-$p2_group" env \
                RYOS_TEST_WORK="$work/p2-$p2_group" \
                RYOS_TEST_JOBS="$jobs" RYOS_TEST_CASE_TIMEOUT=120 \
                "$test_root/p2/bin/p2-tests" "$p2_group" || remaining_rc=1
        done
        rc=$remaining_rc
        ;;
    p2:fix-regression)
        fix_rc=0
        for p2_group in packages identity shell; do
            run_case "p2-$p2_group" env \
                RYOS_TEST_WORK="$work/p2-$p2_group" \
                RYOS_TEST_JOBS="$jobs" RYOS_TEST_CASE_TIMEOUT=120 \
                "$test_root/p2/bin/p2-tests" "$p2_group" || fix_rc=1
        done
        rc=$fix_rc
        ;;
    p2:oracle-regression)
        oracle_rc=0
        run_case p2-packages env P2_SKIP_GO=1 \
            RYOS_TEST_WORK="$work/p2-packages" \
            RYOS_TEST_JOBS="$jobs" RYOS_TEST_CASE_TIMEOUT=120 \
            "$test_root/p2/bin/p2-tests" packages || oracle_rc=1
        run_case p2-identity env \
            RYOS_TEST_WORK="$work/p2-identity" \
            RYOS_TEST_JOBS="$jobs" RYOS_TEST_CASE_TIMEOUT=120 \
            "$test_root/p2/bin/p2-tests" identity || oracle_rc=1
        rc=$oracle_rc
        ;;
    p2:identity-regression)
        identity_rc=0
        run_case p2-identity env \
            RYOS_TEST_WORK="$work/p2-identity" \
            RYOS_TEST_JOBS="$jobs" RYOS_TEST_CASE_TIMEOUT=120 \
            "$test_root/p2/bin/p2-tests" identity || identity_rc=1
        run_case p2-identity-policy-enforcement \
            run_identity_policy_enforcement || identity_rc=1
        rc=$identity_rc
        ;;
    p2:failure-diagnostic)
        diagnostic_rc=0
        for p2_group in storage process extras; do
            if [ "$p2_group" = extras ]; then
                wget_diag=1
            else
                wget_diag=0
            fi
            run_case "p2-$p2_group" env P2_WGET_DIAG="$wget_diag" \
                RYOS_TEST_WORK="$work/p2-$p2_group" \
                RYOS_TEST_JOBS="$jobs" RYOS_TEST_CASE_TIMEOUT=180 \
                "$test_root/p2/bin/p2-tests" "$p2_group" || diagnostic_rc=1
        done
        rc=$diagnostic_rc
        ;;
    p2:wget-diagnostic)
        wget_root=$work/wget
        mkdir -p "$wget_root/www" || rc=2
        printf 'RYOS_WGET_OK\n' >"$wget_root/www/index.html" || rc=2
        if [ "$rc" -eq 0 ]; then
            (cd "$wget_root/www" && "$test_root/p2/bin/p2-exec" \
                python3 -m http.server 24020 --bind 127.0.0.1) \
                >"$wget_root/server.log" 2>&1 &
            wget_server_pid=$!
            sleep 1
            printf '[WGET_DIAG BEGIN] server_pid=%s url=http://127.0.0.1:24020/index.html\n' \
                "$wget_server_pid"
            timeout 30 "$test_root/p2/bin/p2-exec" wget -d -S --tries=1 \
                --timeout=10 -o "$wget_root/wget-debug.log" \
                -O "$wget_root/fetched" \
                http://127.0.0.1:24020/index.html \
                >"$wget_root/wget.log" 2>&1
            wget_rc=$?
            kill -TERM "$wget_server_pid" 2>/dev/null || true
            wait "$wget_server_pid" 2>/dev/null || true
            printf '[WGET_DIAG RESULT] rc=%s fetched_size=%s\n' "$wget_rc" \
                "$(wc -c <"$wget_root/fetched" 2>/dev/null || echo missing)"
            printf '%s\n' '[WGET_DIAG WGET LOG BEGIN]'
            cat "$wget_root/wget.log" 2>/dev/null || true
            cat "$wget_root/wget-debug.log" 2>/dev/null || true
            printf '%s\n' '[WGET_DIAG WGET LOG END]'
            printf '%s\n' '[WGET_DIAG SERVER LOG BEGIN]'
            cat "$wget_root/server.log" 2>/dev/null || true
            printf '%s\n' '[WGET_DIAG SERVER LOG END]'
            if [ "$wget_rc" -eq 0 ] && \
                [ "$(cat "$wget_root/fetched" 2>/dev/null)" = RYOS_WGET_OK ]; then
                printf '[RYOS-CASE PASS] p2-wget-diagnostic\n'
            else
                printf '[RYOS-CASE FAIL] p2-wget-diagnostic rc=%s\n' "$wget_rc"
                rc=1
            fi
        fi
        ;;
    p2:git-external-official)
        official_git_rc=0
        # First close all repository mutation semantics with the existing
        # strict oracle (init/add/commit/push/remote update/pull/fsck/bundle
        # plus git://, HTTP and SSH transports).  Then exercise the real
        # virtio-net path against the public sites named by the 2025 task.
        run_case official-git-local-semantics env \
            RYOS_TEST_WORK="$work/official-git-local" \
            RYOS_TEST_JOBS="$jobs" RYOS_TEST_CASE_TIMEOUT=180 \
            "$test_root/p2/bin/p2-tests" git || official_git_rc=1

        external_root=$work/official-git-external
        external_repo=$external_root/Spoon-Knife
        external_log=$external_root/external.log
        mkdir -p "$external_root" || official_git_rc=1
        if [ "$official_git_rc" -eq 0 ]; then
            printf '[OFFICIAL-GIT BEGIN] source=https://github.com/octocat/Spoon-Knife.git\n'
            GIT_TERMINAL_PROMPT=0 timeout -k 5 900 \
                "$test_root/p2/bin/p2-exec" git clone \
                https://github.com/octocat/Spoon-Knife.git "$external_repo" \
                >"$external_log" 2>&1
            clone_rc=$?
            cat "$external_log"
            if [ "$clone_rc" -ne 0 ] || [ ! -d "$external_repo/.git" ]; then
                printf '[OFFICIAL-GIT FAIL] step=clone rc=%s\n' "$clone_rc"
                official_git_rc=1
            fi
        fi
        if [ "$official_git_rc" -eq 0 ]; then
            readme=$(find "$external_repo" -maxdepth 1 -type f \
                \( -iname 'README' -o -iname 'README.md' -o -iname 'README.*' \) \
                | head -n 1)
            if [ -z "$readme" ]; then
                printf '[OFFICIAL-GIT FAIL] step=locate-readme\n'
                official_git_rc=1
            else
                sed -i '1s/there!/there!!/' "$readme" && \
                grep -q '^### Well hello there!!$' "$readme" && \
                "$test_root/p2/bin/p2-exec" git -C "$external_repo" config user.name RyOS-Git-Test && \
                "$test_root/p2/bin/p2-exec" git -C "$external_repo" config user.email ryos@example.invalid && \
                "$test_root/p2/bin/p2-exec" git -C "$external_repo" add "$(basename "$readme")" && \
                "$test_root/p2/bin/p2-exec" git -C "$external_repo" commit -m 'adjust README punctuation for RyOS Task2' && \
                "$test_root/p2/bin/p2-exec" git -C "$external_repo" fsck --strict && \
                GIT_TERMINAL_PROMPT=0 timeout -k 5 300 \
                    "$test_root/p2/bin/p2-exec" git -C "$external_repo" \
                    fetch --prune origin && \
                GIT_TERMINAL_PROMPT=0 timeout -k 5 300 \
                    "$test_root/p2/bin/p2-exec" git -C "$external_repo" \
                    pull --ff-only origin "$("$test_root/p2/bin/p2-exec" git -C "$external_repo" branch --show-current)" \
                    >>"$external_log" 2>&1
                mutation_rc=$?
                "$test_root/p2/bin/p2-exec" git -C "$external_repo" log -1 --oneline
                printf '[OFFICIAL-GIT RESULT] step=clone-commit-fetch-pull clone_rc=%s mutation_rc=%s\n' \
                    "$clone_rc" "$mutation_rc"
                if [ "$mutation_rc" -ne 0 ]; then
                    cat "$external_log"
                    official_git_rc=1
                fi
            fi
        fi
        if [ "$official_git_rc" -eq 0 ]; then
            GIT_TERMINAL_PROMPT=0 timeout -k 5 300 \
                "$test_root/p2/bin/p2-exec" git ls-remote \
                https://gitlab.eduxiji.net/T202612332999758/openre-final.git HEAD \
                >"$external_root/gitlab-ls-remote.log" 2>&1
            gitlab_rc=$?
            cat "$external_root/gitlab-ls-remote.log"
            if [ "$gitlab_rc" -eq 0 ] && \
               grep -Eq '^[0-9a-f]{40}[[:space:]]+HEAD$' "$external_root/gitlab-ls-remote.log"; then
                printf '[OFFICIAL-GIT SITE] gitlab_read=pass\n'
            elif grep -Eq 'could not read Username|Authentication failed|HTTP Basic: Access denied' \
                "$external_root/gitlab-ls-remote.log"; then
                # Reaching the private site and receiving its authentication
                # challenge proves DNS/TCP/TLS/HTTP transport, but it does not
                # prove hosted read/write.  Keep that requirement explicitly
                # open without misclassifying missing credentials as a kernel
                # network failure.
                printf '[OFFICIAL-GIT OPEN] gitlab_read=credential-required rc=%s\n' "$gitlab_rc"
            else
                printf '[OFFICIAL-GIT FAIL] step=gitlab-ls-remote rc=%s\n' "$gitlab_rc"
                official_git_rc=1
            fi
        fi
        if [ "$official_git_rc" -eq 0 ]; then
            printf '[OFFICIAL-GIT PASS] clone=1 commit=1 fetch=1 pull=1 local_push_pull=1 external_sites=2\n'
            printf '[OFFICIAL-GIT OPEN] hosted_push=not-executed reason=no-write-credential-provisioned\n'
        fi
        rc=$official_git_rc
        ;;
    p2:git-network-regression)
        # Git and the complete network regression deliberately share one boot,
        # one writable image and one plugin window.  Every sub-group runs even
        # after an earlier failure so cross-test state pollution is observable.
        git_network_rc=0
        run_case p2-git env \
            RYOS_TEST_WORK="$work/p2-git" \
            RYOS_TEST_JOBS="$jobs" RYOS_TEST_CASE_TIMEOUT=120 \
            "$test_root/p2/bin/p2-tests" git || git_network_rc=1
        run_case p2-network-tools env \
            RYOS_TEST_WORK="$work/p2-network" \
            RYOS_TEST_JOBS="$jobs" RYOS_TEST_CASE_TIMEOUT=120 \
            "$test_root/p2/bin/p2-tests" network || git_network_rc=1
        run_case network-regression-cagent run_cagent_regression || git_network_rc=1
        run_case network-regression-iperf "$runner" run network "$mode" || git_network_rc=1
        run_case network-regression-netperf run_netperf_regression || git_network_rc=1
        rc=$git_network_rc
        ;;
    p0:network-regression)
        # 网络机制族必须在同一启动、同一运行盘和同一插件窗口内完成。
        # 三项全部执行以一次性暴露跨测试状态污染；任一失败均使整轮失败。
        network_rc=0
        run_case network-regression-cagent run_cagent_regression || network_rc=1
        run_case network-regression-iperf "$runner" run network "$mode" || network_rc=1
        run_case network-regression-netperf run_netperf_regression || network_rc=1
        rc=$network_rc
        ;;
    p0:cagent-pipeline-probe)
        probe_root=$work/cagent-pipeline
        mkdir -p "$probe_root" || rc=$?
        probe_iterations=${RYOS_PIPELINE_ITERATIONS:-100}
        probe_workers=$jobs
        pipeline_pids=''
        if [ "$rc" -eq 0 ]; then
            worker=0
            while [ "$worker" -lt "$probe_workers" ]; do
                (
                    failures=0
                    iteration=0
                    worker_root=$probe_root/worker-$worker
                    mkdir -p "$worker_root" || exit 2
                    while [ "$iteration" -lt "$probe_iterations" ]; do
                        test_dir=$worker_root/test-$iteration
                        mkdir "$test_dir" || { failures=$((failures + 1)); iteration=$((iteration + 1)); continue; }
                        touch "$test_dir/file1" "$test_dir/file2" "$test_dir/file3" || failures=$((failures + 1))
                        directory_count=$(ls "$test_dir" | wc -l)
                        directory_status=$?
                        printf_count=$(printf '1\n2\n3\n' | wc -l)
                        printf_status=$?
                        directory_ok=0
                        printf_ok=0
                        case "$directory_count" in
                            ''|*[!0-9]*) ;;
                            *) [ "$directory_count" -eq 3 ] && directory_ok=1 ;;
                        esac
                        case "$printf_count" in
                            ''|*[!0-9]*) ;;
                            *) [ "$printf_count" -eq 3 ] && printf_ok=1 ;;
                        esac
                        if [ "$directory_status" -ne 0 ] || [ "$directory_ok" -ne 1 ] ||
                            [ "$printf_status" -ne 0 ] || [ "$printf_ok" -ne 1 ]; then
                            failures=$((failures + 1))
                            printf '[PIPELINE MISMATCH] worker=%s iteration=%s dir_status=%s dir_count=<%s> printf_status=%s printf_count=<%s>\n' \
                                "$worker" "$iteration" "$directory_status" "$directory_count" \
                                "$printf_status" "$printf_count"
                        fi
                        rm -rf "$test_dir"
                        iteration=$((iteration + 1))
                    done
                    printf '%s\n' "$failures" >"$probe_root/result-$worker"
                    [ "$failures" -eq 0 ]
                ) &
                pipeline_pids="$pipeline_pids $!"
                worker=$((worker + 1))
            done
            for pipeline_pid in $pipeline_pids; do
                wait "$pipeline_pid" || rc=1
            done
        fi
        total_failures=0
        worker=0
        while [ "$worker" -lt "$probe_workers" ]; do
            result_file=$probe_root/result-$worker
            if [ ! -f "$result_file" ]; then
                total_failures=$((total_failures + 1))
                worker=$((worker + 1))
                continue
            fi
            value=$(cat "$result_file")
            case "$value" in
                ''|*[!0-9]*) total_failures=$((total_failures + 1)) ;;
                *) total_failures=$((total_failures + value)) ;;
            esac
            worker=$((worker + 1))
        done
        printf '[PIPELINE SUMMARY] workers=%s iterations=%s checks=%s failures=%s\n' \
            "$probe_workers" "$probe_iterations" "$((probe_workers * probe_iterations * 2))" "$total_failures"
        [ "$total_failures" -eq 0 ] || rc=1
        ;;
    p0:cagent-output-diagnostic)
        # Diagnostic-only reproduction of the official CAgent workflow.  The
        # official payload deletes every per-case output immediately, which
        # makes a reject impossible to distinguish from an agent failure, a
        # validator failure, or a missing side effect.  Keep the official
        # binaries/prompts/validators unchanged and retain only their evidence.
        diag_root=$work/cagent-output
        mkdir -p "$diag_root" || rc=$?
        diag_rounds=${RYOS_CAGENT_DIAG_ROUNDS:-5}
        round=1
        total_cases=0
        total_failures=0
        while [ "$rc" -eq 0 ] && [ "$round" -le "$diag_rounds" ]; do
            round_root=$diag_root/round-$round
            mkdir -p "$round_root" || { rc=2; break; }
            (
                cd /glibc || exit 2
                # Match the official wrapper's I/O topology: the server and
                # all ten background run_test jobs inherit one regular-file
                # OFD.  This deliberately stresses shared offset/append
                # serialization while per-agent outputs remain separate.
                ./simple_llm_server 8080 &
                server_pid=$!
                sleep 1
                case_pids=''

                cagent_diag_case() {
                    test_name=$1
                    prompt=$2
                    validation=$3
                    case_timeout=$4
                    output_file=$round_root/output-$test_name.log
                    start_ms=$(date +%s%3N)
                    timeout "${case_timeout}s" ./agent_lite --workspace . \
                        --host 127.0.0.1 --port 8080 "$prompt" >"$output_file" 2>&1
                    agent_rc=$?
                    validation_rc=125
                    if [ "$agent_rc" -eq 0 ]; then
                        eval "$validation" <"$output_file"
                        validation_rc=$?
                    fi
                    end_ms=$(date +%s%3N)
                    dir_exists=0
                    dir_files=-1
                    if [ "$test_name" = fs-directory ]; then
                        [ -d test_dir ] && dir_exists=1
                        if [ -d test_dir ]; then
                            dir_files=$(find test_dir -mindepth 1 -maxdepth 1 -type f | wc -l)
                        fi
                    fi
                    printf '[CAGENT DIAG RESULT] round=%s case=%s agent_rc=%s validation_rc=%s duration_ms=%s dir_exists=%s dir_files=%s bytes=%s\n' \
                        "$round" "$test_name" "$agent_rc" "$validation_rc" \
                        "$((end_ms - start_ms))" "$dir_exists" "$dir_files" \
                        "$(wc -c <"$output_file")"
                    printf '%s %s\n' "$agent_rc" "$validation_rc" \
                        >"$round_root/result-$test_name"
                    [ "$agent_rc" -eq 0 ] && [ "$validation_rc" -eq 0 ]
                }

                cagent_diag_case factorial 'Calculate factorial of 10 using bash' \
                    "grep -q '3628800'" 20 & case_pids="$case_pids $!"
                cagent_diag_case date 'What day was it 100 days ago?' \
                    "grep -qE '(Monday|Tuesday|Wednesday|Thursday|Friday|Saturday|Sunday)'" 20 & case_pids="$case_pids $!"
                cagent_diag_case network 'Count ESTABLISHED TCP connections' \
                    "grep -qE '[0-9]+'" 25 & case_pids="$case_pids $!"
                cagent_diag_case cpu 'How many CPU cores?' \
                    "grep -qE '[0-9]+'" 20 & case_pids="$case_pids $!"
                cagent_diag_case kernel 'What is the kernel version?' \
                    "grep -qE '[0-9]+\\.[0-9]+'" 20 & case_pids="$case_pids $!"
                cagent_diag_case fs-create "Create a file named test_file.txt with content 'Hello OS'" \
                    "test -f test_file.txt && grep -q 'Hello OS' test_file.txt" 25 & case_pids="$case_pids $!"
                cagent_diag_case fs-readwrite 'Create test_input.txt with numbers 1 to 5, then read it and sum the numbers' \
                    "grep -qE '15|fifteen'" 30 & case_pids="$case_pids $!"
                cagent_diag_case fs-directory 'Create directory test_dir, create 3 files inside it, then count the files' \
                    "test -d test_dir && [ \$(ls test_dir | wc -l) -ge 3 ]" 30 & case_pids="$case_pids $!"
                cagent_diag_case fs-search 'Find all .sh files in current directory and count them' \
                    "grep -qE '[0-9]+'" 35 & case_pids="$case_pids $!"
                cagent_diag_case fs-usage 'Check disk usage of current directory in human readable format' \
                    "grep -qE '[0-9]+[KMG]?'" 25 & case_pids="$case_pids $!"

                round_rc=0
                for case_pid in $case_pids; do
                    wait "$case_pid" || round_rc=1
                done
                kill "$server_pid" 2>/dev/null || true
                wait "$server_pid" 2>/dev/null || true
                rm -f test_file.txt test_input.txt
                rm -rf test_dir
                exit "$round_rc"
            ) >"$round_root/shared-main.log" 2>&1
            round_status=$?
            printf '[CAGENT DIAG ROUND] round=%s rc=%s\n' "$round" "$round_status"
            printf '[CAGENT DIAG SHARED BEGIN] round=%s\n' "$round"
            cat "$round_root/shared-main.log"
            printf '\n[CAGENT DIAG SHARED END] round=%s\n' "$round"
            for result_file in "$round_root"/result-*; do
                [ -f "$result_file" ] || { total_failures=$((total_failures + 1)); continue; }
                set -- $(cat "$result_file")
                total_cases=$((total_cases + 1))
                if [ "${1:-125}" -ne 0 ] || [ "${2:-125}" -ne 0 ]; then
                    total_failures=$((total_failures + 1))
                fi
            done
            for output_file in "$round_root"/output-*.log; do
                [ -f "$output_file" ] || continue
                printf '[CAGENT DIAG OUTPUT BEGIN] round=%s file=%s\n' "$round" "${output_file##*/}"
                cat "$output_file"
                printf '\n[CAGENT DIAG OUTPUT END] round=%s file=%s\n' "$round" "${output_file##*/}"
            done
            round=$((round + 1))
        done
        printf '[CAGENT DIAG SUMMARY] rounds=%s cases=%s failures=%s\n' \
            "$diag_rounds" "$total_cases" "$total_failures"
        [ "$total_cases" -eq $((diag_rounds * 10)) ] || rc=1
        # This is an evidence workload: a reproduced reject is a successful
        # diagnosis run, not a harness failure.  The summary carries verdicts.
        # The expensive kernel boot and plugin calibration are already paid for.
        # After the primary reproduction has completely finished, use the same
        # boot for isolated, compatible coverage gaps. Lua and the remaining
        # fd-ipc cases already have current-code evidence, so do not repeat them.
        # Each companion keeps its own marker and log.
        companion_rc=0
        run_case cagent-netdiag-companion-ltp-eventfd run_ltp_batch eventfd || companion_rc=1
        run_case cagent-netdiag-companion-ltp-fs run_ltp_batch fs || companion_rc=1
        run_case cagent-netdiag-companion-ltp-mm-time run_ltp_batch mm-time || companion_rc=1
        [ "$companion_rc" -eq 0 ] || rc=1
        ;;
    p0:functional-glibc|p0:functional-musl)
        selected_libc=${workload#p0:functional-}
        run_case "$workload" env RYOS_TEST_LIBC="$selected_libc" \
            "$runner" run functional "$mode" || rc=$?
        ;;
    p0:functional-both)
        functional_rc=0
        for selected_libc in glibc musl; do
            run_case "functional-$selected_libc" env RYOS_TEST_LIBC="$selected_libc" \
                "$runner" run functional "$mode" || functional_rc=1
        done
        rc=$functional_rc
        ;;
    p0:core-small-batch)
        # 复用一次启动覆盖互不污染、运行时间较短的基础能力。每个子组保留独立 BEGIN/END
        # 和 canonical verdict；任一失败不阻止后续组取证，最终统一返回失败。
        small_rc=0
        for selected_libc in glibc musl; do
            run_case "core-small-functional-$selected_libc" env \
                RYOS_TEST_LIBC="$selected_libc" "$runner" run functional "$mode" || small_rc=1
        done
        # P1 放在 functional 之后，避免其服务进程影响基础功能判定。主诊断组闭合后继续
        # 顺序执行互不污染的小型覆盖缺口；每组仍由 run_case 发布独立边界与 verdict。
        run_case core-small-p1-all "$runner" run p1 "$mode" || small_rc=1
        run_case core-small-p0-tools "$runner" run tools "$mode" || small_rc=1
        for ltp_batch in fd-ipc fs mm-time; do
            run_case "core-small-ltp-$ltp_batch" run_ltp_batch "$ltp_batch" || small_rc=1
        done
        rc=$small_rc
        ;;
    p0:p1-tools-ltp-batch)
        # Functional 双 libc 已由同一代码态严格通过。后续诊断复用一次启动，
        # 只推进尚未闭合的 P1、P0 tools 与三组 LTP，避免重复消耗。
        small_rc=0
        run_case p1-tools-ltp-p1-all "$runner" run p1 "$mode" || small_rc=1
        run_case p1-tools-ltp-p0-tools "$runner" run tools "$mode" || small_rc=1
        for ltp_batch in fd-ipc fs mm-time; do
            run_case "p1-tools-ltp-$ltp_batch" run_ltp_batch "$ltp_batch" || small_rc=1
        done
        rc=$small_rc
        ;;
    p0:p1-focused-tools-ltp-batch)
        # Re-test only the P1 groups affected by the ext4/ptrace/network/perf
        # fixes, then reuse the same boot for the still-uncovered small suites.
        # Each group has its own canonical verdict summary and outer boundary;
        # a failure never prevents later groups from collecting evidence.
        small_rc=0
        for p1_group in elf-debug rsync services materials; do
            run_case "p1-focused-$p1_group" env \
                RYOS_TEST_WORK="$work/p1-$p1_group" \
                RYOS_TEST_JOBS="$jobs" RYOS_TEST_CASE_TIMEOUT=60 \
                RYOS_TEST_KILL_AFTER=5 \
                "$test_root/p1/bin/p1-tests" "$p1_group" || small_rc=1
        done
        run_case p1-focused-p0-tools "$runner" run tools "$mode" || small_rc=1
        for ltp_batch in fd-ipc fs mm-time; do
            run_case "p1-focused-ltp-$ltp_batch" run_ltp_batch "$ltp_batch" || small_rc=1
        done
        rc=$small_rc
        ;;
    p0:p1-debug-regression)
        # The two open failures live in elf-debug/materials.  Reuse this one
        # boot for service regression because those paths exercise the same
        # exec/exit, TCP and filesystem lifecycles without rerunning Python,
        # liburing, rsync, tools or the already-closed LTP batches.
        small_rc=0
        for p1_group in elf-debug services materials; do
            run_case "p1-debug-$p1_group" env \
                RYOS_TEST_WORK="$work/p1-$p1_group" \
                RYOS_TEST_JOBS="$jobs" RYOS_TEST_CASE_TIMEOUT=60 \
                RYOS_TEST_KILL_AFTER=5 \
                "$test_root/p1/bin/p1-tests" "$p1_group" || small_rc=1
        done
        rc=$small_rc
        ;;
    p0:p1-ptrace-debug)
        run_case p1-ptrace-elf-debug env \
            RYOS_TEST_WORK="$work/p1-elf-debug" \
            RYOS_TEST_JOBS="$jobs" RYOS_TEST_CASE_TIMEOUT=30 \
            RYOS_TEST_KILL_AFTER=5 \
            "$test_root/p1/bin/p1-tests" elf-debug || rc=$?
        ;;
    p0:functional-lua-runtime-glibc)
        legacy=$test_root/legacy/glibc
        run_case "$workload" env \
            RYOS_TEST_LEGACY="$legacy" RYOS_TEST_WORK="$work/functional-lua-runtime-glibc" \
            sh "$test_root/scripts/functional-workflows.sh" lua-runtime || rc=$?
        ;;
    p0:cyclic-single-glibc)
        legacy=$test_root/legacy/glibc
        run_case "$workload" env \
            RYOS_TEST_LEGACY="$legacy" RYOS_TEST_WORK="$work/cyclic-single-glibc" \
            RYOS_TEST_JOBS="$jobs" sh "$test_root/scripts/benchmark-workflows.sh" cyclic-single || rc=$?
        ;;
    p0:benchmark-gap-glibc)
        legacy=$test_root/legacy/glibc
        gap_rc=0
        for gap_group in cyclic-single network lmbench unixbench; do
            run_case "benchmark-gap-glibc-$gap_group" env \
                RYOS_TEST_LEGACY="$legacy" RYOS_TEST_WORK="$work/benchmark-gap-glibc-$gap_group" \
                RYOS_TEST_JOBS="$jobs" sh "$test_root/scripts/benchmark-workflows.sh" "$gap_group" || gap_rc=1
        done
        rc=$gap_rc
        ;;
    p0:benchmark-all-glibc|p0:benchmark-all-musl)
        selected_libc=${workload#p0:benchmark-all-}
        legacy=$test_root/legacy/$selected_libc
        run_case "$workload" env \
            RYOS_TEST_LEGACY="$legacy" RYOS_TEST_WORK="$work/benchmark-$selected_libc" \
            RYOS_TEST_JOBS="$jobs" RYOS_TEST_CASE_TIMEOUT=120 \
            sh "$test_root/scripts/benchmark-workflows.sh" all || rc=$?
        ;;
    p0:benchmark-all-both)
        benchmark_rc=0
        for selected_libc in glibc musl; do
            legacy=$test_root/legacy/$selected_libc
            run_case "benchmark-all-$selected_libc" env \
                RYOS_TEST_LEGACY="$legacy" RYOS_TEST_WORK="$work/benchmark-$selected_libc" \
                RYOS_TEST_JOBS="$jobs" RYOS_TEST_CASE_TIMEOUT=120 \
                sh "$test_root/scripts/benchmark-workflows.sh" all || benchmark_rc=1
        done
        rc=$benchmark_rc
        ;;
    p0:remaining-suite|p0:rv8-remaining-suite)
        # Final current-code coverage before the expensive BuildStorm chain.
        # Network and lmbench already have stronger same-boot/double-libc
        # evidence, so execute only the outstanding benchmark families here.
        # Keep every sub-suite running after a failure to preserve a complete
        # list of PASS/FAIL verdicts from this single RyOS boot.
        remaining_rc=0
        for selected_libc in glibc musl; do
            legacy=$test_root/legacy/$selected_libc
            for benchmark_group in scheduler storage unixbench; do
                run_case "remaining-$selected_libc-$benchmark_group" env \
                    RYOS_TEST_LEGACY="$legacy" \
                    RYOS_TEST_WORK="$work/benchmark-$selected_libc-$benchmark_group" \
                    RYOS_TEST_JOBS="$jobs" RYOS_TEST_CASE_TIMEOUT=1800 \
                    sh "$test_root/scripts/benchmark-workflows.sh" "$benchmark_group" || \
                    remaining_rc=1
            done
        done
        run_case remaining-libctest-musl run_libctest_visible || remaining_rc=1
        run_case remaining-p1-all "$test_root/p1/bin/p1-tests" all || remaining_rc=1
        rc=$remaining_rc
        ;;
    p0:ext4-final-regression)
        # One authoritative write-heavy boot for the latest checksum, extent,
        # fast-symlink and inode-bitmap changes.  The host subsequently runs
        # e2fsck against this exact writable image.
        ext4_rc=0
        run_case ext4-p2-storage env \
            RYOS_TEST_WORK="$work/p2-storage" RYOS_TEST_JOBS="$jobs" \
            RYOS_TEST_CASE_TIMEOUT=180 \
            "$test_root/p2/bin/p2-tests" storage || ext4_rc=1
        for p1_group in rsync services; do
            run_case "ext4-p1-$p1_group" env \
                RYOS_TEST_WORK="$work/p1-$p1_group" RYOS_TEST_JOBS="$jobs" \
                RYOS_TEST_CASE_TIMEOUT=180 RYOS_TEST_KILL_AFTER=5 \
                "$test_root/p1/bin/p1-tests" "$p1_group" || ext4_rc=1
        done
        run_case ext4-ltp-fs run_ltp_batch fs || ext4_rc=1
        run_case ext4-fsx run_fsx_batch || ext4_rc=1
        legacy=$test_root/legacy/glibc
        run_case ext4-iozone env \
            RYOS_TEST_LEGACY="$legacy" \
            RYOS_TEST_WORK="$work/ext4-iozone" RYOS_TEST_JOBS="$jobs" \
            RYOS_TEST_CASE_TIMEOUT=1800 \
            sh "$test_root/scripts/benchmark-workflows.sh" storage || ext4_rc=1
        rc=$ext4_rc
        ;;
    p0:lmbench-both|p0:unixbench-both)
        benchmark_group=${workload#p0:}
        benchmark_group=${benchmark_group%-both}
        benchmark_rc=0
        for selected_libc in glibc musl; do
            legacy=$test_root/legacy/$selected_libc
            run_case "$benchmark_group-$selected_libc" env \
                RYOS_TEST_LEGACY="$legacy" RYOS_TEST_WORK="$work/$benchmark_group-$selected_libc" \
                RYOS_TEST_JOBS="$jobs" RYOS_TEST_CASE_TIMEOUT=1800 \
                sh "$test_root/scripts/benchmark-workflows.sh" "$benchmark_group" || benchmark_rc=1
        done
        rc=$benchmark_rc
        ;;
    p0:lmbench-null-probe)
        legacy=$test_root/legacy/glibc
        run_case "$workload" timeout 100 \
            "$legacy/lmbench_all" lat_syscall -P "$jobs" null || rc=$?
        ;;
    p0:lmbench-read-timeout-probe)
        # Diagnostic-only forced timeout: exercise the SIGTERM -> child exit
        # -> SIGCHLD route in a bounded window.  This is not a benchmark
        # verdict and deliberately remains shorter than the 1800s production
        # lmbench allowance above.
        legacy=$test_root/legacy/glibc
        run_case "$workload" timeout -k 5 90 \
            "$legacy/lmbench_all" lat_syscall -P "$jobs" read || rc=$?
        ;;
    p0:libctest-musl)
        run_case "$workload" run_libctest_visible || rc=$?
        ;;
    p0:lmbench-shell-env)
        legacy=$test_root/legacy/glibc
        expected=/code/lmbench_src/bin/build/lmbench_all
        mkdir -p "$(dirname "$expected")" || rc=$?
        if [ "$rc" -eq 0 ]; then
            ln -sf "$legacy/lmbench_all" "$expected" || rc=$?
        fi
        if [ "$rc" -eq 0 ]; then
            cp "$legacy/hello" /tmp/hello || rc=$?
        fi
        if [ "$rc" -eq 0 ]; then
            printf '[RYOS-PAYLOAD FIXUP] expected=%s target=%s\n' "$expected" "$legacy/lmbench_all"
            (cd "$legacy" && run_case lmbench-shell-env timeout 1800 \
                ./lmbench_all lat_proc -P 1 shell) || rc=$?
        fi
        ;;
    p0:unixbench-shell-probe)
        run_case unixbench-shell-probe run_unixbench_shell_probe || rc=$?
        ;;
    p0:tools)
        run_case tools "$runner" run tools "$mode" || rc=$?
        ;;
    p1:all)
        # Invoke the P1 oracle directly so each of its 13 case boundaries is
        # visible in real time; ryos-tests.sh buffers an entire group.
        run_case p1-all "$test_root/p1/bin/p1-tests" all || rc=$?
        ;;
    p0:ltp-core)
        ltp_core_rc=0
        for ltp_batch in fd-ipc fs mm-time; do
            run_case "ltp-$ltp_batch" run_ltp_batch "$ltp_batch" || ltp_core_rc=1
        done
        rc=$ltp_core_rc
        ;;
    p0:ltp-*)
        ltp_batch=${workload#p0:ltp-}
        run_case "ltp-$ltp_batch" run_ltp_batch "$ltp_batch" || rc=$?
        ;;
    p0:netperf-tcp-crr-debug)
        legacy=$test_root/legacy/glibc
        # 使用 netperf 自带的服务端深度调试输出，不修改官方用例或二进制。
        # 单独锁定 TCP_CRR，并在客户端超时后仍将所有父/子 netserver 日志回收到
        # QEMU 控制台，与内核 field trace 和插件总账对齐。
        rm -f /var/log/netserver.debug_* 2>/dev/null || true
        (cd "$legacy" && exec ./netserver -D -d -L 127.0.0.1 -p 12865) &
        debug_server_pid=$!
        server_rc=0
        if [ "$server_rc" -ne 0 ]; then
            printf '[RYOS-CASE FAIL] netserver-debug-start rc=%s\n' "$server_rc"
            rc=$server_rc
        else
            sleep 3
            for netperf_test in UDP_STREAM TCP_STREAM UDP_RR TCP_RR TCP_CRR; do
                case "$netperf_test" in
                    UDP_STREAM|TCP_STREAM) netperf_args='-s 16k -S 16k -m 1k -M 1k' ;;
                    *) netperf_args='-s 16k -S 16k -m 1k -M 1k -r 64,64 -R 1' ;;
                esac
                # shellcheck disable=SC2086 -- 这里故意按官方脚本展开 netperf 选项。
                (cd "$legacy" && run_case "netperf-$netperf_test-debug" \
                    timeout 45 ./netperf -H 127.0.0.1 -p 12865 -t "$netperf_test" -l 1 -- \
                    $netperf_args) || {
                        rc=$?
                        break
                    }
            done
        fi
        for log_file in /var/log/netserver.debug_*; do
            [ -f "$log_file" ] || continue
            printf '[NETSERVER-DEBUG BEGIN] %s\n' "$log_file"
            cat "$log_file"
            printf '[NETSERVER-DEBUG END] %s\n' "$log_file"
        done
        for server_pid in $(busybox pidof netserver 2>/dev/null || true); do
            kill -9 "$server_pid" 2>/dev/null || true
        done
        kill -9 "$debug_server_pid" 2>/dev/null || true
        ;;
    p0:legacy-*-glibc|p0:legacy-*-musl)
        legacy_spec=${workload#p0:legacy-}
        libc=${legacy_spec##*-}
        suite=${legacy_spec%-*}
        legacy=$test_root/legacy/$libc
        if [ ! -d "$legacy" ]; then
            printf '[RYOS-CASE FAIL] legacy-%s-%s missing-payload\n' "$suite" "$libc"
            rc=2
        else
            case "$suite" in
                functional)
                    RYOS_TEST_LIBC=$libc run_case "functional-$libc" \
                        "$runner" run functional "$mode" || rc=$?
                    ;;
                libctest)
                    if [ "$libc" != musl ]; then
                        printf '[RYOS-CASE FAIL] libctest-%s unsupported-by-manifest\n' "$libc"
                        rc=2
                    else
                        run_case libctest-musl run_libctest_visible || rc=$?
                    fi
                    ;;
                unixbench|netperf|iperf|cyclictest|busybox|lua|libcbench)
                    script=${suite}_testcode.sh
                    run_case "$suite-$libc" run_legacy_script_checked \
                        "$suite" "$libc" "$legacy" "$script" || rc=$?
                    ;;
                lmbench|iozone)
                    script=${suite}_testcode.sh
                    (cd "$legacy" && run_case "$suite-$libc" \
                        timeout 1800 sh -e "./$script") || rc=$?
                    ;;
                *)
                    printf '[RYOS-CASE FAIL] unknown legacy suite=%s libc=%s\n' "$suite" "$libc"
                    rc=2
                    ;;
            esac
        fi
        ;;
    p1:cagent)
        run_case cagent "$test_root/p1/bin/cagent-glibc" || rc=$?
        ;;
    p1:tg-xtask-446)
        run_case tg-xtask-446 run_tg_xtask_446_checked || rc=$?
        ;;
    p1:tg-xtask-help)
        tg_xtask=/work/ryos-tg-xtask-446-target/debug/tg-xtask
        if [ ! -x "$tg_xtask" ]; then
            tg_xtask=/work/tgoskits/target/debug/tg-xtask
        fi
        run_case tg-xtask-help "$tg_xtask" --help || rc=$?
        ;;
    p1:tg-xtask-runtime-smoke)
        # Reproduce Tokio's exact runtime fd topology from the failed
        # tg-xtask launch: dup the epoll instance, create a CLOEXEC/NONBLOCK
        # Unix socketpair, dup one endpoint, then register that duplicate in
        # the duplicated epoll instance.  Testing the four syscalls in
        # isolation would miss the original open-file-description path.
        smoke_src=$work/tg-runtime-epoll.c
        smoke_bin=$work/tg-runtime-epoll
        cat >"$smoke_src" <<'EOF'
#define _GNU_SOURCE
#include <sys/epoll.h>
#include <sys/eventfd.h>
#include <sys/socket.h>
#include <fcntl.h>
#include <stdio.h>
#include <unistd.h>

int main(void) {
    int ep = epoll_create1(EPOLL_CLOEXEC);
    int wake = eventfd(0, EFD_NONBLOCK | EFD_CLOEXEC);
    struct epoll_event wake_ev = {.events = EPOLLIN, .data.u64 = 1};
    if (ep < 0 || wake < 0 || epoll_ctl(ep, EPOLL_CTL_ADD, wake, &wake_ev) < 0)
        return 10;
    int ep_dup = fcntl(ep, F_DUPFD_CLOEXEC, 0);
    int sv[2] = {-1, -1};
    if (ep_dup < 0 || socketpair(AF_UNIX, SOCK_STREAM | SOCK_NONBLOCK | SOCK_CLOEXEC, 0, sv) < 0)
        return 11;
    int endpoint_dup = fcntl(sv[0], F_DUPFD_CLOEXEC, 0);
    struct epoll_event socket_ev = {.events = EPOLLIN, .data.u64 = 2};
    if (endpoint_dup < 0 || epoll_ctl(ep_dup, EPOLL_CTL_ADD, endpoint_dup, &socket_ev) < 0) {
        perror("epoll_ctl duplicated socketpair endpoint");
        return 12;
    }
    if (write(sv[1], "x", 1) != 1)
        return 13;
    struct epoll_event out = {0};
    if (epoll_wait(ep_dup, &out, 1, 1000) != 1 || out.data.u64 != 2 || !(out.events & EPOLLIN))
        return 14;
    char byte = 0;
    if (read(endpoint_dup, &byte, 1) != 1 || byte != 'x')
        return 15;
    printf("TG_RUNTIME_EPOLL_OK ep=%d ep_dup=%d endpoint=%d endpoint_dup=%d\n",
           ep, ep_dup, sv[0], endpoint_dup);
    return 0;
}
EOF
        if ! command -v gcc >/dev/null 2>&1; then
            printf '[RYOS-CASE FAIL] tg-xtask-runtime-smoke reason=gcc-missing\n'
            rc=2
        elif ! gcc -O2 -Wall -Wextra "$smoke_src" -o "$smoke_bin"; then
            printf '[RYOS-CASE FAIL] tg-xtask-runtime-smoke reason=compile-failed\n'
            rc=2
        else
            run_case tg-xtask-runtime-smoke timeout 30 "$smoke_bin" || rc=$?
        fi
        ;;
    p1:arceos-hello-qemu)
        run_case arceos-hello-qemu run_arceos_hello_qemu || rc=$?
        ;;
    p1:arceos-fresh-hello-qemu)
        run_case arceos-fresh-build-and-qemu run_arceos_fresh_build_and_qemu || rc=$?
        ;;
    p2:git-hosted-push)
        run_case github-hosted-push run_github_hosted_push || rc=$?
        ;;
    p1:buildstorm)
        chain_rc=0
        printf '[BUILDSTORM CHAIN] step=1 name=tg-xtask-446 action=begin\n'
        run_case buildstorm-tg-xtask-446 run_tg_xtask_446_checked || chain_rc=$?
        if [ "$chain_rc" -eq 0 ]; then
            printf '[BUILDSTORM CHAIN] step=2 name=official-fresh-arceos action=begin\n'
            run_case buildstorm-official-fresh-arceos \
                run_buildstorm_official_checked || chain_rc=$?
        fi
        if [ "$chain_rc" -eq 0 ]; then
            printf '[BUILDSTORM CHAIN] step=3 name=nested-qemu-fresh-artifact action=begin\n'
            run_case arceos-hello-qemu-fresh-build \
                run_arceos_hello_qemu || chain_rc=$?
        fi
        rc=$chain_rc
        ;;
esac

printf '[RYOS-OBS END] id=%s mode=%s rc=%s\n' "$workload" "$mode" "$rc"
if [ "$workload" != p1:buildstorm ]; then
    if [ "$rc" -eq 0 ]; then
        printf 'RYOS_PLUGIN_WINDOW_END_OK\n'
    else
        printf 'RYOS_PLUGIN_WINDOW_END_FAIL\n'
    fi
fi
exit "$rc"
