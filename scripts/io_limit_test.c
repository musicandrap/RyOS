/* [5.3] cgroup IoController enforcement 验证：
 *   先不限速写 4MiB(基线 t0)，再设 io_rate_bps=256KiB/s 写 4MiB(限速 t1)。
 *   若令牌桶限流生效：t1 远大于 t0（写 syscall 后按字节走 io_throttle 睡眠）→ IO_THROTTLE_OK。
 *   若未接强制：t1≈t0（都很快）→ IO_THROTTLE_FAIL。
 *   计时用 gettimeofday(guest 时钟)，与 io_throttle 的 ksleep 同为 guest 时间，一致可比。 */
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <unistd.h>
#include <fcntl.h>
#include <sys/syscall.h>
#include <sys/time.h>

#define SYS_CGROUP_SET 5000
#define RES_IO 2
#define CHUNK 65536
#define CHUNKS 64            /* 4 MiB */

static long write_file(const char *path, char *buf) {
    int fd = open(path, O_CREAT | O_WRONLY | O_TRUNC, 0644);
    if (fd < 0) { printf("IOTEST open-fail %s\n", path); return -1; }
    struct timeval a, b;
    gettimeofday(&a, NULL);
    for (int i = 0; i < CHUNKS; i++) {
        if (write(fd, buf, CHUNK) != CHUNK) printf("IOTEST write-short@%d\n", i);
    }
    gettimeofday(&b, NULL);
    close(fd);
    return (b.tv_sec - a.tv_sec) * 1000L + (b.tv_usec - a.tv_usec) / 1000L;
}

int main(void) {
    setvbuf(stdout, NULL, _IONBF, 0);
    char *buf = malloc(CHUNK);
    memset(buf, 'x', CHUNK);

    long t0 = write_file("iotest_a.dat", buf);
    printf("IOTEST baseline(no-limit) %ld ms / %d KiB\n", t0, CHUNK * CHUNKS / 1024);

    long rate = 256 * 1024; /* 256 KiB/s */
    long r = syscall(SYS_CGROUP_SET, RES_IO, rate);
    printf("IOTEST set io_rate_bps=%ld ret=%ld\n", rate, r);

    long t1 = write_file("iotest_b.dat", buf);
    printf("IOTEST throttled %ld ms / %d KiB\n", t1, CHUNK * CHUNKS / 1024);

    if (t1 > t0 + 1500 && t1 > 2000)
        printf("IO_THROTTLE_OK t1=%ld t0=%ld\n", t1, t0);
    else
        printf("IO_THROTTLE_FAIL t1=%ld t0=%ld LIMIT_NOT_ENFORCED\n", t1, t0);
    return 0;
}
