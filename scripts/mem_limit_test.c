/* [5.5] cgroup MemController enforcement 验证：
 *   设 mem_max_pages=LIMIT，然后逐页写触发缺页（owned 私有页计费）。
 *   若强制生效：触到约 LIMIT 页后下一次写缺页被拒 → SIGSEGV 杀进程，绝不打印 ALL_TOUCHED。
 *   若未强制：一路触满 TRY 页并打印 ALL_TOUCHED（说明限额是空壳）。
 *   shell 在本进程被杀后继续，故由外层脚本的 DONE 标记判定"被杀而非挂死"。 */
#include <stdio.h>
#include <stdlib.h>
#include <unistd.h>
#include <sys/syscall.h>

#define SYS_CGROUP_SET 5000
#define RES_MEM 1
#define PAGE 4096

int main(void) {
    setvbuf(stdout, NULL, _IONBF, 0); /* 不缓冲：被杀前输出可见 */
    long limit = 512;                 /* 512 页 = 2 MiB 上限 */
    long r = syscall(SYS_CGROUP_SET, RES_MEM, limit);
    printf("MEMTEST set mem_max_pages=%ld ret=%ld\n", limit, r);

    long tries = 4096;                /* 试图触 16 MiB，远超上限 */
    volatile char *p = (volatile char *)malloc((size_t)tries * PAGE);
    if (!p) { printf("MEMTEST malloc-null\n"); return 2; }

    for (long i = 0; i < tries; i++) {
        p[(size_t)i * PAGE] = (char)i;          /* 写 → 缺页 → 计费 */
        if ((i & 63) == 0) printf("MEMTEST touched %ld\n", i);
    }
    printf("MEMTEST_ALL_TOUCHED %ld (LIMIT_NOT_ENFORCED)\n", tries);
    return 0;
}
