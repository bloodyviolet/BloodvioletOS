#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <spawn.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/epoll.h>
#include <sys/mman.h>
#include <sys/socket.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

static const char path[] = "/span/apps/hello-spawn";
static volatile int old_address_space;

static int send_child_file(void) {
    int fd = memfd_create("new child file", MFD_CLOEXEC);
    if (fd < 0 || pwrite(fd, "ipc", 3, 0) != 3) return -1;
    char tag = 'x';
    struct iovec data = {&tag, 1};
    union { struct cmsghdr align; char bytes[CMSG_SPACE(sizeof(int))]; } ancillary = {0};
    struct msghdr msg = {.msg_iov = &data, .msg_iovlen = 1,
                         .msg_control = ancillary.bytes, .msg_controllen = sizeof(ancillary.bytes)};
    struct cmsghdr *header = CMSG_FIRSTHDR(&msg);
    header->cmsg_len = CMSG_LEN(sizeof(int));
    header->cmsg_level = SOL_SOCKET;
    header->cmsg_type = SCM_RIGHTS;
    memcpy(CMSG_DATA(header), &fd, sizeof(fd));
    int result = sendmsg(11, &msg, 0);
    return close(fd) || result != 1 ? -1 : 0;
}

static int child(void) {
    const struct timespec delay = {.tv_nsec = 30000000};
    if (old_address_space || getpid() == 1 || getppid() != 1 ||
        !getenv("EXEC_TEST") || strcmp(getenv("EXEC_TEST"), "flower")) return 30;
    if (fcntl(10, F_GETFD) != -1 || errno != EBADF) return 31;
    unsigned char *shared = mmap(NULL, 4096, PROT_READ | PROT_WRITE, MAP_SHARED, 12, 0);
    if (shared == MAP_FAILED || shared[0] != 42 || close(12)) return 34;
    shared[0] = 91;
    if (nanosleep(&delay, NULL)) return 32;
    if (write(STDOUT_FILENO, "violet", 6) != 6 ||
        send_child_file() || nanosleep(&delay, NULL)) return 33;
    return 37;
}

