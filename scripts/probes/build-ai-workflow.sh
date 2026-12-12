#!/bin/sh

# 并发构建与 AI 工具底层工作流：真实 make -j、并行子进程、管道事件、
# 结构化输出、锁竞争、失败传播和原子补丁替换。
set -u
work=/tmp/ryos-build-ai-workflow
rm -rf "$work"
mkdir -p "$work/src" "$work/build"
pass=0
fail=0

cap() {
    if [ "$1" = 0 ]; then
        pass=$((pass + 1))
        echo "[BUILD_AI CAP_PASS] $2"
    else
        fail=$((fail + 1))
        echo "[BUILD_AI CAP_FAIL] $2${3:+ $3}"
    fi
}

if ! command -v gcc >/dev/null 2>&1 || ! command -v make >/dev/null 2>&1; then
    echo '[BUILD_AI PROBE_ERROR] gcc or make missing'
    exit 2
fi

i=0
while [ "$i" -lt 32 ]; do
    cat >"$work/src/mod$i.c" <<EOF
unsigned long module_$i(unsigned long value) {
    unsigned long n = value ^ $((i + 1));
    for (unsigned long j = 0; j < 2000; j++) n = n * 1664525UL + 1013904223UL + j;
    return n;
}
EOF
    i=$((i + 1))
done

{
    echo '#include <stdio.h>'
    i=0
    while [ "$i" -lt 32 ]; do echo "unsigned long module_$i(unsigned long);"; i=$((i + 1)); done
    echo 'int main(void) {'
    echo '  unsigned long sum = 0;'
    i=0
    while [ "$i" -lt 32 ]; do echo "  sum ^= module_$i($i);"; i=$((i + 1)); done
    echo '  printf("RYOS_PARALLEL_BUILD_OK %lu\\n", sum);'
    echo '  return 0;'
    echo '}'
} >"$work/src/main.c"

