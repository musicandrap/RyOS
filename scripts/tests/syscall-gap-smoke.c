#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <linux/capability.h>
#include <linux/membarrier.h>
#include <linux/seccomp.h>
#include <linux/sem.h>
#include <poll.h>
#include <sched.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/resource.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/types.h>
#include <sys/uio.h>
#include <sys/wait.h>
#include <unistd.h>

#ifndef SYS_openat2
#define SYS_openat2 437
#endif
#ifndef SYS_membarrier
#define SYS_membarrier 283
#endif
#ifndef SYS_execveat
#define SYS_execveat 281
#endif
#ifndef SYS_seccomp
#define SYS_seccomp 277
#endif
#ifndef SYS_get_mempolicy
#define SYS_get_mempolicy 236
#endif
#ifndef SYS_recvmmsg
#define SYS_recvmmsg 243
#endif
#ifndef SYS_syncfs
#define SYS_syncfs 267
#endif
#ifndef SYS_sync_file_range
#define SYS_sync_file_range 84
#endif
#ifndef SYS_tee
#define SYS_tee 77
#endif
#ifndef SYS_semget
#define SYS_semget 190
#define SYS_semctl 191
#define SYS_semtimedop 192
#define SYS_semop 193
#endif
#ifndef SYS_setfsuid
#define SYS_setfsuid 151
#define SYS_setfsgid 152
#endif
#ifndef SYS_ioprio_set
#define SYS_ioprio_set 30
#define SYS_ioprio_get 31
#endif
#ifndef SYS_personality
#define SYS_personality 92
#endif

#ifndef AT_EMPTY_PATH
#define AT_EMPTY_PATH 0x1000
#endif
#ifndef O_PATH
#define O_PATH 010000000
#endif
#ifndef IPC_CREAT
#define IPC_CREAT 01000
#endif
#ifndef IPC_RMID
#define IPC_RMID 0
#endif
#ifndef GETVAL
#define GETVAL 12
#endif
#ifndef SETVAL
#define SETVAL 16
#endif
#ifndef SEM_UNDO
#define SEM_UNDO 0x1000
#endif

struct open_how_local {
    uint64_t flags;
    uint64_t mode;
    uint64_t resolve;
};

static int failures;

static void check(int ok, const char *name)
{
    if (ok) {
        printf("[PASS] %s\n", name);
    } else {
        printf("[FAIL] %s errno=%d (%s)\n", name, errno, strerror(errno));
        failures++;
    }
}

static void test_credentials_and_limits(void)
{
    long old_fsuid = syscall(SYS_setfsuid, 123);
    long changed_fsuid = syscall(SYS_setfsuid, 0);
    check(old_fsuid >= 0 && changed_fsuid == 123, "setfsuid state and return value");

    long old_fsgid = syscall(SYS_setfsgid, 123);
    long changed_fsgid = syscall(SYS_setfsgid, 0);
    check(old_fsgid >= 0 && changed_fsgid == 123, "setfsgid state and return value");

    struct rlimit before, limited, after;
    int ok = syscall(SYS_prlimit64, 0, RLIMIT_NOFILE, NULL, &before) == 0;
    limited = before;
    if (limited.rlim_cur > 64)
        limited.rlim_cur = 64;
    ok = ok && syscall(SYS_prlimit64, 0, RLIMIT_NOFILE, &limited, &after) == 0;
    ok = ok && after.rlim_cur == before.rlim_cur;
    ok = ok && syscall(SYS_prlimit64, 0, RLIMIT_NOFILE, &before, NULL) == 0;
    check(ok, "prlimit64 caller pointers and old/new limits");

    struct __user_cap_header_struct header = {
        .version = _LINUX_CAPABILITY_VERSION_3,
        .pid = 0,
    };
    struct __user_cap_data_struct data[2];
    memset(data, 0, sizeof(data));
    check(syscall(SYS_capget, &header, data) == 0, "capget version 3");

    check(syscall(SYS_personality, 0xffffffffUL) >= 0, "personality query");
    long ioprio = syscall(SYS_ioprio_get, 1, 0);
    check(ioprio >= 0 && syscall(SYS_ioprio_set, 1, 0, ioprio) == 0,
          "ioprio get/set current process");
}

static void test_memory_and_barrier(void)
{
    int mode = -1;
    unsigned long nodes = ~0UL;
    check(syscall(SYS_get_mempolicy, &mode, &nodes,
                  sizeof(nodes) * 8, NULL, 0) == 0 && mode == 0 && nodes == 0,
          "get_mempolicy UMA default");

    long supported = syscall(SYS_membarrier, MEMBARRIER_CMD_QUERY, 0, 0);
    int ok = supported >= 0;
    if (ok && (supported & MEMBARRIER_CMD_REGISTER_PRIVATE_EXPEDITED)) {
        ok = syscall(SYS_membarrier,
                     MEMBARRIER_CMD_REGISTER_PRIVATE_EXPEDITED, 0, 0) == 0;
        ok = ok && syscall(SYS_membarrier,
                           MEMBARRIER_CMD_PRIVATE_EXPEDITED, 0, 0) == 0;
    }
    check(ok, "membarrier query/register/private expedited");
}

