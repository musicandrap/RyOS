#!/bin/sh

# PTY、会话与前台进程组基线。失败项是预期能力缺口，不代表探针失效。
set -u
work=/tmp/ryos-pty-job-control
rm -rf "$work"
mkdir -p "$work"

cat >"$work/pty-job-control.c" <<'EOF'
#define _GNU_SOURCE
#include <sys/ioctl.h>
#include <sys/select.h>
#include <sys/types.h>
#include <sys/wait.h>
#include <errno.h>
#include <fcntl.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <termios.h>
#include <unistd.h>

static int passes, failures;
static void result(const char *name, int ok, const char *detail) {
    printf("[PTY %s] %s%s%s\n", ok ? "CAP_PASS" : "CAP_FAIL", name,
           detail ? " " : "", detail ? detail : "");
    ok ? passes++ : failures++;
}

static int read_until(int fd, char *buf, size_t size, const char *needle, int timeout_ms) {
    size_t used = 0;
    while (used + 1 < size && timeout_ms > 0) {
        fd_set set;
        FD_ZERO(&set);
        FD_SET(fd, &set);
        struct timeval tv = {.tv_sec = 0, .tv_usec = 20000};
        int rc = select(fd + 1, &set, NULL, NULL, &tv);
        timeout_ms -= 20;
        if (rc < 0 && errno == EINTR) continue;
        if (rc <= 0) continue;
        ssize_t got = read(fd, buf + used, size - used - 1);
        if (got <= 0) break;
        used += (size_t)got;
        buf[used] = 0;
        if (strstr(buf, needle)) return 1;
    }
    return 0;
}

int main(void) {
    errno = 0;
    int master = posix_openpt(O_RDWR | O_NOCTTY | O_NONBLOCK);
    char detail[256];
    snprintf(detail, sizeof(detail), "master=%d errno=%d", master, errno);
    result("ptmx:open", master >= 0, detail);
    if (master < 0) {
        printf("[PTY SUMMARY] cap_pass=%d cap_fail=%d\n", passes, failures);
        return 1;
    }

    int granted = grantpt(master);
    int unlocked = unlockpt(master);
    char *slave_name = ptsname(master);
    snprintf(detail, sizeof(detail), "grant=%d unlock=%d slave=%s errno=%d",
             granted, unlocked, slave_name ? slave_name : "(null)", errno);
    result("ptmx:grant-unlock-ptsname", granted == 0 && unlocked == 0 && slave_name != NULL, detail);
    if (!slave_name) { close(master); return 1; }

    int child_error[2];
    if (pipe2(child_error, O_CLOEXEC | O_NONBLOCK) != 0) {
        result("pty:child-error-pipe", 0, strerror(errno));
        close(master);
        return 1;
    }
    pid_t child = fork();
    if (child == 0) {
        close(child_error[0]);
        if (setsid() < 0) { write(child_error[1], "1", 1); _exit(101); }
        int slave = open(slave_name, O_RDWR);
        if (slave < 0) { write(child_error[1], "2", 1); _exit(102); }
        if (ioctl(slave, TIOCSCTTY, 0) < 0) { write(child_error[1], "3", 1); _exit(103); }
        if (tcsetpgrp(slave, getpgrp()) < 0) { write(child_error[1], "4", 1); _exit(104); }
        int d0 = dup2(slave, STDIN_FILENO);
        int d1 = dup2(slave, STDOUT_FILENO);
        int d2 = dup2(slave, STDERR_FILENO);
        if (d0 != STDIN_FILENO || d1 != STDOUT_FILENO || d2 != STDERR_FILENO) {
            write(child_error[1], "6", 1); _exit(106);
        }
        char report[96];
        int report_len = snprintf(report, sizeof(report), "D:pg=%d fg0=%d tty=%d;",
                                  getpgrp(), tcgetpgrp(STDIN_FILENO), isatty(STDIN_FILENO));
        write(child_error[1], report, (size_t)report_len);
        if (slave > STDERR_FILENO) close(slave);
        execl("/bin/sh", "sh", "-i", (char *)NULL);
        write(child_error[1], "5", 1);
        _exit(105);
    }
    close(child_error[1]);

    char output[4096] = {0};
    int shell_ready = read_until(master, output, sizeof(output), "#", 1500) ||
                      read_until(master, output, sizeof(output), "$", 500);
    /* 输入文本本身不含完整结果标记，避免把终端 ECHO 误当成 shell 已执行。 */
    const char command[] = "A=RYOS; printf '%s_PTY_EXEC_OK\\n' \"$A\"\n";
    int wrote = write(master, command, sizeof(command) - 1) == (ssize_t)(sizeof(command) - 1);
    int echoed = read_until(master, output, sizeof(output), "RYOS_PTY_EXEC_OK", 1500);
    pid_t fg = tcgetpgrp(master);
    int early_status = 0;
    pid_t early_wait = waitpid(child, &early_status, WNOHANG | WUNTRACED | WCONTINUED);
    char child_stage[96] = {0};
    int stage_read = (int)read(child_error[0], child_stage, sizeof(child_stage) - 1);
    snprintf(detail, sizeof(detail), "child=%d ready=%d wrote=%d echoed=%d fg=%d early_wait=%d status=%d stage=%s/%d output=%.*s",
             child, shell_ready, wrote, echoed, fg, early_wait, early_status,
             stage_read > 0 ? child_stage : "0", stage_read, 120, output);
    result("pty:interactive-shell", child > 0 && wrote && echoed, detail);
    result("pty:foreground-pgrp", fg == child, detail);

    struct winsize ws = {.ws_row = 41, .ws_col = 123};
    int setw = ioctl(master, TIOCSWINSZ, &ws);
    struct winsize got = {0};
    int getw = ioctl(master, TIOCGWINSZ, &got);
    snprintf(detail, sizeof(detail), "set=%d get=%d rows=%u cols=%u", setw, getw, got.ws_row, got.ws_col);
    result("pty:winsize", setw == 0 && getw == 0 && got.ws_row == 41 && got.ws_col == 123, detail);

    if (echoed) write(master, "exit\n", 5);
    else {
        if (early_wait == child && WIFSTOPPED(early_status)) kill(child, SIGCONT);
        kill(child, SIGKILL);
    }
    int status = 0;
    int waited;
    if (early_wait == child && (WIFEXITED(early_status) || WIFSIGNALED(early_status))) {
        status = early_status;
        waited = 1;
    } else {
        waited = waitpid(child, &status, 0) == child;
    }
    snprintf(detail, sizeof(detail), "waited=%d status=%d", waited, status);
    result("pty:child-reap", waited && WIFEXITED(status), detail);
    close(master);
    close(child_error[0]);
    printf("[PTY SUMMARY] cap_pass=%d cap_fail=%d\n", passes, failures);
    return failures == 0 ? 0 : 1;
}
EOF

if ! command -v gcc >/dev/null 2>&1; then
    echo '[PTY PROBE_ERROR] gcc missing'
    exit 2
fi
if ! gcc -O2 -Wall -Wextra "$work/pty-job-control.c" -o "$work/pty-job-control" >"$work/build.log" 2>&1; then
    echo '[PTY PROBE_ERROR] compile failed'
    sed -n '1,160p' "$work/build.log"
    exit 2
fi
timeout 15 "$work/pty-job-control"
rc=$?
if [ "$rc" -ne 0 ]; then
    echo "[RYOS_PROBE_RESULT] status=FAIL probe=pty-job-control rc=$rc"
    exit "$rc"
fi
echo '[RYOS_PROBE_RESULT] status=PASS probe=pty-job-control meaning=measurement-complete'
