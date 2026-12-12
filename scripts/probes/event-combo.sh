#!/bin/sh

# 事件接口组合基线。每个能力打印 CAP_PASS/CAP_FAIL；任一能力失败时
# 探针整体必须非零退出，避免外层把“测量跑完”误写成“语义通过”。
set -u

work=/tmp/ryos-event-combo
rm -rf "$work"
mkdir -p "$work"

cat >"$work/event-combo.c" <<'EOF'
#define _GNU_SOURCE
#include <sys/epoll.h>
#include <sys/eventfd.h>
#include <sys/inotify.h>
#include <sys/socket.h>
#include <sys/signalfd.h>
#include <sys/timerfd.h>
#include <errno.h>
#include <inttypes.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>
#include <unistd.h>

static int passes;
static int failures;

static void result(const char *name, int ok, const char *detail) {
    printf("[EVENT %s] %s%s%s\n", ok ? "CAP_PASS" : "CAP_FAIL", name,
           detail ? " " : "", detail ? detail : "");
    ok ? passes++ : failures++;
}

static int wait_one(int ep, int timeout_ms, uint32_t *events) {
    struct epoll_event out = {0};
    int rc = epoll_wait(ep, &out, 1, timeout_ms);
    if (rc == 1 && events) *events = out.events;
    return rc;
}

static void test_eventfd_level(void) {
    int ep = epoll_create1(EPOLL_CLOEXEC);
    int fd = eventfd(0, EFD_NONBLOCK | EFD_CLOEXEC);
    struct epoll_event ev = {.events = EPOLLIN, .data.u64 = 0x11};
    uint64_t three = 3, got = 0;
    int ctl = ep >= 0 && fd >= 0 ? epoll_ctl(ep, EPOLL_CTL_ADD, fd, &ev) : -1;
    int wr = ctl == 0 ? (int)write(fd, &three, sizeof(three)) : -1;
    int first = wr == 8 ? wait_one(ep, 100, NULL) : -1;
    int repeated = first == 1 ? wait_one(ep, 0, NULL) : -1;
    int rr = repeated == 1 ? (int)read(fd, &got, sizeof(got)) : -1;
    int drained = rr == 8 ? wait_one(ep, 0, NULL) : -1;
    int ok = ep >= 0 && fd >= 0 && ctl == 0 && wr == 8 && first == 1 && repeated == 1 &&
             rr == 8 && got == 3 && drained == 0;
    char detail[160];
    snprintf(detail, sizeof(detail), "ep=%d fd=%d ctl=%d write=%d first=%d repeated=%d read=%d got=%" PRIu64 " drained=%d errno=%d",
             ep, fd, ctl, wr, first, repeated, rr, got, drained, errno);
    result("eventfd+epoll:level", ok, detail);
    if (fd >= 0) close(fd);
    if (ep >= 0) close(ep);
}

static void test_eventfd_semaphore(void) {
    int fd = eventfd(2, EFD_NONBLOCK | EFD_SEMAPHORE);
    uint64_t a = 0, b = 0;
    int ok = fd >= 0 && read(fd, &a, 8) == 8 && read(fd, &b, 8) == 8 && a == 1 && b == 1;
    result("eventfd:semaphore", ok, ok ? NULL : strerror(errno));
    if (fd >= 0) close(fd);
}

static void test_eventfd_overflow(void) {
    int fd = eventfd(0, EFD_NONBLOCK);
    uint64_t almost_full = UINT64_MAX - 1, one = 1;
    int first = fd >= 0 ? (int)write(fd, &almost_full, 8) : -1;
    errno = 0;
    int second = fd >= 0 ? (int)write(fd, &one, 8) : -1;
    int saved = errno;
    int ok = first == 8 && second == -1 && (saved == EAGAIN || saved == EWOULDBLOCK);
    char detail[96];
    snprintf(detail, sizeof(detail), "first=%d second=%d errno=%d", first, second, saved);
    result("eventfd:overflow-eagain", ok, detail);
    if (fd >= 0) close(fd);
}

static void test_epoll_edge(void) {
    int ep = epoll_create1(0), fd = eventfd(0, EFD_NONBLOCK);
    struct epoll_event ev = {.events = EPOLLIN | EPOLLET, .data.u64 = 0x22};
    uint64_t one = 1, got;
    int first = -1, second = -1, third = -1;
    if (ep >= 0 && fd >= 0 && epoll_ctl(ep, EPOLL_CTL_ADD, fd, &ev) == 0 && write(fd, &one, 8) == 8) {
        first = wait_one(ep, 100, NULL);
        second = wait_one(ep, 0, NULL);
        read(fd, &got, 8);
        write(fd, &one, 8);
        third = wait_one(ep, 100, NULL);
    }
    char detail[96];
    snprintf(detail, sizeof(detail), "first=%d repeated=%d next-edge=%d", first, second, third);
    result("epoll:edge", first == 1 && second == 0 && third == 1, detail);
    if (fd >= 0) close(fd);
    if (ep >= 0) close(ep);
}

