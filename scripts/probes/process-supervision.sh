#!/bin/sh

# 进程监督与作业控制基础语义。PASS 表示探针完整结束，CAP_* 才表示能力结论。
set -u
work=/tmp/ryos-process-supervision
rm -rf "$work"
mkdir -p "$work"

cat >"$work/process-supervision.c" <<'EOF'
#define _GNU_SOURCE
#include <sys/syscall.h>
#include <sys/types.h>
#include <sys/wait.h>
#include <errno.h>
#include <poll.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

static int passes, failures;
static volatile sig_atomic_t alarm_seen;

static void result(const char *name, int ok, const char *detail) {
    printf("[PROCESS %s] %s%s%s\n", ok ? "CAP_PASS" : "CAP_FAIL", name,
           detail ? " " : "", detail ? detail : "");
    ok ? passes++ : failures++;
}

static void alarm_handler(int sig) { (void)sig; alarm_seen = 1; }

static int wait_for_state(pid_t child, int options, int *status, int timeout_ms) {
    while (timeout_ms > 0) {
        pid_t rc = waitpid(child, status, options | WNOHANG);
        if (rc == child) return 1;
        if (rc < 0) return 0;
        usleep(10000);
        timeout_ms -= 10;
    }
    return 0;
}

static void test_session(void) {
    pid_t child = fork();
    if (child == 0) {
        pid_t me = getpid();
        errno = 0;
        pid_t sid1 = setsid();
        pid_t query = getsid(0);
        int first_errno = errno;
        errno = 0;
        pid_t sid2 = setsid();
        int second_errno = errno;
        _exit(sid1 == me && query == me && first_errno == 0 && sid2 == -1 && second_errno == EPERM ? 0 : 1);
    }
    int status = 0;
    int ok = child > 0 && waitpid(child, &status, 0) == child && WIFEXITED(status) && WEXITSTATUS(status) == 0;
    result("setsid+getsid", ok, ok ? NULL : "session state not preserved");
}

static void test_stop_continue_wait(void) {
    int gate[2];
    if (pipe(gate) != 0) { result("wait:stop-continue-exit", 0, "pipe failed"); return; }
    pid_t child = fork();
    if (child == 0) {
        close(gate[1]);
        raise(SIGSTOP);
        char release;
        if (read(gate[0], &release, 1) != 1) _exit(24);
        _exit(23);
    }
    close(gate[0]);
    int stopped = 0, continued = 0, exited = 0, status = 0;
    if (child > 0 && wait_for_state(child, WUNTRACED, &status, 2000) && WIFSTOPPED(status)) stopped = 1;
    if (stopped && kill(child, SIGCONT) == 0) {
#ifdef WCONTINUED
        if (wait_for_state(child, WCONTINUED, &status, 2000) && WIFCONTINUED(status)) continued = 1;
#else
        continued = 1;
#endif
    }
    if (continued) write(gate[1], "R", 1);
    close(gate[1]);
    if (stopped && continued && wait_for_state(child, 0, &status, 2000) && WIFEXITED(status) && WEXITSTATUS(status) == 23) exited = 1;
    if (!exited && child > 0) { kill(child, SIGKILL); waitpid(child, &status, 0); }
    char detail[96];
    snprintf(detail, sizeof(detail), "stopped=%d continued=%d exited=%d", stopped, continued, exited);
    result("wait:stop-continue-exit", stopped && continued && exited, detail);
}

static void test_process_group_signal(void) {
    int ready[2];
    if (pipe(ready) != 0) { result("process-group:signal-tree", 0, "pipe failed"); return; }
    pid_t leader = fork();
    if (leader == 0) {
        close(ready[0]);
        if (setpgid(0, 0) != 0) _exit(2);
        pid_t worker = fork();
        if (worker == 0) { for (;;) pause(); }
        if (worker < 0) _exit(3);
        write(ready[1], "R", 1);
        for (;;) pause();
    }
    close(ready[1]);
    char marker = 0;
    struct pollfd ready_poll = {.fd = ready[0], .events = POLLIN};
    int announced = poll(&ready_poll, 1, 2000) == 1 && read(ready[0], &marker, 1) == 1;
    close(ready[0]);
    int sent = announced ? kill(-leader, SIGTERM) : -1;
    int status = 0;
    int waited = wait_for_state(leader, 0, &status, 2000);
    if (!waited && leader > 0) { kill(leader, SIGKILL); waitpid(leader, &status, 0); }
    int ok = announced && sent == 0 && waited && WIFSIGNALED(status) && WTERMSIG(status) == SIGTERM;
    char detail[96];
    snprintf(detail, sizeof(detail), "announced=%d sent=%d waited=%d status=%d", announced, sent, waited, status);
    result("process-group:signal-tree", ok, detail);
}