static int run_spawn(void) {
    int pipefd[2], sockets[2];
    int enabled = 1;
    if (pipe2(pipefd, O_CLOEXEC | O_NONBLOCK) ||
        socketpair(AF_UNIX, SOCK_SEQPACKET | SOCK_CLOEXEC, 0, sockets) ||
        setsockopt(sockets[0], SOL_SOCKET, SO_PASSCRED, &enabled, sizeof(enabled))) return 10;
    int null = open("/dev/null", O_RDONLY);
    int mem = memfd_create("child shared frames", MFD_CLOEXEC);
    if (null < 0 || dup3(null, 10, O_CLOEXEC) != 10 || close(null) ||
        mem < 0 || ftruncate(mem, 4096)) return 11;
    unsigned char *shared = mmap(NULL, 4096, PROT_READ | PROT_WRITE, MAP_SHARED, mem, 0);
    if (shared == MAP_FAILED) return 27;
    shared[0] = 42;
    posix_spawn_file_actions_t actions;
    if (posix_spawn_file_actions_init(&actions) ||
        posix_spawn_file_actions_adddup2(&actions, pipefd[1], STDOUT_FILENO) ||
        posix_spawn_file_actions_adddup2(&actions, sockets[1], 11) ||
        posix_spawn_file_actions_adddup2(&actions, mem, 12)) return 12;
    pid_t pid;
    char *arguments[] = {"child", "--child", NULL};
    char *environment[] = {"EXEC_TEST=flower", NULL};
    old_address_space = 42;
    int error = posix_spawn(&pid, path, &actions, NULL, arguments, environment);
    posix_spawn_file_actions_destroy(&actions);
    if (error) {
        fprintf(stderr, "posix_spawn returned %d\n", error);
        return 13;
    }
    if (pid <= 1 || old_address_space != 42 || getpid() != 1 ||
        fcntl(10, F_GETFD) != FD_CLOEXEC || close(10) ||
        close(pipefd[1]) || close(sockets[1]) || close(mem)) return 14;
    int status;
    if (waitpid(pid, &status, WNOHANG) != 0) return 15;
    int epfd = epoll_create1(EPOLL_CLOEXEC);
    struct epoll_event interest = {.events = EPOLLIN, .data.fd = sockets[0]};
    struct epoll_event event;
    if (epfd < 0 || epoll_ctl(epfd, EPOLL_CTL_ADD, sockets[0], &interest) ||
        epoll_wait(epfd, &event, 1, 1000) != 1 || !(event.events & EPOLLIN) ||
        event.data.fd != sockets[0] || close(epfd)) return 16;
    char tag;
    struct iovec iov = {&tag, 1};
    union { struct cmsghdr align; char bytes[CMSG_SPACE(sizeof(struct ucred)) + CMSG_SPACE(sizeof(int))]; } ancillary;
    struct msghdr message = {.msg_iov = &iov, .msg_iovlen = 1,
                             .msg_control = ancillary.bytes, .msg_controllen = sizeof(ancillary.bytes)};
    if (recvmsg(sockets[0], &message, MSG_CMSG_CLOEXEC) != 1 || tag != 'x' ||
        message.msg_flags & MSG_CTRUNC) return 17;
    struct cmsghdr *header = CMSG_FIRSTHDR(&message);
    if (!header || header->cmsg_type != SCM_CREDENTIALS ||
        header->cmsg_len != CMSG_LEN(sizeof(struct ucred))) return 18;
    struct ucred credentials;
    memcpy(&credentials, CMSG_DATA(header), sizeof(credentials));
    header = CMSG_NXTHDR(&message, header);
    if (!header || header->cmsg_type != SCM_RIGHTS || header->cmsg_len != CMSG_LEN(sizeof(int))) return 29;
    int received;
    char contents[3];
    memcpy(&received, CMSG_DATA(header), sizeof(received));
    if (fcntl(received, F_GETFD) != FD_CLOEXEC || read(received, contents, 3) != 3 ||
        memcmp(contents, "ipc", 3) || close(received)) return 30;
    if (credentials.pid != pid || credentials.uid != getuid() ||
        waitpid(pid, &status, 0) != pid || !WIFEXITED(status) || WEXITSTATUS(status) != 37) return 19;
    if (shared[0] != 91 || munmap(shared, 4096)) return 28;
    char output[6];
    if (read(pipefd[0], output, sizeof(output)) != sizeof(output) ||
        memcmp(output, "violet", sizeof(output)) || read(pipefd[0], output, 1) != 0 ||
        close(pipefd[0]) || close(sockets[0])) return 20;
    if (waitpid(pid, &status, 0) != -1 || errno != ECHILD) return 21;
    return 0;
}

static int run_overlapping_children(void) {
    pid_t first, second;
    int status;
    char *args_first[] = {"first", "--delay", "100", "41", NULL};
    char *args_second[] = {"second", "--delay", "30", "42", NULL};
    char *environment[] = {NULL};
    if (posix_spawn(&first, path, NULL, NULL, args_first, environment) ||
        posix_spawn(&second, path, NULL, NULL, args_second, environment) ||
        first == second) return 24;
    siginfo_t info;
    if (waitid(P_PID, second, &info, WEXITED | WNOWAIT) ||
        info.si_pid != second || info.si_signo != SIGCHLD ||
        info.si_code != CLD_EXITED || info.si_status != 42 ||
        waitpid(second, &status, 0) != second || !WIFEXITED(status) || WEXITSTATUS(status) != 42) return 25;
    if (waitpid(-1, &status, 0) != first || !WIFEXITED(status) || WEXITSTATUS(status) != 41) return 26;
    return 0;
}

int main(int argc, char **argv) {
    if (argc == 2 && !strcmp(argv[1], "--child")) return child();
    if (argc == 4 && !strcmp(argv[1], "--delay")) {
        struct timespec delay = {.tv_nsec = atoi(argv[2]) * 1000000L};
        return nanosleep(&delay, NULL) ? 43 : atoi(argv[3]);
    }
    int result = run_spawn();
    if (result == 0) result = run_spawn();
    if (result == 0) result = run_overlapping_children();
    if (result == 0) {
        pid_t pid;
        char *arguments[] = {"missing", NULL};
        char *environment[] = {NULL};
        if (posix_spawn(&pid, "/span/apps/does-not-exist", NULL, NULL, arguments, environment) != ENOENT) return 22;
        if (waitpid(-1, NULL, WNOHANG) != -1 || errno != ECHILD) return 23;
    }
    if (result == 0) puts("Native posix_spawn, inherited IPC, and waitpid passed");
    return result;
}
