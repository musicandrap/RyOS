#define _GNU_SOURCE
#include <arpa/inet.h>
#include <errno.h>
#include <signal.h>
#include <stddef.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/un.h>
#include <unistd.h>

static int write_all(int fd, const uint8_t *buf, size_t len) {
    while (len != 0) {
        ssize_t done = write(fd, buf, len);
        if (done < 0) {
            if (errno == EINTR) continue;
            return -1;
        }
        buf += (size_t)done;
        len -= (size_t)done;
    }
    return 0;
}

static int read_all(int fd, uint8_t *buf, size_t len, int eof_ok) {
    size_t offset = 0;
    while (offset != len) {
        ssize_t got = read(fd, buf + offset, len - offset);
        if (got < 0) {
            if (errno == EINTR) continue;
            return -1;
        }
        if (got == 0) return (eof_ok && offset == 0) ? 1 : -1;
        offset += (size_t)got;
    }
    return 0;
}

static int relay_agent_protocol(int client, int upstream) {
    enum { MAX_AGENT_MESSAGE = 1024 * 1024 };
    uint8_t header[4];
    for (;;) {
        int request_header = read_all(client, header, sizeof(header), 1);
        if (request_header == 1) return 0;
        if (request_header != 0) return -1;
        uint32_t request_size;
        memcpy(&request_size, header, sizeof(request_size));
        request_size = ntohl(request_size);
        if (request_size == 0 || request_size > MAX_AGENT_MESSAGE) return -1;
        uint8_t *request = malloc(request_size);
        if (!request) return -1;
        int request_rc = read_all(client, request, request_size, 0);
        if (request_rc == 0) request_rc = write_all(upstream, header, sizeof(header));
        if (request_rc == 0) request_rc = write_all(upstream, request, request_size);
        free(request);
        if (request_rc != 0) return -1;

        if (read_all(upstream, header, sizeof(header), 0) != 0) return -1;
        uint32_t response_size;
        memcpy(&response_size, header, sizeof(response_size));
        response_size = ntohl(response_size);
        if (response_size == 0 || response_size > MAX_AGENT_MESSAGE) return -1;
        uint8_t *response = malloc(response_size);
        if (!response) return -1;
        int response_rc = read_all(upstream, response, response_size, 0);
        if (response_rc == 0) response_rc = write_all(client, header, sizeof(header));
        if (response_rc == 0) response_rc = write_all(client, response, response_size);
        free(response);
        if (response_rc != 0) return -1;
    }
}

static int connect_tcp(const char *address, uint16_t port) {
    int fd = socket(AF_INET, SOCK_STREAM, 0);
    if (fd < 0) return -1;
    struct sockaddr_in peer = {.sin_family = AF_INET, .sin_port = htons(port)};
    if (inet_pton(AF_INET, address, &peer.sin_addr) != 1 ||
        connect(fd, (struct sockaddr *)&peer, sizeof(peer)) != 0) {
        close(fd);
        return -1;
    }
    return fd;
}

int main(int argc, char **argv) {
    if (argc != 4) {
        fprintf(stderr, "usage: %s UNIX_SOCKET IPV4 PORT\n", argv[0]);
        return 2;
    }
    long port_value = strtol(argv[3], NULL, 10);
    if (port_value < 1 || port_value > 65535) return 2;
    if (strlen(argv[1]) >= sizeof(((struct sockaddr_un *)0)->sun_path)) return 2;
    signal(SIGPIPE, SIG_IGN);
    unlink(argv[1]);

    int listener = socket(AF_UNIX, SOCK_STREAM, 0);
    if (listener < 0) return 3;
    struct sockaddr_un local = {.sun_family = AF_UNIX};
    strcpy(local.sun_path, argv[1]);
    if (bind(listener, (struct sockaddr *)&local,
             offsetof(struct sockaddr_un, sun_path) + strlen(local.sun_path) + 1) != 0 ||
        listen(listener, 8) != 0) {
        perror("agent proxy listen");
        return 3;
    }
    fprintf(stderr, "SSH_AGENT_GUEST_PROXY_READY\n");
    fflush(stderr);

    for (;;) {
        int client = accept(listener, NULL, NULL);
        if (client < 0) {
            if (errno == EINTR) continue;
            return 4;
        }
        int upstream = connect_tcp(argv[2], (uint16_t)port_value);
        if (upstream < 0) {
            perror("agent proxy connect");
            close(client);
            continue;
        }
        fprintf(stderr, "SSH_AGENT_GUEST_PROXY_ACCEPT\n");
        fflush(stderr);
        int relay_rc = relay_agent_protocol(client, upstream);
        close(client);
        close(upstream);
        fprintf(stderr, "SSH_AGENT_GUEST_PROXY_CLOSE rc=%d\n", relay_rc);
        fflush(stderr);
    }
}