static void test_exec_failure_status(void) {
    /*
     * A build shell executes hundreds of short-lived helpers.  One successful
     * observation is too weak to expose a wait/exit publication race, so keep
     * this test bounded but repeat it enough to cross CPUs and scheduler turns.
     */
    enum { ROUNDS = 32 };
    int ok = 1;
    int bad_round = -1, status = 0, wait_errno = 0, child_errno = -1;
    pid_t child = -1, waited = -1;

    for (int round = 0; round < ROUNDS; round++) {
        int report[2];
        if (pipe(report) != 0) {
            ok = 0;
            bad_round = round;
            break;
        }
        child = fork();
        if (child == 0) {
            close(report[0]);
            execl("/definitely/missing/ryos", "ryos", (char *)NULL);
            int exec_errno = errno;
            (void)write(report[1], &exec_errno, sizeof(exec_errno));
            _exit(exec_errno);
        }
        close(report[1]);
        child_errno = -1;
        ssize_t got = read(report[0], &child_errno, sizeof(child_errno));
        close(report[0]);
        errno = 0;
        status = 0;
        waited = child > 0 ? waitpid(child, &status, 0) : -1;
        wait_errno = errno;
        if (child <= 0 || got != (ssize_t)sizeof(child_errno) ||
            waited != child || !WIFEXITED(status) ||
            WEXITSTATUS(status) != ENOENT || child_errno != ENOENT) {
            ok = 0;
            bad_round = round;
            if (child > 0 && waited != child) {
                kill(child, SIGKILL);
                waitpid(child, &status, 0);
            }
            break;
        }
    }

    char detail[192];
    snprintf(detail, sizeof(detail),
             "rounds=%d bad_round=%d child=%d waited=%d raw_status=%d exited=%d exit=%d child_errno=%d wait_errno=%d",
             ROUNDS, bad_round, child, waited, status, WIFEXITED(status),
             WIFEXITED(status) ? WEXITSTATUS(status) : -1, child_errno, wait_errno);
    result("exec:enoent-visible-to-parent", ok, detail);
}

static void test_waitid(void) {
    pid_t child = fork();
    if (child == 0) _exit(37);
    siginfo_t info;
    memset(&info, 0, sizeof(info));
    int rc = waitid(P_PID, child, &info, WEXITED);
    char detail[128];
    snprintf(detail, sizeof(detail), "rc=%d signo=%d code=%d status=%d pid=%d errno=%d",
             rc, info.si_signo, info.si_code, info.si_status, info.si_pid, errno);
    result("waitid:siginfo", rc == 0 && info.si_pid == child && info.si_code == CLD_EXITED && info.si_status == 37, detail);
}

static void test_restartable_read(void) {
    int p[2];
    if (pipe(p) != 0) { result("signal:sa-restart-read", 0, "pipe failed"); return; }
    pid_t writer = fork();
    if (writer == 0) {
        close(p[0]);
        usleep(120000);
        write(p[1], "X", 1);
        _exit(0);
    }
    close(p[1]);
    struct sigaction sa;
    memset(&sa, 0, sizeof(sa));
    sa.sa_handler = alarm_handler;
    sa.sa_flags = SA_RESTART;
    sigemptyset(&sa.sa_mask);
    sigaction(SIGALRM, &sa, NULL);
    ualarm(30000, 0);
    char byte = 0;
    int rr = (int)read(p[0], &byte, 1);
    int status = 0;
    waitpid(writer, &status, 0);
    char detail[96];
    snprintf(detail, sizeof(detail), "alarm=%d read=%d byte=%d errno=%d", alarm_seen, rr, byte, errno);
    result("signal:sa-restart-read", alarm_seen && rr == 1 && byte == 'X', detail);
    close(p[0]);
}

static void test_pidfd_signal(void) {
#if defined(SYS_pidfd_open) && defined(SYS_pidfd_send_signal)
    pid_t child = fork();
    if (child == 0) { for (;;) pause(); }
    int pfd = child > 0 ? (int)syscall(SYS_pidfd_open, child, 0) : -1;
    int sent = pfd >= 0 ? (int)syscall(SYS_pidfd_send_signal, pfd, SIGTERM, NULL, 0) : -1;
    int send_errno = errno;
    if (child > 0 && sent != 0) kill(child, SIGKILL);
    int status = 0;
    int waited = child > 0 && waitpid(child, &status, 0) == child;
    char detail[96];
    snprintf(detail, sizeof(detail), "pidfd=%d sent=%d waited=%d status=%d errno=%d", pfd, sent, waited, status, send_errno);
    result("pidfd:send-signal", pfd >= 0 && sent == 0 && waited && WIFSIGNALED(status), detail);
    if (pfd >= 0) close(pfd);
#else
    result("pidfd:send-signal", 0, "syscall numbers absent in libc headers");
#endif
}

int main(void) {
    setvbuf(stdout, NULL, _IONBF, 0);
    test_session();
    test_stop_continue_wait();
    test_process_group_signal();
    test_exec_failure_status();
    test_waitid();
    test_restartable_read();
    test_pidfd_signal();
    printf("[PROCESS SUMMARY] cap_pass=%d cap_fail=%d\n", passes, failures);
    return failures == 0 ? 0 : 1;
}
EOF

if ! command -v gcc >/dev/null 2>&1; then
    echo '[PROCESS PROBE_ERROR] gcc missing'
    exit 2
fi
if ! gcc -O2 -Wall -Wextra "$work/process-supervision.c" -o "$work/process-supervision" >"$work/build.log" 2>&1; then
    echo '[PROCESS PROBE_ERROR] compile failed'
    sed -n '1,160p' "$work/build.log"
    exit 2
fi
timeout 30 "$work/process-supervision"
rc=$?
if [ "$rc" -ne 0 ]; then
    echo "[RYOS_PROBE_RESULT] status=FAIL probe=process-supervision rc=$rc"
    exit "$rc"
fi
echo '[RYOS_PROBE_RESULT] status=PASS probe=process-supervision meaning=measurement-complete'
