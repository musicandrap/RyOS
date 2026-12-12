#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <sys/xattr.h>
#include <unistd.h>

#define SYS_SETXATTRAT 463
#define SYS_GETXATTRAT 464
#define SYS_LISTXATTRAT 465
#define SYS_REMOVEXATTRAT 466

#ifndef AT_EMPTY_PATH
#define AT_EMPTY_PATH 0x1000
#endif
#ifndef AT_SYMLINK_NOFOLLOW
#define AT_SYMLINK_NOFOLLOW 0x100
#endif

struct xattr_args_v0 {
    uint64_t value;
    uint32_t size;
    uint32_t flags;
};

struct xattr_args_v1_test {
    struct xattr_args_v0 v0;
    uint64_t extension;
};

static int failures;

static void expect_long(const char *name, long got, long want)
{
    if (got == want) {
        printf("PASS %s\n", name);
    } else {
        printf("FAIL %s got=%ld errno=%d want=%ld\n", name, got, errno, want);
        failures++;
    }
}

static void expect_errno(const char *name, long got, int want)
{
    if (got == -1 && errno == want) {
        printf("PASS %s\n", name);
    } else {
        printf("FAIL %s got=%ld errno=%d want_errno=%d\n", name, got, errno, want);
        failures++;
    }
}

static int list_has(const char *list, size_t length, const char *wanted)
{
    size_t offset = 0;
    while (offset < length) {
        size_t item = strnlen(list + offset, length - offset);
        if (item == length - offset)
            return 0;
        if (strcmp(list + offset, wanted) == 0)
            return 1;
        offset += item + 1;
    }
    return 0;
}