cat >"$work/Makefile" <<'EOF'
.RECIPEPREFIX := >
CC ?= gcc
CFLAGS := -O2 -Wall -Wextra
SOURCES := $(wildcard src/*.c)
OBJECTS := $(patsubst src/%.c,build/%.o,$(SOURCES))

all: build/app

build/app: $(OBJECTS)
>$(CC) $(OBJECTS) -o $@

build/%.o: src/%.c
>$(CC) $(CFLAGS) -c $< -o $@

clean:
>rm -f build/*.o build/app
EOF

if timeout 90 make -C "$work" -j8 all >"$work/make.log" 2>&1 &&
        "$work/build/app" >"$work/app.log" 2>&1 &&
        grep -q '^RYOS_PARALLEL_BUILD_OK ' "$work/app.log" &&
        [ "$(find "$work/build" -name '*.o' | wc -l | tr -d ' ')" = 33 ]; then
    cap 0 'make-j8:compile-link-run'
else
    cap 1 'make-j8:compile-link-run' "$(tail -n 4 "$work/make.log" 2>/dev/null | tr '\n' ' ')"
fi

# 一项故意失败的并行构建必须非零退出，且不能留下伪造的最终产物。
cp "$work/src/mod0.c" "$work/src/mod0.good"
printf 'this is a deliberate compile error\n' >"$work/src/mod0.c"
rm -f "$work/build/mod0.o" "$work/build/app"
if ! timeout 30 make -C "$work" -j8 all >"$work/make-fail.log" 2>&1 && [ ! -e "$work/build/app" ]; then
    cap 0 'make-j8:failure-propagation'
else
    cap 1 'make-j8:failure-propagation' 'make returned success or left final artifact'
fi
mv "$work/src/mod0.good" "$work/src/mod0.c"

cat >"$work/supervisor.c" <<'EOF'
#define _GNU_SOURCE
#include <sys/epoll.h>
#include <sys/file.h>
#include <sys/wait.h>
#include <errno.h>
#include <fcntl.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

#define WORKERS 8
#define MESSAGES 80

static int stream_test(void) {
    int ep = epoll_create1(EPOLL_CLOEXEC);
    if (ep < 0) return 10;
    pid_t children[WORKERS] = {0};
    int fds[WORKERS];
    char pending[WORKERS][8192];
    size_t used[WORKERS] = {0};
    int lines = 0, closed = 0;
    for (int i = 0; i < WORKERS; i++) {
        int p[2];
        if (pipe2(p, O_CLOEXEC | O_NONBLOCK) != 0) return 11;
        pid_t pid = fork();
        if (pid == 0) {
            close(p[0]);
            int flags = fcntl(p[1], F_GETFL);
            fcntl(p[1], F_SETFL, flags & ~O_NONBLOCK);
            for (int n = 0; n < MESSAGES; n++) {
                char line[128];
                int len = snprintf(line, sizeof(line), "{\"worker\":%d,\"seq\":%d,\"ok\":true}\n", i, n);
                int split = len / 2;
                if (write(p[1], line, split) != split || write(p[1], line + split, len - split) != len - split) _exit(2);
            }
            close(p[1]);
            _exit(0);
        }
        close(p[1]);
        children[i] = pid;
        fds[i] = p[0];
        struct epoll_event ev = {.events = EPOLLIN | EPOLLRDHUP | EPOLLHUP, .data.u32 = (unsigned)i};
        if (epoll_ctl(ep, EPOLL_CTL_ADD, p[0], &ev) != 0) return 12;
    }
    while (closed < WORKERS) {
        struct epoll_event events[WORKERS];
        int count = epoll_wait(ep, events, WORKERS, 3000);
        if (count <= 0) return 13;
        for (int e = 0; e < count; e++) {
            int i = (int)events[e].data.u32;
            for (;;) {
                ssize_t n = read(fds[i], pending[i] + used[i], sizeof(pending[i]) - used[i]);
                if (n > 0) {
                    used[i] += (size_t)n;
                    size_t start = 0;
                    for (size_t j = 0; j < used[i]; j++) if (pending[i][j] == '\n') {
                        pending[i][j] = 0;
                        if (strstr(pending[i] + start, "\"ok\":true")) lines++;
                        start = j + 1;
                    }
                    if (start) { memmove(pending[i], pending[i] + start, used[i] - start); used[i] -= start; }
                    continue;
                }
                if (n == 0) {
                    epoll_ctl(ep, EPOLL_CTL_DEL, fds[i], NULL);
                    close(fds[i]); fds[i] = -1; closed++; break;
                }
                if (errno == EAGAIN || errno == EWOULDBLOCK) break;
                return 14;
            }
        }
    }
    int ok = lines == WORKERS * MESSAGES;
    for (int i = 0; i < WORKERS; i++) {
        int status = 0;
        if (waitpid(children[i], &status, 0) != children[i] || !WIFEXITED(status) || WEXITSTATUS(status)) ok = 0;
    }
    close(ep);
    printf("[BUILD_AI STREAM] lines=%d expected=%d\n", lines, WORKERS * MESSAGES);
    return ok ? 0 : 15;
}

static int lock_test(void) {
    int fd = open("/tmp/ryos-build-ai-workflow/lock", O_CREAT | O_RDWR, 0644);
    if (fd < 0 || flock(fd, LOCK_EX) != 0) return 20;
    int answer[2]; if (pipe(answer) != 0) return 21;
    pid_t child = fork();
    if (child == 0) {
        close(answer[0]);
        int other = open("/tmp/ryos-build-ai-workflow/lock", O_RDWR);
        errno = 0;
        int rc = flock(other, LOCK_EX | LOCK_NB);
        int value[2] = {rc, errno};
        write(answer[1], value, sizeof(value));
        _exit(0);
    }
    close(answer[1]);
    int value[2] = {0};
    int rr = (int)read(answer[0], value, sizeof(value));
    int status = 0; waitpid(child, &status, 0);
    flock(fd, LOCK_UN); close(fd); close(answer[0]);
    printf("[BUILD_AI LOCK] read=%d rc=%d errno=%d\n", rr, value[0], value[1]);
    return rr == (int)sizeof(value) && value[0] == -1 && (value[1] == EWOULDBLOCK || value[1] == EAGAIN) ? 0 : 22;
}

int main(void) {
    int stream = stream_test();
    int lock = lock_test();
    printf("[BUILD_AI SUPERVISOR] stream=%d lock=%d\n", stream, lock);
    return stream ? stream : lock;
}
EOF

if gcc -O2 -Wall -Wextra "$work/supervisor.c" -o "$work/supervisor" >"$work/supervisor-build.log" 2>&1 &&
        timeout 30 "$work/supervisor" >"$work/supervisor.log" 2>&1; then
    cap 0 'epoll:pipes-json-stream+flock'
else
    cap 1 'epoll:pipes-json-stream+flock' "$(tail -n 8 "$work/supervisor.log" "$work/supervisor-build.log" 2>/dev/null | tr '\n' ' ')"
fi
sed -n '1,120p' "$work/supervisor.log" 2>/dev/null || true

# 原子补丁写入模型：先写临时文件、同步、rename，再同步目录。
printf 'version=old\n' >"$work/config"
printf 'version=new\n' >"$work/config.tmp"
if sync "$work/config.tmp" 2>/dev/null || fsync "$work/config.tmp" 2>/dev/null; then :; fi
if mv "$work/config.tmp" "$work/config" && grep -qx 'version=new' "$work/config"; then
    cap 0 'atomic-patch:temp-fsync-rename'
else
    cap 1 'atomic-patch:temp-fsync-rename'
fi

echo "[BUILD_AI SUMMARY] cap_pass=$pass cap_fail=$fail"
if [ "$fail" -ne 0 ]; then
    echo '[RYOS_PROBE_RESULT] status=FAIL probe=build-ai-workflow reason=capability-failure'
    exit 1
fi
echo '[RYOS_PROBE_RESULT] status=PASS probe=build-ai-workflow meaning=measurement-complete'
