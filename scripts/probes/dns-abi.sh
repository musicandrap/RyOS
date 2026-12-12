#!/bin/sh

# 分离 libc getaddrinfo 所依赖的 UDP ABI：recvfrom、recvmsg 与最终解析器。
set -u

cat >/tmp/dns-abi.c <<'EOF'
#define _GNU_SOURCE
#include <arpa/inet.h>
#include <errno.h>
#include <netdb.h>
#include <poll.h>
#include <stdio.h>
#include <string.h>
#include <sys/socket.h>
#include <unistd.h>

static const unsigned char query[] = {
    0x12,0x34, 0x01,0x00, 0x00,0x01, 0x00,0x00, 0x00,0x00, 0x00,0x00,
    0x04,'r','y','o','s', 0x04,'t','e','s','t', 0x00,
    0x00,0x01, 0x00,0x01
};

static int open_and_send(void) {
    int fd = socket(AF_INET, SOCK_DGRAM, 0);
    if (fd < 0) {
        perror("socket");
        return -1;
    }
    struct sockaddr_in dst;
    memset(&dst, 0, sizeof(dst));
    dst.sin_family = AF_INET;
    dst.sin_port = htons(53);
    inet_pton(AF_INET, "10.0.2.2", &dst.sin_addr);
    ssize_t n = sendto(fd, query, sizeof(query), 0,
                       (struct sockaddr *)&dst, sizeof(dst));
    printf("sendto fd=%d rc=%zd errno=%d\n", fd, n, errno);
    if (n != (ssize_t)sizeof(query)) {
        close(fd);
        return -1;
    }
    struct pollfd pfd = { .fd = fd, .events = POLLIN };
    int ready = poll(&pfd, 1, 5000);
    printf("poll fd=%d rc=%d revents=0x%x errno=%d\n", fd, ready, pfd.revents, errno);
    if (ready <= 0) {
        close(fd);
        return -1;
    }
    return fd;
}

static int test_recvfrom(void) {
    int fd = open_and_send();
    if (fd < 0) return 1;
    unsigned char data[512];
    struct sockaddr_in src;
    socklen_t src_len = sizeof(src);
    errno = 0;
    ssize_t n = recvfrom(fd, data, sizeof(data), 0,
                         (struct sockaddr *)&src, &src_len);
    printf("recvfrom rc=%zd errno=%d src_len=%u id=%02x%02x\n",
           n, errno, (unsigned)src_len, data[0], data[1]);
    close(fd);
    return n > 0 ? 0 : 1;
}

static int test_recvmsg(void) {
    int fd = open_and_send();
    if (fd < 0) return 1;
    unsigned char data[512];
    struct sockaddr_in src;
    struct iovec iov = { .iov_base = data, .iov_len = sizeof(data) };
    struct msghdr msg;
    memset(&msg, 0, sizeof(msg));
    msg.msg_name = &src;
    msg.msg_namelen = sizeof(src);
    msg.msg_iov = &iov;
    msg.msg_iovlen = 1;
    errno = 0;
    ssize_t n = recvmsg(fd, &msg, 0);
    printf("recvmsg rc=%zd errno=%d name_len=%u flags=0x%x id=%02x%02x\n",
           n, errno, (unsigned)msg.msg_namelen, msg.msg_flags, data[0], data[1]);
    close(fd);
    return n > 0 ? 0 : 1;
}

static int test_getaddrinfo(void) {
    struct addrinfo hints;
    struct addrinfo *result = NULL;
    memset(&hints, 0, sizeof(hints));
    hints.ai_family = AF_INET;
    hints.ai_socktype = SOCK_STREAM;
    int rc = getaddrinfo("ryos.test", "80", &hints, &result);
    printf("getaddrinfo rc=%d text=%s result=%p\n",
           rc, gai_strerror(rc), (void *)result);
    if (result) freeaddrinfo(result);
    return rc == 0 ? 0 : 1;
}

int main(void) {
    int failed = 0;
    failed += test_recvfrom();
    failed += test_recvmsg();
    failed += test_getaddrinfo();
    printf("dns-abi failed=%d\n", failed);
    return failed == 0 ? 0 : 1;
}
EOF

printf 'nameserver 10.0.2.2\noptions timeout:2 attempts:1\n' > /etc/resolv.conf
if ! gcc -O2 -Wall -Wextra -o /tmp/dns-abi /tmp/dns-abi.c; then
    echo "[RYOS_PROBE_RESULT] status=FAIL probe=dns-abi stage=compile"
    exit 1
fi

timeout 30 /tmp/dns-abi
test_rc=$?

(
    printf 'HTTP/1.0 200 OK\r\nContent-Length: 23\r\nConnection: close\r\n\r\nRYOS_HOSTFWD_INBOUND_OK\n' |
        nc -l -p 5555 > /tmp/nc-inbound-request
) >/tmp/nc-inbound.log 2>&1 &
inbound_pid=$!
sleep 5
kill "$inbound_pid" 2>/dev/null || true

if [ "$test_rc" -eq 0 ]; then
    echo "[RYOS_PROBE_RESULT] status=PASS probe=dns-abi"
    exit 0
fi
echo "[RYOS_PROBE_RESULT] status=FAIL probe=dns-abi rc=$test_rc"
exit 1