int main(void)
{
    char directory[] = "/tmp/xattrat.XXXXXX";
    char absolute[256];
    char symlink_path[256];
    char value[] = "ryos-xattrat";
    char output[64] = {0};
    char names[256] = {0};
    struct xattr_args_v0 set_args = {
        .value = (uintptr_t)value,
        .size = sizeof(value) - 1,
        .flags = 0,
    };
    struct xattr_args_v0 get_args = {
        .value = (uintptr_t)output,
        .size = sizeof(output),
        .flags = 0,
    };

    if (!mkdtemp(directory)) {
        perror("mkdtemp");
        return 1;
    }
    snprintf(absolute, sizeof(absolute), "%s/file", directory);
    snprintf(symlink_path, sizeof(symlink_path), "%s/link", directory);
    int dirfd = open(directory, O_RDONLY | O_DIRECTORY);
    int fd = open(absolute, O_CREAT | O_RDWR, 0600);
    if (dirfd < 0 || fd < 0) {
        perror("open");
        return 1;
    }

    expect_long("set-relative",
                syscall(SYS_SETXATTRAT, dirfd, "file", 0, "user.ryos", &set_args,
                        sizeof(set_args)),
                0);
    expect_long("legacy-setxattr",
                setxattr(absolute, "user.legacy", value, sizeof(value) - 1, 0), 0);
    memset(output, 0, sizeof(output));
    expect_long("legacy-getxattr",
                getxattr(absolute, "user.legacy", output, sizeof(output)),
                (long)(sizeof(value) - 1));
    expect_long("legacy-removexattr", removexattr(absolute, "user.legacy"), 0);
    set_args.flags = 1;
    errno = 0;
    expect_errno("set-create-existing",
                 syscall(SYS_SETXATTRAT, dirfd, "file", 0, "user.ryos", &set_args,
                         sizeof(set_args)),
                 EEXIST);
    set_args.flags = 0;

    struct xattr_args_v0 query = {0};
    expect_long("get-size",
                syscall(SYS_GETXATTRAT, dirfd, "file", 0, "user.ryos", &query,
                        sizeof(query)),
                (long)(sizeof(value) - 1));
    expect_long("get-relative",
                syscall(SYS_GETXATTRAT, dirfd, "file", 0, "user.ryos", &get_args,
                        sizeof(get_args)),
                (long)(sizeof(value) - 1));
    if (memcmp(output, value, sizeof(value) - 1) != 0) {
        puts("FAIL get-relative-value");
        failures++;
    } else {
        puts("PASS get-relative-value");
    }

    long listed = syscall(SYS_LISTXATTRAT, dirfd, "file", 0, names, sizeof(names));
    if (listed > 0 && list_has(names, (size_t)listed, "user.ryos")) {
        puts("PASS list-relative");
    } else {
        printf("FAIL list-relative got=%ld errno=%d\n", listed, errno);
        failures++;
    }

    memset(names, 0, sizeof(names));
    listed = syscall(SYS_LISTXATTRAT, fd, "", AT_EMPTY_PATH, names, sizeof(names));
    if (listed > 0 && list_has(names, (size_t)listed, "user.ryos")) {
        puts("PASS list-empty-fd");
    } else {
        printf("FAIL list-empty-fd got=%ld errno=%d\n", listed, errno);
        failures++;
    }

    memset(output, 0, sizeof(output));
    expect_long("get-empty-fd",
                syscall(SYS_GETXATTRAT, fd, "", AT_EMPTY_PATH, "user.ryos", &get_args,
                        sizeof(get_args)),
                (long)(sizeof(value) - 1));
    expect_long("get-null-fd",
                syscall(SYS_GETXATTRAT, fd, NULL, AT_EMPTY_PATH, "user.ryos", &get_args,
                        sizeof(get_args)),
                (long)(sizeof(value) - 1));

    expect_long("absolute-ignores-dirfd",
                syscall(SYS_GETXATTRAT, -1, absolute, 0, "user.ryos", &get_args,
                        sizeof(get_args)),
                (long)(sizeof(value) - 1));

    if (symlinkat("file", dirfd, "link") != 0) {
        perror("symlinkat");
        failures++;
    } else {
        expect_long("symlink-follow",
                    syscall(SYS_GETXATTRAT, dirfd, "link", 0, "user.ryos", &get_args,
                            sizeof(get_args)),
                    (long)(sizeof(value) - 1));
        errno = 0;
        expect_errno("symlink-nofollow",
                     syscall(SYS_GETXATTRAT, dirfd, "link", AT_SYMLINK_NOFOLLOW,
                             "user.ryos", &get_args, sizeof(get_args)),
                     ENODATA);
    }
    errno = 0;
    expect_errno("relative-bad-dirfd",
                 syscall(SYS_GETXATTRAT, -1, "file", 0, "user.ryos", &get_args,
                         sizeof(get_args)),
                 EBADF);
    errno = 0;
    expect_errno("unknown-at-flag",
                 syscall(SYS_GETXATTRAT, dirfd, "file", 1, "user.ryos", &get_args,
                         sizeof(get_args)),
                 EINVAL);
    errno = 0;
    expect_errno("short-args",
                 syscall(SYS_GETXATTRAT, dirfd, "file", 0, "user.ryos", &get_args,
                         sizeof(get_args) - 1),
                 EINVAL);
    errno = 0;
    expect_errno("oversized-args",
                 syscall(SYS_GETXATTRAT, dirfd, "file", 0, "user.ryos", &get_args, 4097),
                 E2BIG);

    struct xattr_args_v1_test extended = {.v0 = set_args, .extension = 0};
    expect_long("zero-extension",
                syscall(SYS_SETXATTRAT, dirfd, "file", 0, "user.ryos", &extended,
                        sizeof(extended)),
                0);
    extended.extension = 1;
    errno = 0;
    expect_errno("nonzero-extension",
                 syscall(SYS_SETXATTRAT, dirfd, "file", 0, "user.ryos", &extended,
                         sizeof(extended)),
                 E2BIG);

    expect_long("remove-relative",
                syscall(SYS_REMOVEXATTRAT, dirfd, "file", 0, "user.ryos"), 0);
    errno = 0;
    expect_errno("get-after-remove",
                 syscall(SYS_GETXATTRAT, dirfd, "file", 0, "user.ryos", &get_args,
                         sizeof(get_args)),
                 ENODATA);

    close(fd);
    close(dirfd);
    unlink(symlink_path);
    unlink(absolute);
    rmdir(directory);
    printf("XATTRAT_SMOKE failures=%d\n", failures);
    return failures != 0;
}
