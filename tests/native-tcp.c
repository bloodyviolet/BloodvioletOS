#include <arpa/inet.h>
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <netdb.h>
#include <netinet/tcp.h>
#include <stdio.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/syscall.h>
#include <unistd.h>

static struct sockaddr_in address(int port) {
    return (struct sockaddr_in){
        .sin_family = AF_INET,
        .sin_port = htons(port),
        .sin_addr.s_addr = htonl(0x0a000202)
    };
}

static int ready(int fd, short events) {
    struct pollfd slot = {.fd = fd, .events = events};
    return poll(&slot, 1, 1000) == 1 ? slot.revents : 0;
}

static int response_matches(int fd) {
    char text[1024];
    size_t used = 0;
    for (;;) {
        ssize_t count = recv(fd, text + used, sizeof(text) - used - 1, 0);
        if (count < 0) return 0;
        if (count == 0) break;
        used += (size_t)count;
        if (used == sizeof(text) - 1) return 0;
    }
    text[used] = 0;
    return strstr(text, "200 OK") != NULL && strstr(text, "Span native TCP and HTTP test response.") != NULL;
}

static int option(int fd, int level, int name, int expected) {
    int result = -1;
    socklen_t size = sizeof(result);
    return !getsockopt(fd, level, name, &result, &size) &&
           size == sizeof(result) && result == expected;
}

static int datagram(void) {
    int fd = socket(AF_INET, SOCK_DGRAM | SOCK_CLOEXEC, IPPROTO_UDP);
    if (fd < 0) return 39;
    struct sockaddr_in local = {.sin_family = AF_INET}, peer = address(53);
    socklen_t length = sizeof(local);
    if (bind(fd, (struct sockaddr *)&local, sizeof(local)) ||
        getsockname(fd, (struct sockaddr *)&local, &length) ||
        length != sizeof(local) || local.sin_family != AF_INET || !local.sin_port) return 40;
    if (sendto(fd, "span-udp", 8, 0, (const struct sockaddr *)&peer, sizeof(peer)) != 8) return 41;
    if (!(ready(fd, POLLIN) & POLLIN)) return 42;
    struct sockaddr_in source = {0};
    length = sizeof(source);
    char reply[8];
    if (recvfrom(fd, reply, 1, MSG_PEEK | MSG_TRUNC, (struct sockaddr *)&source, &length) != 8 ||
        length != sizeof(source) || source.sin_family != AF_INET || source.sin_port != peer.sin_port ||
        source.sin_addr.s_addr != peer.sin_addr.s_addr || reply[0] != 's') return 43;
    if (recv(fd, reply, sizeof(reply), 0) != 8 || memcmp(reply, "span-udp", 8)) return 44;
    if (recv(fd, reply, sizeof(reply), MSG_DONTWAIT) >= 0 || errno != EAGAIN) return 45;
    if (connect(fd, (struct sockaddr *)&peer, sizeof(peer)) ||
        send(fd, "span-udp", 8, 0) != 8 ||
        recv(fd, reply, sizeof(reply), 0) != 8 ||
        memcmp(reply, "span-udp", 8) || close(fd)) return 46;
    puts("Native UDP verified unconnected and connected I/O");
    return 0;
}

static int datagram_error(void) {
    int fd = socket(AF_INET, SOCK_DGRAM | SOCK_NONBLOCK, 0);
    struct sockaddr_in peer = address(CLOSED_PORT);
    int enabled = 1;
    socklen_t length = sizeof(enabled);
    if (fd < 0 || setsockopt(fd, IPPROTO_IP, IP_RECVERR, &enabled, length)) return 47;
    enabled = 0;
    if (getsockopt(fd, IPPROTO_IP, IP_RECVERR, &enabled, &length) ||
        length != sizeof(enabled) || enabled != 1) return 48;
    if (connect(fd, (struct sockaddr *)&peer, sizeof(peer)) || send(fd, "x", 1, 0) != 1 ||
        !(ready(fd, POLLIN) & POLLERR)) return 49;
    if (getsockopt(fd, SOL_SOCKET, SO_ERROR, &enabled, &length) || enabled != ECONNREFUSED ||
        getsockopt(fd, SOL_SOCKET, SO_ERROR, &enabled, &length) || enabled || close(fd)) return 50;
    puts("Native UDP reported ICMP port unreachable");
    return 0;
}

static int resolve_host(const char *host) {
    const struct addrinfo hints = {.ai_family = AF_INET, .ai_socktype = SOCK_STREAM};
    struct addrinfo *result = NULL;
    int error = getaddrinfo(host, NULL, &hints, &result);
    if (error) {
        printf("getaddrinfo failed: %s (%d)\n", gai_strerror(error), errno);
        return 37;
    }
    const struct sockaddr_in *peer = (const struct sockaddr_in *)result->ai_addr;
    int valid = peer->sin_family == AF_INET && peer->sin_addr.s_addr == address(TEST_PORT).sin_addr.s_addr;
    freeaddrinfo(result);
    if (!valid) return 38;
    puts("Native glibc resolved the DNS fixture");
    return 0;
}

