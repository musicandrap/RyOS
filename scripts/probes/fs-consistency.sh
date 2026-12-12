#!/bin/sh

# 文件一致性与零拷贝组合基线。PASS 表示测量完成，CAP_* 表示能力结论。
set -u
work=/tmp/ryos-fs-consistency
rm -rf "$work"
mkdir -p "$work"

cat >"$work/fs-consistency.c" <<'EOF'
#define _GNU_SOURCE
#include <sys/sendfile.h>
#include <sys/stat.h>
#include <sys/types.h>
#include <sys/wait.h>
#include <errno.h>
#include <fcntl.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>

static int passes, failures;
static void result(const char *name, int ok, const char *detail) {
    printf("[FS %s] %s%s%s\n", ok ? "CAP_PASS" : "CAP_FAIL", name,
           detail ? " " : "", detail ? detail : "");
    ok ? passes++ : failures++;
}

static int write_all(int fd, const void *data, size_t len) {
    const char *p = data;
    while (len) {
        ssize_t n = write(fd, p, len);
        if (n < 0 && errno == EINTR) continue;
        if (n <= 0) return -1;
        p += n; len -= (size_t)n;
    }
    return 0;
}

static int file_equals(const char *path, const char *expected, size_t len) {
    int fd = open(path, O_RDONLY);
    if (fd < 0) return 0;
    char *buf = calloc(1, len + 1);
    ssize_t n = read(fd, buf, len + 1);
    int ok = n == (ssize_t)len && memcmp(buf, expected, len) == 0;
    free(buf); close(fd); return ok;
}

static void test_sendfile(void) {
    const char payload[] = "0123456789abcdefghijklmnopqrstuvwxyz";
    int in = open("source", O_CREAT | O_TRUNC | O_RDWR, 0644);
    int out = open("sendfile.out", O_CREAT | O_TRUNC | O_RDWR, 0644);
    off_t off = 5;
    int ok = in >= 0 && out >= 0 && write_all(in, payload, sizeof(payload) - 1) == 0;
    ssize_t n = ok ? sendfile(out, in, &off, 12) : -1;
    close(in); close(out);
    ok = ok && n == 12 && off == 17 && file_equals("sendfile.out", payload + 5, 12);
    char detail[96]; snprintf(detail, sizeof(detail), "n=%zd offset=%lld errno=%d", n, (long long)off, errno);
    result("sendfile:explicit-offset", ok, detail);
}

static void test_copy_file_range(void) {
    const char payload[] = "ABCDEFGHIJKLMNOPQRSTUVWXYZ";
    int in = open("source2", O_CREAT | O_TRUNC | O_RDWR, 0644);
    int out = open("copy.out", O_CREAT | O_TRUNC | O_RDWR, 0644);
    off_t inoff = 3, outoff = 2;
    int ok = in >= 0 && out >= 0 && write_all(in, payload, sizeof(payload) - 1) == 0;
    ssize_t n = ok ? copy_file_range(in, &inoff, out, &outoff, 10, 0) : -1;
    char expected[12]; memset(expected, 0, sizeof(expected)); memcpy(expected + 2, payload + 3, 10);
    close(in); close(out);
    ok = ok && n == 10 && inoff == 13 && outoff == 12 && file_equals("copy.out", expected, sizeof(expected));
    char detail[128]; snprintf(detail, sizeof(detail), "n=%zd inoff=%lld outoff=%lld errno=%d", n, (long long)inoff, (long long)outoff, errno);
    result("copy_file_range:dual-offset", ok, detail);
}

static void test_splice(void) {
    const char payload[] = "RYOS_SPLICE_BOUNDARY";
    int src = open("splice.src", O_CREAT | O_TRUNC | O_RDWR, 0644);
    int dst = open("splice.dst", O_CREAT | O_TRUNC | O_RDWR, 0644);
    int p[2] = {-1, -1};
    int ok = src >= 0 && dst >= 0 && pipe(p) == 0 && write_all(src, payload, sizeof(payload) - 1) == 0;
    lseek(src, 0, SEEK_SET);
    ssize_t a = ok ? splice(src, NULL, p[1], NULL, sizeof(payload) - 1, 0) : -1;
    ssize_t b = a > 0 ? splice(p[0], NULL, dst, NULL, (size_t)a, 0) : -1;
    if (src >= 0) close(src); if (dst >= 0) close(dst);
    if (p[0] >= 0) close(p[0]); if (p[1] >= 0) close(p[1]);
    ok = ok && a == (ssize_t)(sizeof(payload) - 1) && b == a && file_equals("splice.dst", payload, sizeof(payload) - 1);
    char detail[96]; snprintf(detail, sizeof(detail), "in=%zd out=%zd errno=%d", a, b, errno);
    result("splice:file-pipe-file", ok, detail);
}

