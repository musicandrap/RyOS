// 高压 fork+COW+并发 风暴：最大化"fork 复制大地址空间 + 多核并发 COW + 跨核 TLB shootdown"撞车概率，
// 用于逼出 iozone-t/lmbench 暴露的那个紧时序竞态(Heisenbug)。
// 用法: forkstorm [N并发子进程=16] [ROUNDS轮数=80] [MB地址空间=8]
#include <stdio.h>
#include <stdlib.h>
#include <unistd.h>
#include <sys/wait.h>
#include <sys/mman.h>
#include <string.h>

int main(int argc, char **argv) {
    int N      = argc > 1 ? atoi(argv[1]) : 16;
    int ROUNDS = argc > 2 ? atoi(argv[2]) : 80;
    size_t MB  = argc > 3 ? (size_t)atoi(argv[3]) : 8;
    size_t SZ  = MB * 1024 * 1024;

    // 撑大地址空间：多段 mmap，制造很多 VMA 区域 + 大量已映射页(fork 时全部走 COW)。
    char *buf = mmap(0, SZ, PROT_READ | PROT_WRITE, MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    if (buf == MAP_FAILED) { printf("mmap fail\n"); return 1; }
    memset(buf, 1, SZ); // 触碰全部页 → fork 时全部 COW

    for (int r = 0; r < ROUNDS; r++) {
        pid_t pids[256];
        for (int i = 0; i < N; i++) {
            pid_t p = fork();
            if (p == 0) {
                // 子进程：并发写整片内存触发 COW（与父进程的下一次 fork 复制并发撞车）
                for (size_t o = 0; o < SZ; o += 4096) buf[o]++;
                _exit(0);
            } else if (p < 0) {
                // fork 失败（EAGAIN 等）→ 等一个再试
                if (i > 0) { waitpid(pids[i - 1], 0, 0); }
                i--;
                continue;
            }
            pids[i] = p;
        }
        for (int i = 0; i < N; i++) waitpid(pids[i], 0, 0);
        printf("FORKSTORM round %d done\n", r);
    }
    printf("FORKSTORM_DONE\n");
    return 0;
}