static void test_file_and_pipe(void)
{
    struct open_how_local how = { .flags = O_RDONLY };
    int fd = syscall(SYS_openat2, AT_FDCWD, "/etc/passwd", &how, sizeof(how));
    check(fd >= 0, "openat2 resolve=0 subset");
    if (fd >= 0) {
        check(syscall(SYS_syncfs, fd) == 0, "syncfs");
        close(fd);
    }

    fd = open("/tmp/ryos-syscall-gap", O_CREAT | O_TRUNC | O_RDWR, 0600);
    int ok = fd >= 0 && write(fd, "abcdef", 6) == 6;
    ok = ok && syscall(SYS_sync_file_range, fd, 0, 6, 0) == 0;
    check(ok, "sync_file_range");
    if (fd >= 0) close(fd);
    unlink("/tmp/ryos-syscall-gap");

    int a[2], b[2];
    ok = pipe(a) == 0 && pipe(b) == 0 && write(a[1], "tee", 3) == 3;
    if (ok)
        ok = syscall(SYS_tee, a[0], b[1], 3, 0) == 3;
    char left[4] = {0}, right[4] = {0};
    if (ok)
        ok = read(a[0], left, 3) == 3 && read(b[0], right, 3) == 3;
    check(ok && !strcmp(left, "tee") && !strcmp(right, "tee"),
          "tee duplicates without consuming input");
    if (ok || errno != EMFILE) {
        close(a[0]); close(a[1]); close(b[0]); close(b[1]);
    }
}

static void test_recvmmsg(void)
{
    int sockets[2];
    int ok = socketpair(AF_UNIX, SOCK_DGRAM, 0, sockets) == 0;
    if (!ok) {
        check(0, "recvmmsg MSG_WAITFORONE");
        return;
    }
    ok = send(sockets[0], "one", 3, 0) == 3;
    char buffers[2][8] = {{0}};
    struct iovec iov[2];
    struct mmsghdr messages[2];
    memset(messages, 0, sizeof(messages));
    for (int i = 0; i < 2; i++) {
        iov[i].iov_base = buffers[i];
        iov[i].iov_len = sizeof(buffers[i]);
        messages[i].msg_hdr.msg_iov = &iov[i];
        messages[i].msg_hdr.msg_iovlen = 1;
    }
    if (ok)
        ok = syscall(SYS_recvmmsg, sockets[1], messages, 2,
                     MSG_WAITFORONE, NULL) == 1;
    check(ok && messages[0].msg_len == 3,
          "recvmmsg MSG_WAITFORONE");
    close(sockets[0]); close(sockets[1]);
}

static void test_sysv_sem(void)
{
    int semid = syscall(SYS_semget, 0, 1, IPC_CREAT | 0600);
    int ok = semid >= 0;
    if (ok)
        ok = syscall(SYS_semctl, semid, 0, SETVAL, 2UL) == 0;
    struct sembuf down = { .sem_num = 0, .sem_op = -1, .sem_flg = SEM_UNDO };
    if (ok)
        ok = syscall(SYS_semop, semid, &down, 1) == 0;
    if (ok)
        ok = syscall(SYS_semctl, semid, 0, GETVAL, 0UL) == 1;
    check(ok, "SysV semaphore set/atomic operation/get");
    if (semid >= 0)
        syscall(SYS_semctl, semid, 0, IPC_RMID, 0UL);
}

static void test_execveat(void)
{
    pid_t child = fork();
    if (child == 0) {
        char *argv[] = { "true", NULL };
        char *envp[] = { "PATH=/bin:/usr/bin", NULL };
        syscall(SYS_execveat, AT_FDCWD, "/bin/true", argv, envp, 0);
        _exit(111);
    }
    int status = 0;
    int ok = child > 0 && waitpid(child, &status, 0) == child;
    check(ok && WIFEXITED(status) && WEXITSTATUS(status) == 0,
          "execveat pathname execution");
}

static void test_seccomp_strict(void)
{
    pid_t child = fork();
    if (child == 0) {
        if (syscall(SYS_seccomp, SECCOMP_SET_MODE_STRICT, 0, NULL) != 0)
            _exit(110);
        const char marker[] = "[SECCOMP] strict write allowed\n";
        syscall(SYS_write, STDOUT_FILENO, marker, sizeof(marker) - 1);
        syscall(SYS_exit_group, 0);
        for (;;) {}
    }
    int status = 0;
    int ok = child > 0 && waitpid(child, &status, 0) == child;
    check(ok && WIFEXITED(status) && WEXITSTATUS(status) == 0,
          "seccomp strict allowlist");
}

int main(void)
{
    test_credentials_and_limits();
    test_memory_and_barrier();
    test_file_and_pipe();
    test_recvmmsg();
    test_sysv_sem();
    test_execveat();
    test_seccomp_strict();
    printf("[SUMMARY] failures=%d\n", failures);
    return failures ? 1 : 0;
}