static void test_truncate_cache(void) {
    int fd = open("truncate.file", O_CREAT | O_TRUNC | O_RDWR, 0644);
    char page[8192]; memset(page, 'A', sizeof(page));
    int ok = fd >= 0 && write_all(fd, page, sizeof(page)) == 0 && fsync(fd) == 0 && ftruncate(fd, 1234) == 0;
    struct stat st; memset(&st, 0, sizeof(st));
    ok = ok && fstat(fd, &st) == 0 && st.st_size == 1234;
    char tail = 1;
    ssize_t n = pread(fd, &tail, 1, 1234);
    close(fd);
    char detail[96]; snprintf(detail, sizeof(detail), "size=%lld eof-read=%zd", (long long)st.st_size, n);
    result("truncate:page-cache-eof", ok && n == 0, detail);
}

static void test_atomic_rename(void) {
    const char olddata[] = "OLD-CONTENT-0000000000000000";
    const char newdata[] = "NEW-CONTENT-1111111111111111";
    int fd = open("atomic.current", O_CREAT | O_TRUNC | O_WRONLY, 0644);
    write_all(fd, olddata, sizeof(olddata) - 1); fsync(fd); close(fd);
    pid_t reader = fork();
    if (reader == 0) {
        char buf[64];
        for (int i = 0; i < 2000; i++) {
            int rfd = open("atomic.current", O_RDONLY);
            if (rfd < 0) _exit(2);
            ssize_t n = read(rfd, buf, sizeof(buf)); close(rfd);
            if (!((n == (ssize_t)(sizeof(olddata) - 1) && !memcmp(buf, olddata, sizeof(olddata) - 1)) ||
                  (n == (ssize_t)(sizeof(newdata) - 1) && !memcmp(buf, newdata, sizeof(newdata) - 1)))) _exit(3);
        }
        _exit(0);
    }
    int ok = reader > 0;
    for (int i = 0; ok && i < 200; i++) {
        fd = open("atomic.next", O_CREAT | O_TRUNC | O_WRONLY, 0644);
        ok = fd >= 0 && write_all(fd, (i & 1) ? olddata : newdata, sizeof(olddata) - 1) == 0 && fsync(fd) == 0;
        if (fd >= 0) close(fd);
        if (ok) ok = rename("atomic.next", "atomic.current") == 0;
    }
    int status = 0;
    ok = ok && waitpid(reader, &status, 0) == reader && WIFEXITED(status) && WEXITSTATUS(status) == 0;
    result("rename:atomic-reader", ok, ok ? NULL : "reader observed torn/missing file");
}

static void test_concurrent_pwrite(void) {
    int fd = open("parallel.file", O_CREAT | O_TRUNC | O_RDWR, 0644);
    int ok = fd >= 0 && ftruncate(fd, 8 * 4096) == 0;
    pid_t children[8]; memset(children, 0, sizeof(children));
    for (int i = 0; ok && i < 8; i++) {
        children[i] = fork();
        if (children[i] == 0) {
            char block[4096]; memset(block, 'A' + i, sizeof(block));
            _exit(pwrite(fd, block, sizeof(block), (off_t)i * sizeof(block)) == sizeof(block) ? 0 : 1);
        }
        if (children[i] < 0) ok = 0;
    }
    for (int i = 0; i < 8; i++) {
        int status = 0;
        if (children[i] > 0 && (waitpid(children[i], &status, 0) != children[i] || !WIFEXITED(status) || WEXITSTATUS(status))) ok = 0;
    }
    for (int i = 0; ok && i < 8; i++) {
        char block[4096];
        if (pread(fd, block, sizeof(block), (off_t)i * sizeof(block)) != sizeof(block)) { ok = 0; break; }
        for (size_t j = 0; j < sizeof(block); j++) if (block[j] != 'A' + i) { ok = 0; break; }
    }
    if (fd >= 0) { fdatasync(fd); close(fd); }
    result("concurrent:pwrite-disjoint-pages", ok, ok ? NULL : "content mismatch");
}

int main(void) {
    if (chdir("/tmp/ryos-fs-consistency") != 0) return 2;
    test_sendfile();
    test_copy_file_range();
    test_splice();
    test_truncate_cache();
    test_atomic_rename();
    test_concurrent_pwrite();
    printf("[FS SUMMARY] cap_pass=%d cap_fail=%d\n", passes, failures);
    return failures == 0 ? 0 : 1;
}
EOF

if ! command -v gcc >/dev/null 2>&1; then
    echo '[FS PROBE_ERROR] gcc missing'
    exit 2
fi
if ! gcc -O2 -Wall -Wextra "$work/fs-consistency.c" -o "$work/fs-consistency" >"$work/build.log" 2>&1; then
    echo '[FS PROBE_ERROR] compile failed'
    sed -n '1,160p' "$work/build.log"
    exit 2
fi
timeout 45 "$work/fs-consistency"
rc=$?
if [ "$rc" -ne 0 ]; then
    echo "[RYOS_PROBE_RESULT] status=FAIL probe=fs-consistency rc=$rc"
    exit "$rc"
fi
echo '[RYOS_PROBE_RESULT] status=PASS probe=fs-consistency meaning=measurement-complete'