static void test_epoll_oneshot(void) {
    int ep = epoll_create1(0), fd = eventfd(0, EFD_NONBLOCK);
    struct epoll_event ev = {.events = EPOLLIN | EPOLLONESHOT, .data.u64 = 0x33};
    uint64_t one = 1, got;
    int first = -1, disabled = -1, rearmed = -1;
    if (ep >= 0 && fd >= 0 && epoll_ctl(ep, EPOLL_CTL_ADD, fd, &ev) == 0 && write(fd, &one, 8) == 8) {
        first = wait_one(ep, 100, NULL);
        read(fd, &got, 8);
        write(fd, &one, 8);
        disabled = wait_one(ep, 0, NULL);
        if (epoll_ctl(ep, EPOLL_CTL_MOD, fd, &ev) == 0)
            rearmed = wait_one(ep, 100, NULL);
    }
    char detail[96];
    snprintf(detail, sizeof(detail), "first=%d disabled=%d rearmed=%d", first, disabled, rearmed);
    result("epoll:oneshot-rearm", first == 1 && disabled == 0 && rearmed == 1, detail);
    if (fd >= 0) close(fd);
    if (ep >= 0) close(ep);
}

static void test_socketpair_edge(void) {
    int ep = epoll_create1(0), sv[2] = {-1, -1};
    struct epoll_event ev = {.events = EPOLLIN | EPOLLET, .data.u64 = 0x44};
    char byte = 'x', got = 0;
    int first = -1, repeated = -1, next_edge = -1;
    if (ep >= 0 && socketpair(AF_UNIX, SOCK_STREAM | SOCK_NONBLOCK, 0, sv) == 0 &&
        epoll_ctl(ep, EPOLL_CTL_ADD, sv[1], &ev) == 0 && write(sv[0], &byte, 1) == 1) {
        first = wait_one(ep, 100, NULL);
        repeated = wait_one(ep, 0, NULL);
        read(sv[1], &got, 1);
        write(sv[0], &byte, 1);
        next_edge = wait_one(ep, 100, NULL);
    }
    char detail[96];
    snprintf(detail, sizeof(detail), "first=%d repeated=%d next-edge=%d", first, repeated, next_edge);
    result("socketpair+epoll:edge", first == 1 && repeated == 0 && next_edge == 1, detail);
    if (sv[0] >= 0) close(sv[0]);
    if (sv[1] >= 0) close(sv[1]);
    if (ep >= 0) close(ep);
}

static void test_combined_event_loop(void) {
    sigset_t mask;
    sigemptyset(&mask);
    sigaddset(&mask, SIGUSR2);
    int blocked = sigprocmask(SIG_BLOCK, &mask, NULL);
    int ep = epoll_create1(EPOLL_CLOEXEC);
    int efd = eventfd(0, EFD_NONBLOCK | EFD_CLOEXEC);
    int tfd = timerfd_create(CLOCK_MONOTONIC, TFD_NONBLOCK | TFD_CLOEXEC);
    int sfd = signalfd(-1, &mask, SFD_NONBLOCK | SFD_CLOEXEC);
    int sv[2] = {-1, -1};
    int sock_ok = socketpair(AF_UNIX, SOCK_STREAM | SOCK_NONBLOCK, 0, sv) == 0;
    int fds[4] = {efd, tfd, sfd, sv[1]};
    int setup = blocked == 0 && ep >= 0 && efd >= 0 && tfd >= 0 && sfd >= 0 && sock_ok;
    for (int i = 0; setup && i < 4; i++) {
        struct epoll_event ev = {.events = EPOLLIN, .data.u32 = (uint32_t)(i + 1)};
        if (epoll_ctl(ep, EPOLL_CTL_ADD, fds[i], &ev) != 0) setup = 0;
    }
    struct itimerspec it = {0};
    it.it_value.tv_nsec = 10 * 1000 * 1000;
    uint64_t one = 1;
    if (setup && (timerfd_settime(tfd, 0, &it, NULL) != 0 || write(efd, &one, 8) != 8 ||
                  write(sv[0], "s", 1) != 1 || kill(getpid(), SIGUSR2) != 0)) setup = 0;
    unsigned seen = 0;
    for (int round = 0; setup && round < 8 && seen != 0xf; round++) {
        struct epoll_event out[4];
        int count = epoll_wait(ep, out, 4, 100);
        if (count < 0) { setup = 0; break; }
        for (int i = 0; i < count; i++) {
            unsigned id = out[i].data.u32;
            if (id >= 1 && id <= 4) seen |= 1u << (id - 1);
            char sink[128];
            (void)read(fds[id - 1], sink, sizeof(sink));
        }
    }
    char detail[96];
    snprintf(detail, sizeof(detail), "setup=%d seen=0x%x errno=%d", setup, seen, errno);
    result("epoll:eventfd+timerfd+signalfd+socket", setup && seen == 0xf, detail);
    for (int i = 0; i < 4; i++) if (fds[i] >= 0) close(fds[i]);
    if (sv[0] >= 0) close(sv[0]);
    if (ep >= 0) close(ep);
    signal(SIGUSR2, SIG_IGN);
    sigprocmask(SIG_UNBLOCK, &mask, NULL);
}