int main(int argc, char **argv) {
    if (argc == 2) {
        int error = datagram();
        if (!error) error = datagram_error();
        return error ? error : resolve_host(argv[1]);
    }
    struct sockaddr_in remote = address(TEST_PORT);
    int first = socket(AF_INET, SOCK_STREAM | SOCK_NONBLOCK | SOCK_CLOEXEC, 0);
    int second = socket(AF_INET, SOCK_STREAM, IPPROTO_TCP);
    if (first < 0 || second < 0 || first == second) return 10;
    if (fcntl(first, F_GETFD) != FD_CLOEXEC || (fcntl(first, F_GETFL) & O_NONBLOCK) == 0) return 11;
    if (connect(first, (struct sockaddr *)&remote, sizeof(remote)) != -1 || errno != EINPROGRESS) return 12;
    if (!(ready(first, POLLOUT) & POLLOUT)) return 13;
    int enabled = 1, idle = 45, interval = 10, probes = 5;
    if (setsockopt(first, IPPROTO_TCP, TCP_NODELAY, &enabled, sizeof(enabled)) ||
        setsockopt(first, IPPROTO_TCP, TCP_KEEPIDLE, &idle, sizeof(idle)) ||
        setsockopt(first, IPPROTO_TCP, TCP_KEEPINTVL, &interval, sizeof(interval)) ||
        setsockopt(first, IPPROTO_TCP, TCP_KEEPCNT, &probes, sizeof(probes)) ||
        setsockopt(first, SOL_SOCKET, SO_KEEPALIVE, &enabled, sizeof(enabled)) ||
        !option(first, IPPROTO_TCP, TCP_NODELAY, 1) ||
        !option(first, IPPROTO_TCP, TCP_KEEPIDLE, 45) ||
        !option(first, IPPROTO_TCP, TCP_KEEPINTVL, 10) ||
        !option(first, IPPROTO_TCP, TCP_KEEPCNT, 5) ||
        !option(first, SOL_SOCKET, SO_KEEPALIVE, 1)) return 51;
    int pending = -1;
    socklen_t length = sizeof(pending);
    if (getsockopt(first, SOL_SOCKET, SO_ERROR, &pending, &length) || pending != 0) return 14;
    int alias = dup(first);
    if (alias < 0 || fcntl(alias, F_GETFD)) return 34;
    if (fcntl(alias, F_SETFL, 0)) return 15;
    if (fcntl(first, F_GETFL) & O_NONBLOCK) return 35;
    if (close(first) || fcntl(first, F_GETFD) != -1 || errno != EBADF) return 36;
    first = alias;
    if (connect(second, (struct sockaddr *)&remote, sizeof(remote))) return 16;
    struct sockaddr_in endpoint = {0};
    length = sizeof(endpoint);
    if (getpeername(second, (struct sockaddr *)&endpoint, &length) ||
        length != sizeof(endpoint) || endpoint.sin_family != AF_INET ||
        endpoint.sin_addr.s_addr != remote.sin_addr.s_addr || endpoint.sin_port != remote.sin_port ||
        getsockname(second, (struct sockaddr *)&endpoint, &length) ||
        length != sizeof(endpoint) || endpoint.sin_family != AF_INET ||
        endpoint.sin_addr.s_addr != htonl(0x0a00020f) || !endpoint.sin_port) return 52;
    struct stat status;
    if (fstat(second, &status) || !S_ISSOCK(status.st_mode)) return 17;

    struct pollfd immediate[] = {{.fd = first, .events = POLLIN}, {.fd = -1, .events = POLLIN}};
    if (poll(immediate, 2, 0) != 0) return 18;
    if (poll(immediate, 2, 30) != 0) return 19;
    immediate[1].fd = 100;
    if (poll(immediate, 2, 0) != 1 || immediate[1].revents != POLLNVAL) return 20;

    const char request[] = "GET /native-http HTTP/1.0\r\nHost: span-app\r\nConnection: close\r\n\r\n";
    if (send(first, request, sizeof(request) - 1, MSG_NOSIGNAL) != sizeof(request) - 1) return 21;
    if (write(second, request, sizeof(request) - 1) != sizeof(request) - 1) return 22;
    if (!(ready(first, POLLIN) & POLLIN)) return 23;
    if (syscall(SYS_read, first, 1, 1) != -1 || errno != EFAULT) return 24;
    if (!response_matches(first) || !response_matches(second)) return 25;
    if (close(first)) return 26;
    if (read(first, &pending, 1) != -1 || errno != EBADF) return 27;

    int refused = socket(AF_INET, SOCK_STREAM | SOCK_NONBLOCK, 0);
    if (refused < 0) return 28;
    remote = address(CLOSED_PORT);
    if (connect(refused, (struct sockaddr *)&remote, sizeof(remote)) != -1 || errno != EINPROGRESS) return 29;
    if (!(ready(refused, POLLOUT) & POLLERR)) return 30;
    length = sizeof(pending);
    if (getsockopt(refused, SOL_SOCKET, SO_ERROR, &pending, &length) || pending != ECONNREFUSED) return 31;
    if (getsockopt(refused, SOL_SOCKET, SO_ERROR, &pending, &length) || pending != 0) return 32;
    if (close(refused)) return 33;
    puts("Native glibc sockets completed HTTP");
    return 0; // The process exit must release the second socket.
}