static void test_timerfd_periodic(void) {
    int fd = timerfd_create(CLOCK_MONOTONIC, TFD_CLOEXEC);
    struct itimerspec it = {0};
    it.it_value.tv_nsec = 20 * 1000 * 1000;
    it.it_interval.tv_nsec = 20 * 1000 * 1000;
    uint64_t expirations = 0;
    struct timespec nap = {.tv_nsec = 90 * 1000 * 1000};
    int armed = fd >= 0 ? timerfd_settime(fd, 0, &it, NULL) : -1;
    nanosleep(&nap, NULL);
    int rr = fd >= 0 ? (int)read(fd, &expirations, 8) : -1;
    char detail[96];
    snprintf(detail, sizeof(detail), "armed=%d read=%d expirations=%" PRIu64, armed, rr, expirations);
    result("timerfd:periodic-count", armed == 0 && rr == 8 && expirations >= 2, detail);
    if (fd >= 0) close(fd);
}

static void test_signalfd_read(void) {
    sigset_t mask;
    sigemptyset(&mask);
    sigaddset(&mask, SIGUSR1);
    int blocked = sigprocmask(SIG_BLOCK, &mask, NULL);
    int fd = signalfd(-1, &mask, SFD_NONBLOCK | SFD_CLOEXEC);
    int sent = kill(getpid(), SIGUSR1);
    struct signalfd_siginfo info;
    memset(&info, 0, sizeof(info));
    int rr = fd >= 0 ? (int)read(fd, &info, sizeof(info)) : -1;
    char detail[128];
    snprintf(detail, sizeof(detail), "blocked=%d fd=%d sent=%d read=%d signo=%u errno=%d",
             blocked, fd, sent, rr, info.ssi_signo, errno);
    result("signalfd:blocked-signal-read", blocked == 0 && fd >= 0 && sent == 0 &&
           rr == (int)sizeof(info) && info.ssi_signo == SIGUSR1, detail);
    if (fd >= 0) close(fd);
    /* signalfd 失败时信号仍待处理，直接解除屏蔽会终止探针本身。 */
    signal(SIGUSR1, SIG_IGN);
    sigprocmask(SIG_UNBLOCK, &mask, NULL);
}

static void test_inotify_event(void) {
    char path[] = "/tmp/ryos-inotify-XXXXXX";
    int tmpfd = mkstemp(path);
    int fd = inotify_init1(IN_NONBLOCK | IN_CLOEXEC);
    int wd = fd >= 0 ? inotify_add_watch(fd, path, IN_MODIFY | IN_CLOSE_WRITE) : -1;
    if (tmpfd >= 0) {
        write(tmpfd, "x", 1);
        close(tmpfd);
    }
    char buf[512];
    int rr = fd >= 0 ? (int)read(fd, buf, sizeof(buf)) : -1;
    char detail[128];
    snprintf(detail, sizeof(detail), "fd=%d wd=%d read=%d errno=%d", fd, wd, rr, errno);
    result("inotify:modify-event", fd >= 0 && wd >= 0 && rr >= (int)sizeof(struct inotify_event), detail);
    if (fd >= 0) close(fd);
    unlink(path);
}

int main(void) {
    test_eventfd_level();
    test_eventfd_semaphore();
    test_eventfd_overflow();
    test_epoll_edge();
    test_epoll_oneshot();
    test_socketpair_edge();
    test_timerfd_periodic();
    test_signalfd_read();
    test_inotify_event();
    test_combined_event_loop();
    printf("[EVENT SUMMARY] cap_pass=%d cap_fail=%d\n", passes, failures);
    return failures == 0 ? 0 : 1;
}
EOF

if ! command -v gcc >/dev/null 2>&1; then
    echo '[EVENT PROBE_ERROR] gcc missing'
    exit 2
fi
if ! gcc -O2 -Wall -Wextra "$work/event-combo.c" -o "$work/event-combo" >"$work/build.log" 2>&1; then
    echo '[EVENT PROBE_ERROR] compile failed'
    sed -n '1,160p' "$work/build.log"
    exit 2
fi
timeout 30 "$work/event-combo"
rc=$?
if [ "$rc" -ne 0 ]; then
    echo "[EVENT PROBE_ERROR] executable rc=$rc"
    echo '[RYOS_PROBE_RESULT] status=FAIL probe=event-combo reason=capability-failure'
    exit 2
fi

echo '[RYOS_PROBE_RESULT] status=PASS probe=event-combo meaning=measurement-complete'
