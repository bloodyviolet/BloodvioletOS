#define _GNU_SOURCE
#include <dirent.h>
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <stdint.h>
#include <sys/epoll.h>
#include <sys/eventfd.h>
#include <sys/mman.h>
#include <sys/ioctl.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <sys/resource.h>
#include <sys/syscall.h>
#include <sys/sysmacros.h>
#include <sys/uio.h>
#include <sys/un.h>
#include <sys/wait.h>
#include <unistd.h>

#ifndef MFD_NOEXEC_SEAL
#define MFD_NOEXEC_SEAL 8U
#endif
#ifndef F_SEAL_EXEC
#define F_SEAL_EXEC 32
#endif

static short ready(int fd, short events) {
    struct pollfd row = { .fd = fd, .events = events };
    return poll(&row, 1, 0) == 1 ? row.revents : 0;
}

static int wakeup_descriptors(void) {
    int fd = eventfd(1, EFD_NONBLOCK | EFD_CLOEXEC | EFD_SEMAPHORE);
    if (fd < 0 || fcntl(fd, F_GETFD) != FD_CLOEXEC || fcntl(fd, F_GETFL) != (O_RDWR | O_NONBLOCK)) return 130;
    uint64_t value = 2;
    if (write(fd, &value, sizeof(value)) != sizeof(value)) return 131;
    int alias = dup(fd);
    if (alias < 0 || close(fd) || !(ready(alias, POLLIN) & POLLIN)) return 132;
    if (syscall(SYS_read, alias, 1, 8) != -1 || errno != EFAULT) return 133;
    for (int i = 0; i < 3; ++i) {
        if (read(alias, &value, sizeof(value)) != sizeof(value) || value != 1) return 134;
    }
    if (ready(alias, POLLIN) || read(alias, &value, sizeof(value)) != -1 || errno != EAGAIN || close(alias)) return 135;
    fd = eventfd(0, EFD_NONBLOCK);
    value = UINT64_MAX - 1;
    if (fd < 0 || eventfd_write(fd, value) || ready(fd, POLLOUT)) return 136;
    if (eventfd_write(fd, 1) != -1 || errno != EAGAIN || eventfd_read(fd, &value) || value != UINT64_MAX - 1) return 137;
    if (eventfd_write(fd, UINT64_MAX) != -1 || errno != EINVAL || close(fd)) return 138;

    int pipe[2];
    struct stat info;
    if (pipe2(pipe, O_NONBLOCK | O_CLOEXEC) || fstat(pipe[0], &info) || !S_ISFIFO(info.st_mode)) return 139;
    if (write(pipe[0], "x", 1) != -1 || errno != EBADF || read(pipe[1], &value, 1) != -1 || errno != EBADF) return 140;
    char buffer[4096] = {0};
    if (write(pipe[1], buffer, sizeof(buffer) - 1) != sizeof(buffer) - 1) return 141;
    if (write(pipe[1], "xx", 2) != -1 || errno != EAGAIN) return 142;
    if (close(pipe[1]) || ready(pipe[0], POLLIN) != (POLLIN | POLLHUP)) return 143;
    if (read(pipe[0], buffer, sizeof(buffer)) != sizeof(buffer) - 1 || read(pipe[0], buffer, 1) || close(pipe[0])) return 144;
    if (pipe2(pipe, O_NONBLOCK) || close(pipe[0]) || !(ready(pipe[1], 0) & POLLERR)) return 145;
    if (write(pipe[1], "x", 1) != -1 || errno != EPIPE || close(pipe[1])) return 146;
    return 0;
}

static int null_device(void) {
    struct stat info;
    if (stat("/dev/null", &info) || !S_ISCHR(info.st_mode) || major(info.st_rdev) != 1 || minor(info.st_rdev) != 3) return 154;
    int fd = open("/dev/null", O_RDWR | O_CLOEXEC);
    char byte = '!';
    if (fd < 0 || fcntl(fd, F_GETFD) != FD_CLOEXEC || write(fd, &byte, 1) != 1 || read(fd, &byte, 1) != 0 || byte != '!') return 155;
    if (lseek(fd, 5, SEEK_SET) != 0 || ready(fd, POLLIN | POLLOUT) != (POLLIN | POLLOUT) || close(fd)) return 156;
    fd = open("/dev/null", O_RDONLY);
    if (fd < 0 || write(fd, &byte, 1) != -1 || errno != EBADF || close(fd)) return 157;
    return 0;
}

static int standard_streams(void) {
    int saved = dup(STDOUT_FILENO), ends[2];
    struct stat info;
    if (saved < 3 || pipe2(ends, O_CLOEXEC | O_NONBLOCK)) return 160;
    if (dup2(ends[1], STDOUT_FILENO) != STDOUT_FILENO || close(ends[1])) return 161;
    if (fcntl(STDOUT_FILENO, F_GETFD) != 0 ||
        fstat(STDOUT_FILENO, &info) || !S_ISFIFO(info.st_mode) ||
        ready(STDOUT_FILENO, POLLOUT) != POLLOUT) return 162;
    char prefix[] = "bl", suffix[] = "oo", result[5];
    struct iovec parts[] = {{prefix, 2}, {suffix, 2}};
    if (writev(STDOUT_FILENO, parts, 2) != 4 || write(STDOUT_FILENO, "d", 1) != 1 ||
        read(ends[0], result, sizeof(result)) != sizeof(result) ||
        memcmp(result, "blood", sizeof(result))) return 163;
    char fill[4095] = {0};
    if (write(STDOUT_FILENO, fill, sizeof(fill)) != sizeof(fill) ||
        writev(STDOUT_FILENO, parts, 2) != -1 || errno != EAGAIN ||
        read(ends[0], fill, sizeof(fill)) != sizeof(fill)) return 164;
    if (dup2(saved, STDOUT_FILENO) != STDOUT_FILENO || close(saved) ||
        read(ends[0], result, 1) != 0 || close(ends[0])) return 165;
    if (close(STDIN_FILENO) || ready(STDIN_FILENO, POLLIN) != POLLNVAL) return 166;
    if (open("/dev/null", O_RDONLY | O_CLOEXEC) != STDIN_FILENO ||
        fcntl(STDIN_FILENO, F_GETFD) != FD_CLOEXEC || read(STDIN_FILENO, result, 1) != 0) return 167;
    return 0;
}

static int shared_memory_file(void) {
    const size_t page = 4096;
    int fd = syscall(SYS_memfd_create, "shared violet",
                     (UINT64_C(1) << 32) | MFD_CLOEXEC | MFD_ALLOW_SEALING | MFD_NOEXEC_SEAL);
    if (fd < 0 || fcntl(fd, F_GETFD) != FD_CLOEXEC || fcntl(fd, F_GET_SEALS) != F_SEAL_EXEC) return 170;
    if (posix_fallocate(fd, page, page) || pwrite(fd, "uv", 2, page - 1) != 2 ||
        posix_fallocate(fd, 0, 1) || fallocate(fd, 0, -1, page) != -1 ||
        errno != EINVAL) return 171;
    char path[48];
    snprintf(path, sizeof(path), "/proc/self/fd/%d", fd);
    int readonly = open(path, O_RDONLY | O_CLOEXEC);
    if (readonly < 0 || fcntl(readonly, F_GETFD) != FD_CLOEXEC ||
        fcntl(readonly, F_GETFL) != O_RDONLY || lseek(fd, page, SEEK_SET) != page ||
        lseek(readonly, 0, SEEK_CUR) != 0 || write(readonly, "z", 1) != -1 ||
        errno != EBADF || posix_fallocate(readonly, 0, 1) != EBADF) return 190;
    if (mmap(NULL, page, PROT_WRITE, MAP_SHARED, readonly, 0) != MAP_FAILED || errno != EACCES) return 191;
    struct stat info;
    if (fstat(fd, &info) || info.st_size != 2 * page || !S_ISREG(info.st_mode)) return 172;
    unsigned char *data = mmap(NULL, 2 * page, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
    unsigned char *other = mmap(NULL, page, PROT_READ, MAP_SHARED, fd, page);
    if (data == MAP_FAILED || other == MAP_FAILED || data[page - 1] != 'u' || other[0] != 'v') return 173;
    data[page] = 'x';
    unsigned char value;
    if (other[0] != 'x' || pread(fd, &value, 1, page) != 1 || value != 'x') return 174;
    if (ftruncate(fd, page) != -1 || errno != EBUSY ||
        fcntl(fd, F_ADD_SEALS, F_SEAL_WRITE) != -1 || errno != EBUSY) return 175;
    if (fcntl(fd, F_ADD_SEALS, F_SEAL_SHRINK | F_SEAL_GROW | F_SEAL_FUTURE_WRITE) ||
        ftruncate(fd, 3 * page) != -1 || errno != EPERM ||
        posix_fallocate(fd, 2 * page, 1) != EPERM || posix_fallocate(fd, 0, 1) ||
        pwrite(fd, "z", 1, page) != -1 || errno != EPERM) return 176;
    unsigned char *sealed = mmap(NULL, page, PROT_READ, MAP_SHARED, fd, page);
    if (sealed == MAP_FAILED || mprotect(sealed, page, PROT_READ | PROT_WRITE) != -1 ||
        errno != EACCES || mprotect(sealed, page, PROT_EXEC) != -1 || errno != EACCES) return 177;
    if (close(fd) || pread(readonly, &value, 1, page) != 1 || value != 'x' ||
        close(readonly) || mprotect(other, page, PROT_NONE) || mprotect(other, page, PROT_READ)) return 178;
    data[page] = 'y';
    if (other[0] != 'y' || sealed[0] != 'y') return 179;
    if (mmap(data + page, page, PROT_READ | PROT_WRITE,
             MAP_PRIVATE | MAP_ANONYMOUS | MAP_FIXED, -1, 0) != data + page ||
        data[page] || sealed[0] != 'y') return 180;
    if (munmap(data, 2 * page) || munmap(other, page) || munmap(sealed, page)) return 181;
    return 0;
}

static int memory_file_capacity(void) {
    enum { COUNT = 24 };
    int files[COUNT];
    for (int i = 0; i < COUNT; ++i) {
        files[i] = memfd_create("capacity", MFD_CLOEXEC);
        if (files[i] < 0 || ftruncate(files[i], 4096)) return 192;
        unsigned char value = i + 1;
        if (write(files[i], &value, 1) != 1) return 193;
    }
    for (int i = 0; i < COUNT; ++i) {
        unsigned char value;
        if (pread(files[i], &value, 1, 0) != 1 || value != i + 1 || close(files[i])) return 194;
    }
    int fd = memfd_create("cross page index", 0);
    const size_t boundary = 1024 * 4096;
    if (fd < 0 || ftruncate(fd, boundary + 4096) || pwrite(fd, "z", 1, boundary) != 1) return 195;
    unsigned char *last = mmap(NULL, 4096, PROT_READ, MAP_SHARED, fd, boundary);
    if (last == MAP_FAILED || last[0] != 'z' || munmap(last, 4096) ||
        ftruncate(fd, 4096) || ftruncate(fd, boundary + 4096)) return 196;
    unsigned char zero = 1;
    if (pread(fd, &zero, 1, boundary) != 1 || zero || close(fd)) return 197;
    return 0;
}

static int archive_directory(void) {
    int fd = open("/span/apps/browser", O_RDONLY | O_DIRECTORY | O_CLOEXEC);
    struct stat folder, relative, absolute;
    if (fd < 0 || fstat(fd, &folder) || !S_ISDIR(folder.st_mode) ||
        fstatat(fd, "resource.txt", &relative, 0) ||
        stat("/span/apps/browser/resource.txt", &absolute) ||
        relative.st_ino != absolute.st_ino || relative.st_size != absolute.st_size) return 198;
    int file = openat(fd, "resource.txt", O_RDONLY);
    unsigned char magic[4];
    if (file < 0 || read(file, magic, sizeof(magic)) != sizeof(magic) ||
        memcmp(magic, "\x7f" "ELF", sizeof(magic)) || close(file)) return 199;
    if (syscall(SYS_getdents64, fd, magic, sizeof(magic)) != -1 || errno != EINVAL) return 200;
    DIR *dir = fdopendir(fd);
    if (!dir) return 201;
    int entries = 0;
    struct dirent *entry;
    while ((entry = readdir(dir))) {
        if (!strcmp(entry->d_name, ".")) entries |= entry->d_type == DT_DIR ? 1 : 8;
        else if (!strcmp(entry->d_name, "..")) entries |= entry->d_type == DT_DIR ? 2 : 8;
        else if (!strcmp(entry->d_name, "resource.txt")) {
            entries |= entry->d_type == DT_REG && entry->d_ino == relative.st_ino ? 4 : 8;
        } else entries |= 8;
    }
    if (entries != 7) return 202;
    rewinddir(dir);
    entry = readdir(dir);
    if (!entry || strcmp(entry->d_name, ".") || closedir(dir)) return 203;
    return 0;
}

static int large_session_file(void) {
    const char *name = "/home/span/.span-test/large";
    int fd = open(name, O_RDWR | O_CREAT | O_TRUNC | O_CLOEXEC, 0600);
    const off_t position = (9LL << 30) + 4095;
    if (fd < 0 || pwrite(fd, "xy", 2, position) != 2) return 204;
    struct stat info;
    char tail[4];
    if (fstat(fd, &info) || info.st_size != position + 2 ||
        pread(fd, tail, sizeof(tail), position - 2) != sizeof(tail) ||
        memcmp(tail, "\0\0xy", sizeof(tail))) return 205;
    if (ftruncate(fd, position - 1) || ftruncate(fd, position + 2) ||
        pread(fd, tail, sizeof(tail), position - 2) != sizeof(tail) ||
        memcmp(tail, "\0\0\0\0", sizeof(tail)) || close(fd)) return 218;
    fd = open(name, O_RDWR | O_TRUNC);
    if (fd < 0 || fstat(fd, &info) || info.st_size != 0 || read(fd, tail, sizeof(tail))) return 206;
    static char block[256 * 1024];
    memset(block, 0xb7, sizeof(block));
    for (int i = 0; i < 80; i++) {
        if (write(fd, block, sizeof(block)) != sizeof(block)) return 219;
    }
    if (fstat(fd, &info) || info.st_size != 20 * 1024 * 1024 ||
        pread(fd, tail, sizeof(tail), info.st_size - sizeof(tail)) != sizeof(tail) ||
        memcmp(tail, block, sizeof(tail)) || ftruncate(fd, 0) || close(fd)) return 220;
    puts("Native live files passed a sparse 9 GiB offset and 20 MiB of written data");
    return 0;
}

static int replace_session_file(void) {
    const char *source = "/home/span/.span-test/rename-source";
    const char *target = "/home/span/.span-test/rename-target";
    for (int attempt = 0; attempt < 132; attempt++) {
        int old = open(target, O_RDWR | O_CREAT | O_EXCL, 0600);
        int fresh = open(source, O_RDWR | O_CREAT | O_EXCL, 0600);
        if (old < 0 || fresh < 0 || write(old, "o", 1) != 1 || write(fresh, "n", 1) != 1) return 221;
        if (rename(source, target) || open(source, O_RDONLY) != -1 || errno != ENOENT) return 222;
        int current = open(target, O_RDONLY);
        char byte;
        struct stat state;
        if (current < 0 || read(current, &byte, 1) != 1 || byte != 'n' ||
            pread(old, &byte, 1, 0) != 1 || byte != 'o' || fstat(old, &state) || state.st_nlink != 0)
            return 223;
        if (unlink(target) || fstat(fresh, &state) || state.st_nlink != 0 ||
            open(target, O_RDONLY) != -1 || errno != ENOENT ||
            pread(current, &byte, 1, 0) != 1 || byte != 'n' ||
            close(current) || close(fresh) || close(old)) return 224;
    }
    puts("Native live rename and unlink preserved open files and recycled nodes");
    return 0;
}

static int send_rights(int socket, const int *fds, size_t count) {
    char byte = 'v';
    struct iovec data = {&byte, 1};
    union { struct cmsghdr header; char bytes[CMSG_SPACE(2 * sizeof(int))]; } control = {0};
    struct msghdr msg = {.msg_iov = &data, .msg_iovlen = 1,
                         .msg_control = control.bytes, .msg_controllen = CMSG_SPACE(count * sizeof(int))};
    struct cmsghdr *header = CMSG_FIRSTHDR(&msg);
    header->cmsg_len = CMSG_LEN(count * sizeof(int));
    header->cmsg_level = SOL_SOCKET;
    header->cmsg_type = SCM_RIGHTS;
    memcpy(CMSG_DATA(header), fds, count * sizeof(int));
    return sendmsg(socket, &msg, MSG_DONTWAIT | MSG_CMSG_CLOEXEC);
}

static int descriptor_rights(void) {
    int channel[2];
    if (socketpair(AF_UNIX, SOCK_STREAM | SOCK_CLOEXEC, 0, channel)) return 207;
    int file = open("/span/apps/hello-local", O_RDONLY);
    int send[2] = {file, file};
    if (file < 0 || send_rights(channel[0], send, 2) != 1 || close(file)) return 208;
    int unrelated = open("/dev/null", O_RDONLY);
    if (unrelated != file) return 209;
    char byte = '?';
    struct iovec data = {&byte, 1};
    union { struct cmsghdr header; char bytes[CMSG_SPACE(2 * sizeof(int))]; } control;
    struct msghdr msg = {.msg_iov = &data, .msg_iovlen = 1,
                         .msg_control = (void *)1, .msg_controllen = sizeof(control)};
    if (recvmsg(channel[1], &msg, 0) != -1 || errno != EFAULT || byte != '?') return 210;
    msg.msg_control = control.bytes;
    if (recvmsg(channel[1], &msg, MSG_PEEK | MSG_CMSG_CLOEXEC) != 1 || byte != 'v' ||
        (msg.msg_flags & MSG_CTRUNC)) return 211;
    struct cmsghdr *header = CMSG_FIRSTHDR(&msg);
    if (!header || header->cmsg_type != SCM_RIGHTS || header->cmsg_len != CMSG_LEN(2 * sizeof(int)))
        return 212;
    int copies[2];
    memcpy(copies, CMSG_DATA(header), sizeof(copies));
    if (fcntl(copies[0], F_GETFD) != FD_CLOEXEC || fcntl(copies[1], F_GETFD) != FD_CLOEXEC ||
        read(copies[0], &byte, 1) != 1 || byte != '\x7f' || close(copies[0]) || close(copies[1])) return 213;

    msg.msg_controllen = CMSG_LEN(sizeof(int));
    if (recvmsg(channel[1], &msg, 0) != 1 || byte != 'v' || !(msg.msg_flags & MSG_CTRUNC)) return 214;
    header = CMSG_FIRSTHDR(&msg);
    if (!header || header->cmsg_type != SCM_RIGHTS || header->cmsg_len != CMSG_LEN(sizeof(int))) return 215;
    memcpy(&file, CMSG_DATA(header), sizeof(file));
    if (fcntl(file, F_GETFD) != 0 || read(file, &byte, 1) != 1 || byte != 'E' ||
        close(file) || close(unrelated) || close(channel[0]) || close(channel[1])) return 216;
    for (int i = 0; i < 80; ++i) {
        if (socketpair(AF_UNIX, SOCK_SEQPACKET, 0, channel) ||
            send_rights(channel[0], &channel[1], 1) != 1 || close(channel[1]) || close(channel[0])) return 217;
    }
    return 0;
}

static int pathname_socket(void) {
    struct sockaddr_un address = {.sun_family = AF_UNIX, .sun_path = "/home/span/.span-test/display"};
    const struct sockaddr *name = (const struct sockaddr *)&address;
    int server = socket(AF_UNIX, SOCK_STREAM | SOCK_NONBLOCK | SOCK_CLOEXEC, 0);
    int alpha = socket(AF_UNIX, SOCK_STREAM, 0);
    int beta = socket(AF_UNIX, SOCK_STREAM | SOCK_NONBLOCK, 0);
    struct stat info;
    if (server < 0 || alpha < 0 || beta < 0 || bind(server, name, sizeof(address)) ||
        stat(address.sun_path, &info) || !S_ISSOCK(info.st_mode) ||
        open(address.sun_path, O_RDONLY) != -1 || errno != ENXIO) return 225;
    int blocking = 0, nonblocking = 1;
    if (ioctl(server, FIONBIO, &blocking) || (fcntl(server, F_GETFL) & O_NONBLOCK) ||
        ioctl(server, FIONBIO, &nonblocking) || !(fcntl(server, F_GETFL) & O_NONBLOCK) ||
        ioctl(server, FIONBIO, (void *)1) != -1 || errno != EFAULT) return 239;
    if (bind(beta, name, sizeof(address)) != -1 || errno != EADDRINUSE ||
        connect(alpha, name, sizeof(address)) != -1 || errno != ECONNREFUSED ||
        listen(server, 0) || accept(server, NULL, NULL) != -1 || errno != EAGAIN) return 226;
    int available = -1;
    if (ioctl(server, FIONREAD, &available) != -1 || errno != EINVAL ||
        ioctl(alpha, FIONREAD, &available) || available != 0) return 240;
    int poller = epoll_create1(EPOLL_CLOEXEC);
    struct epoll_event event = {.events = EPOLLIN, .data.u64 = 73};
    if (poller < 0 || epoll_ctl(poller, EPOLL_CTL_ADD, server, &event) ||
        connect(alpha, name, sizeof(address)) || connect(beta, name, sizeof(address)) != -1 ||
        errno != EAGAIN || epoll_wait(poller, &event, 1, 0) != 1 ||
        event.events != EPOLLIN || event.data.u64 != 73) return 227;
    // Queue rights before accept and close the sender's final reference.
    int frame = memfd_create("display surface", 0);
    if (frame < 0 || ftruncate(frame, 4096) || pwrite(frame, "pixel", 5, 0) != 5 ||
        send_rights(alpha, &frame, 1) != 1 || close(frame)) return 228;
    socklen_t length = sizeof(struct sockaddr_un);
    struct sockaddr_un peer = {0};
    if (accept4(server, (struct sockaddr *)1, &length, 0) != -1 || errno != EFAULT) return 229;
    int accepted = accept4(server, (struct sockaddr *)&peer, &length, SOCK_CLOEXEC | SOCK_NONBLOCK);
    if (accepted < 0 || peer.sun_family != AF_UNIX || length != sizeof(peer.sun_family) ||
        fcntl(accepted, F_GETFD) != FD_CLOEXEC || !(fcntl(accepted, F_GETFL) & O_NONBLOCK) ||
        epoll_wait(poller, &event, 1, 0) || connect(beta, name, sizeof(address))) return 230;
    char byte = 0;
    struct iovec iov = {&byte, 1};
    union { struct cmsghdr header; char bytes[CMSG_SPACE(sizeof(int))]; } control;
    struct msghdr msg = {.msg_iov = &iov, .msg_iovlen = 1,
                         .msg_control = control.bytes, .msg_controllen = sizeof(control)};
    if (ioctl(accepted, FIONREAD, (void *)1) != -1 || errno != EFAULT ||
        ioctl(accepted, FIONREAD, &available) || available != 1 ||
        recvmsg(accepted, &msg, MSG_CMSG_CLOEXEC) != 1 || byte != 'v' ||
        ioctl(accepted, FIONREAD, &available) || available != 0) return 231;
    struct cmsghdr *header = CMSG_FIRSTHDR(&msg);
    if (!header || header->cmsg_level != SOL_SOCKET || header->cmsg_type != SCM_RIGHTS ||
        header->cmsg_len != CMSG_LEN(sizeof(int))) return 232;
    memcpy(&frame, CMSG_DATA(header), sizeof(frame));
    const char *mapped = mmap(NULL, 4096, PROT_READ, MAP_SHARED, frame, 0);
    if (mapped == MAP_FAILED || close(frame) || memcmp(mapped, "pixel", 5) || munmap((void *)mapped, 4096))
        return 233;
    if (unlink(address.sun_path) || close(server) || read(beta, &byte, 1) ||
        write(accepted, "y", 1) != 1 || read(alpha, &byte, 1) != 1 || byte != 'y' ||
        close(alpha) || close(beta) || close(accepted) || close(poller)) return 234;

    server = socket(AF_UNIX, SOCK_STREAM, 0);
    if (server < 0 || bind(server, name, sizeof(address)) || listen(server, 4)) return 235;
    pid_t child = fork();
    if (child < 0) return 236;
    if (child == 0) {
        close(server);
        int client = socket(AF_UNIX, SOCK_STREAM, 0);
        struct ucred owner;
        socklen_t size = sizeof(owner);
        if (client < 0 || connect(client, name, sizeof(address)) ||
            getsockopt(client, SOL_SOCKET, SO_PEERCRED, &owner, &size) ||
            size != sizeof(owner) || owner.pid != getppid() || owner.uid != getuid() ||
            owner.gid != getgid() || write(client, "z", 1) != 1) _exit(1);
        _exit(0);
    }
    accepted = accept(server, NULL, NULL);
    int status;
    struct ucred owner;
    length = sizeof(owner);
    if (accepted < 0 || getsockopt(accepted, SOL_SOCKET, SO_PEERCRED, &owner, &length) ||
        length != sizeof(owner) || owner.pid != child || owner.uid != getuid() ||
        owner.gid != getgid() || read(accepted, &byte, 1) != 1 || byte != 'z' ||
        waitpid(child, &status, 0) != child || status || close(accepted) || close(server)) return 237;
    alpha = socket(AF_UNIX, SOCK_STREAM, 0);
    if (alpha < 0 || connect(alpha, name, sizeof(address)) != -1 || errno != ECONNREFUSED ||
        unlink(address.sun_path) || close(alpha)) return 238;
    puts("Native pathname Unix sockets passed connect, accept, epoll, and queued shared buffers");
    return 0;
}

static int epoll_descriptors(void) {
    int sets[16];
    for (unsigned int i = 0; i < sizeof(sets) / sizeof(sets[0]); ++i) {
        sets[i] = epoll_create1(EPOLL_CLOEXEC);
        if (sets[i] < 0) return 219;
    }
    for (unsigned int i = 0; i < sizeof(sets) / sizeof(sets[0]); ++i) {
        if (close(sets[i])) return 220;
    }
    int epfd = epoll_create1(EPOLL_CLOEXEC);
    int pipefd[2];
    if (epfd < 0 || fcntl(epfd, F_GETFD) != FD_CLOEXEC ||
        pipe2(pipefd, O_NONBLOCK | O_CLOEXEC)) return 182;
    struct epoll_event interest = {.events = EPOLLIN | EPOLLET, .data.u64 = UINT64_C(0xfedcba9876543210)};
    struct epoll_event event;
    if (epoll_ctl(epfd, EPOLL_CTL_ADD, pipefd[0], &interest) ||
        epoll_ctl(epfd, EPOLL_CTL_ADD, pipefd[0], &interest) != -1 || errno != EEXIST ||
        epoll_wait(epfd, &event, 1, 0) != 0) return 183;
    if (write(pipefd[1], "a", 1) != 1 || ready(epfd, POLLIN) != POLLIN ||
        syscall(SYS_epoll_wait, epfd, 1, 1, 0) != -1 || errno != EFAULT ||
        epoll_wait(epfd, &event, 1, 0) != 1 || event.events != EPOLLIN ||
        event.data.u64 != interest.data.u64 || epoll_wait(epfd, &event, 1, 0) != 0) return 184;
    char byte;
    if (read(pipefd[0], &byte, 1) != 1 || byte != 'a' ||
        write(pipefd[1], "b", 1) != 1 || epoll_wait(epfd, &event, 1, 0) != 1) return 185;
    interest.events = EPOLLIN | EPOLLONESHOT;
    if (epoll_ctl(epfd, EPOLL_CTL_MOD, pipefd[0], &interest) ||
        epoll_wait(epfd, &event, 1, 0) != 1 || epoll_wait(epfd, &event, 1, 0) != 0) return 186;
    interest.events = EPOLLIN;
    if (epoll_ctl(epfd, EPOLL_CTL_MOD, pipefd[0], &interest) ||
        epoll_wait(epfd, &event, 1, 0) != 1 || epoll_wait(epfd, &event, 1, 0) != 1) return 187;
    int alias = dup(pipefd[0]);
    if (alias < 0 || close(pipefd[0]) || open("/dev/null", O_RDONLY) != pipefd[0] ||
        epoll_wait(epfd, &event, 1, 0) != 1 || close(alias) ||
        epoll_wait(epfd, &event, 1, 5) != 0) return 188;
    if (close(pipefd[0]) || close(pipefd[1]) || close(epfd)) return 189;
    return 0;
}

static int packet_pairs(void) {
    int fd[2];
    if (socketpair(AF_UNIX, SOCK_SEQPACKET | SOCK_NONBLOCK | SOCK_CLOEXEC, 0, fd)) return 110;
    int type = 0, enabled = 1;
    socklen_t size = sizeof(type);
    if (getsockopt(fd[0], SOL_SOCKET, SO_TYPE, &type, &size) || type != SOCK_SEQPACKET) return 111;
    if (setsockopt(fd[1], SOL_SOCKET, SO_PASSCRED, &enabled, sizeof(enabled))) return 112;
    enabled = 0;
    if (getsockopt(fd[1], SOL_SOCKET, SO_PASSCRED, &enabled, &size) || enabled != 1) return 113;
    int available = -1;
    if (send(fd[0], "first", 5, 0) != 5 || send(fd[0], "ok", 2, 0) != 2 ||
        ioctl(fd[1], FIONREAD, &available) || available != 7) return 114;

    char data[2];
    union { struct cmsghdr align; unsigned char bytes[CMSG_SPACE(sizeof(struct ucred))]; } control;
    struct iovec iov = {data, sizeof(data)};
    struct msghdr msg = {.msg_iov = &iov, .msg_iovlen = 1, .msg_control = control.bytes,
                         .msg_controllen = sizeof(control.bytes)};
    if (recvmsg(fd[1], &msg, MSG_PEEK | MSG_TRUNC) != 5 || msg.msg_flags != MSG_TRUNC ||
        memcmp(data, "fi", 2)) return 115;
    struct cmsghdr *header = CMSG_FIRSTHDR(&msg);
    if (!header || header->cmsg_level != SOL_SOCKET || header->cmsg_type != SCM_CREDENTIALS ||
        header->cmsg_len != CMSG_LEN(sizeof(struct ucred))) return 116;
    struct ucred cred;
    memcpy(&cred, CMSG_DATA(header), sizeof(cred));
    if (cred.pid != getpid() || cred.uid != getuid() || cred.gid != getgid()) return 117;
    msg.msg_control = (void *)1;
    msg.msg_controllen = sizeof(control.bytes);
    if (recvmsg(fd[1], &msg, 0) != -1 || errno != EFAULT) return 118;
    msg.msg_control = NULL;
    msg.msg_controllen = 0;
    if (recvmsg(fd[1], &msg, 0) != 2 || msg.msg_flags != (MSG_TRUNC | MSG_CTRUNC) ||
        memcmp(data, "fi", 2)) return 119;
    if (read(fd[1], data, 2) != 2 || memcmp(data, "ok", 2)) return 120;

    int capacity = 0;
    if (getsockopt(fd[0], SOL_SOCKET, SO_SNDBUF, &capacity, &size) || capacity != 65536) return 121;
    static unsigned char big[65537], received[65536];
    for (size_t i = 0; i < sizeof(big); i++) big[i] = (i ^ (i >> 8)) & 0xff;
    if (send(fd[0], big, sizeof(big), 0) != -1 || errno != EMSGSIZE) return 121;
    // Two earlier packets left the ring at byte seven. This packet wraps it.
    if (send(fd[0], big, capacity - 1, 0) != capacity - 1 ||
        send(fd[0], "xx", 2, 0) != -1 || errno != EAGAIN) return 122;
    if (recv(fd[1], data, 2, MSG_PEEK | MSG_TRUNC) != capacity - 1 ||
        recv(fd[1], received, sizeof(received), 0) != capacity - 1 ||
        memcmp(big, received, capacity - 1) || ready(fd[1], POLLIN)) return 123;
    if (send(fd[0], "", 0, 0) || !(ready(fd[1], POLLIN) & POLLIN)) return 124;
    if (recv(fd[1], data, 2, 0) || ready(fd[1], POLLIN)) return 125;
    if (close(fd[0]) || recv(fd[1], data, 2, 0) || close(fd[1])) return 126;
    return 0;
}

static int session_home(void) {
    const char *home = getenv("HOME");
    struct stat info;
    if (!home || strcmp(home, "/home/span") || stat(home, &info) || !S_ISDIR(info.st_mode)) return 86;
    const char *directory = "/home/span/.span-test";
    const char *profile = "/home/span/.span-test/profile";
    if (mkdir(directory, 0700) && errno != EEXIST) return 87;
    if (access(directory, W_OK) || mkdir("/span/apps/test", 0700) != -1 || errno != EROFS) return 88;
    int fd = open(profile, O_CREAT | O_TRUNC | O_RDWR, 0600);
    if (fd < 0 || write(fd, "abc", 3) != 3 || pwrite(fd, "x", 1, 5) != 1) return 89;
    char content[6];
    if (lseek(fd, 0, SEEK_SET) || read(fd, content, sizeof(content)) != sizeof(content) ||
        memcmp(content, "abc\0\0x", sizeof(content)) || fstat(fd, &info) || info.st_size != 6 || close(fd)) return 90;
    fd = open(profile, O_WRONLY | O_APPEND);
    if (fd < 0 || write(fd, "!", 1) != 1 || fsync(fd) || close(fd)) return 91;
    if (open(profile, O_CREAT | O_EXCL, 0600) != -1 || errno != EEXIST) return 92;
    if (stat(profile, &info) || info.st_size != 7) return 93;
    fd = open(profile, O_RDWR);
    struct flock lock = {.l_type = F_WRLCK, .l_whence = SEEK_SET};
    if (fd < 0 || fcntl(fd, F_GETLK, &lock) || lock.l_type != F_UNLCK) return 150;
    lock.l_type = F_WRLCK;
    if (fcntl(fd, F_SETLK, &lock) || close(fd)) return 151;
    fd = open(profile, O_RDONLY);
    if (fd < 0 || fcntl(fd, F_SETLK, &lock) != -1 || errno != EBADF || close(fd)) return 152;
    return 0;
}

static int resource_limits(void) {
    struct rlimit original, reduced, checked;
    if (getrlimit(RLIMIT_NOFILE, &original) || original.rlim_cur != 256 || original.rlim_max != 256) return 94;
    reduced = original;
    reduced.rlim_cur = 4;
    if (setrlimit(RLIMIT_NOFILE, &reduced)) return 95;
    int fd = open("/home/span/.span-test/profile", O_RDONLY);
    if (fd != 3 || dup(fd) != -1 || errno != EMFILE || close(fd)) return 96;
    if (prlimit(0, RLIMIT_NOFILE, &original, &checked) || checked.rlim_cur != 4) return 97;
    if (getrlimit(RLIMIT_CORE, &checked) || checked.rlim_max != 0) return 98;
    return 0;
}

static int executable_path(void) {
    const char expected[] = "/span/apps/hello-local";
    char path[128];
    memset(path, '!', sizeof(path));
    ssize_t length = readlink("/proc/self/exe", path, sizeof(path));
    if (length != sizeof(expected) - 1 || memcmp(path, expected, (size_t)length) || path[length] != '!')
        return 80;
    if (readlinkat(AT_FDCWD, "/proc/self/exe", path, 6) != 6 || memcmp(path, expected, 6)) return 81;
    if (syscall(SYS_readlink, "/proc/self/exe", 1, 5) != -1 || errno != EFAULT) return 82;
    if (readlink(expected, path, sizeof(path)) != -1 || errno != EINVAL) return 83;
    if (!getcwd(path, sizeof(path)) || strcmp(path, "/span/apps")) return 84;
    const char *aliases[] = {"/proc/self/exe", expected, "hello-local"};
    for (unsigned i = 0; i < sizeof(aliases) / sizeof(aliases[0]); ++i) {
        int file = open(aliases[i], O_RDONLY);
        if (file < 0 || read(file, path, 4) != 4 || memcmp(path, "\x7f" "ELF", 4) || close(file)) return 85;
    }
    int file = open("/span/apps/browser/resource.txt", O_RDONLY);
    if (file < 0 || read(file, path, 4) != 4 || memcmp(path, "\x7f" "ELF", 4) || close(file)) return 99;
    struct stat directory;
    if (stat("/span/apps/browser", &directory) || !S_ISDIR(directory.st_mode)) return 153;
    return 0;
}

static int file_aliases(void) {
    const char name[] = "/lib/x86_64-linux-gnu/libc.so.6";
    int fd = open(name, O_RDONLY | O_CLOEXEC);
    if (fd < 0 || fcntl(fd, F_GETFD) != FD_CLOEXEC) return 61;
    int alias = dup(fd);
    if (alias < 0 || fcntl(alias, F_GETFD)) return 62;
    int independent = open(name, O_RDONLY);
    if (independent < 0) return 63;
    char byte = 0;
    if (read(fd, &byte, 1) != 1 || byte != '\x7f') return 64;
    if (read(alias, &byte, 1) != 1 || byte != 'E') return 65;
    if (pread(fd, &byte, 1, 3) != 1 || byte != 'F') return 66;
    if (lseek(alias, 0, SEEK_CUR) != 2 || lseek(independent, 0, SEEK_CUR) != 0) return 67;
    if (fcntl(alias, F_SETFL, O_NONBLOCK) || !(fcntl(fd, F_GETFL) & O_NONBLOCK)) return 68;
    if ((fcntl(independent, F_GETFL) & O_NONBLOCK) || dup2(fd, alias) != alias) return 69;
    if (close(fd) || read(alias, &byte, 1) != 1 || byte != 'L') return 70;
    if (fcntl(fd, F_GETFD) != -1 || errno != EBADF) return 71;
    if (close(alias) || close(independent)) return 72;
    return 0;
}

static int wrapped_queue(int send_fd, int receive_fd) {
    char first[3500], second[3000], output[3500];
    memset(first, 'A', sizeof(first));
    memset(second, 'B', sizeof(second));
    if (write(send_fd, first, sizeof(first)) != sizeof(first)) return 10;
    if (read(receive_fd, output, 3100) != 3100 || memcmp(first, output, 3100)) return 11;
    if (write(send_fd, second, sizeof(second)) != sizeof(second)) return 12;
    if (syscall(SYS_read, receive_fd, 1, 1) != -1 || errno != EFAULT) return 13;
    if (recv(receive_fd, output, 500, MSG_PEEK) != 500) return 14;
    if (memcmp(first, output, 400) || memcmp(second, output + 400, 100)) return 15;
    if (read(receive_fd, output, sizeof(output)) != 3400) return 16;
    if (memcmp(first, output, 400) || memcmp(second, output + 400, sizeof(second))) return 17;
    if (ready(receive_fd, POLLIN) || read(receive_fd, output, 1) != -1 || errno != EAGAIN) return 18;
    return 0;
}

static int messages(int send_fd, int receive_fd) {
    char left[] = "hello", right[] = "world";
    struct iovec outgoing[] = {{left, 5}, {NULL, 0}, {right, 5}};
    char control[32] = {0};
    struct msghdr message = {
        .msg_iov = outgoing,
        .msg_iovlen = 3,
        .msg_control = control,
        .msg_controllen = sizeof(control),
    };
    if (sendmsg(send_fd, &message, 0) != -1 || errno != EINVAL) return 50;
    struct cmsghdr unsupported = {.cmsg_len = CMSG_LEN(0), .cmsg_level = SOL_SOCKET, .cmsg_type = 123};
    memcpy(control, &unsupported, sizeof(unsupported));
    if (sendmsg(send_fd, &message, 0) != -1 || errno != EOPNOTSUPP) return 61;
    if (ready(receive_fd, POLLIN)) return 51;
    message.msg_control = NULL;
    message.msg_controllen = 0;
    outgoing[2].iov_base = (void *)1;
    if (sendmsg(send_fd, &message, 0) != -1 || errno != EFAULT) return 52;
    if (ready(receive_fd, POLLIN)) return 53;
    outgoing[2].iov_base = right;
    if (sendmsg(send_fd, &message, MSG_NOSIGNAL) != 10) return 54;

    char first[3] = {'?', '?', '?'}, rest[7];
    struct sockaddr_storage source;
    struct iovec incoming[] = {{first, sizeof(first)}, {(void *)1, sizeof(rest)}};
    message = (struct msghdr){
        .msg_name = &source,
        .msg_namelen = sizeof(source),
        .msg_iov = incoming,
        .msg_iovlen = 2,
        .msg_control = control,
        .msg_controllen = sizeof(control),
        .msg_flags = -1,
    };
    if (recvmsg(receive_fd, &message, 0) != -1 || errno != EFAULT) return 55;
    if (memcmp(first, "???", sizeof(first))) return 56;
    incoming[1].iov_base = rest;
    if (recvmsg(receive_fd, &message, MSG_PEEK) != 10) return 57;
    if (memcmp(first, "hel", sizeof(first)) || memcmp(rest, "loworld", sizeof(rest))) return 58;
    if (message.msg_namelen || message.msg_controllen || message.msg_flags) return 59;
    if (recvmsg(receive_fd, &message, 0) != 10 || ready(receive_fd, POLLIN)) return 60;
    return 0;
}

static int aliases(int fd, int peer) {
    int alias = dup(fd);
    if (alias < 0 || alias == fd || fcntl(alias, F_GETFD) != 0) return 20;
    if (fcntl(fd, F_GETFD) != FD_CLOEXEC || fcntl(alias, F_SETFL, 0)) return 21;
    if (fcntl(fd, F_GETFL) & O_NONBLOCK) return 22;
    int high = fcntl(alias, F_DUPFD_CLOEXEC, 9);
    if (high < 9 || fcntl(high, F_GETFD) != FD_CLOEXEC) return 23;
    int file = open("/lib/x86_64-linux-gnu/libc.so.6", O_RDONLY);
    if (file < 0 || dup3(alias, file, O_CLOEXEC) != file) return 24;
    struct stat info;
    if (fstat(file, &info) || !S_ISSOCK(info.st_mode) || fcntl(file, F_GETFD) != FD_CLOEXEC) return 25;
    if (dup2(alias, alias) != alias || dup3(alias, alias, 0) != -1 || errno != EINVAL) return 26;
    if (close(fd) || close(high) || close(file)) return 27;
    if (write(alias, "a", 1) != 1 || shutdown(alias, SHUT_WR)) return 28;
    if ((ready(peer, POLLIN | POLLRDHUP) & (POLLIN | POLLRDHUP)) != (POLLIN | POLLRDHUP)) return 29;
    char byte;
    if (read(peer, &byte, 1) != 1 || byte != 'a' || read(peer, &byte, 1) != 0) return 30;
    if (write(peer, "b", 1) != 1 || read(alias, &byte, 1) != 1 || byte != 'b') return 31;
    if (send(alias, "x", 1, MSG_NOSIGNAL) != -1 || errno != EPIPE) return 32;
    if (close(alias) || !(ready(peer, 0) & POLLHUP)) return 33;
    if (send(peer, "x", 1, MSG_NOSIGNAL) != -1 || errno != EPIPE) return 34;
    return close(peer) ? 35 : 0;
}

static int pressure(void) {
    enum { PAIRS = 126 }; // Three console descriptors and two descriptors per pair.
    int fds[PAIRS][2];
    // An invalid userspace address must leave all pair slots available.
    if (syscall(SYS_socketpair, AF_UNIX, SOCK_STREAM, 0, 1) != -1 || errno != EFAULT) return 40;
    for (unsigned i = 0; i < PAIRS; ++i) {
        if (socketpair(AF_UNIX, SOCK_STREAM | SOCK_NONBLOCK, 0, fds[i])) return 41;
    }
    int extra[2] = {-7, -7};
    if (socketpair(AF_UNIX, SOCK_STREAM, 0, extra) != -1 || errno != EMFILE || extra[0] != -7) return 42;
    char buffer[4096] = {0};
    if (write(fds[0][0], buffer, sizeof(buffer)) != sizeof(buffer)) return 43;
    if (write(fds[0][0], buffer, 1) != -1 || errno != EAGAIN || ready(fds[0][0], POLLOUT)) return 44;
    if (read(fds[0][1], buffer, 1) != 1 || !(ready(fds[0][0], POLLOUT) & POLLOUT)) return 45;
    if (close(fds[0][0]) || close(fds[0][1]) || socketpair(AF_UNIX, SOCK_STREAM, 0, extra)) return 46;
    // Leave these open to exercise release of all local pairs at process exit.
    return 0;
}

static int descriptor_pressure(void) {
    int file = open("/lib/x86_64-linux-gnu/libc.so.6", O_RDONLY);
    if (file < 0) return 73;
    enum { ALIASES = 252 };
    int aliases[ALIASES];
    for (unsigned i = 0; i < ALIASES; ++i) {
        if ((aliases[i] = dup(file)) < 0) return 74;
    }
    if (dup(file) != -1 || errno != EMFILE || close(aliases[ALIASES - 1])) return 75;
    int fds[2] = {-1, -1};
    if (socketpair(AF_UNIX, SOCK_STREAM, 0, fds) != -1 || errno != EMFILE || fds[0] != -1) return 76;
    if (dup(file) != aliases[ALIASES - 1]) return 77;
    for (unsigned i = 0; i < ALIASES; ++i) {
        if (close(aliases[i])) return 78;
    }
    return close(file) ? 79 : 0;
}

int main(void) {
    int result = executable_path();
    if (result == 0) result = session_home();
    if (result == 0) result = resource_limits();
    if (result == 0) result = packet_pairs();
    if (result == 0) result = wakeup_descriptors();
    if (result == 0) result = null_device();
    if (result == 0) result = standard_streams();
    if (result == 0) result = shared_memory_file();
    if (result == 0) result = memory_file_capacity();
    if (result == 0) result = archive_directory();
    if (result == 0) result = large_session_file();
    if (result == 0) result = replace_session_file();
    if (result == 0) result = descriptor_rights();
    if (result == 0) result = pathname_socket();
    if (result == 0) result = epoll_descriptors();
    if (result == 0) result = file_aliases();
    if (result == 0) result = descriptor_pressure();
    if (result != 0) return result;
    int fds[2];
    if (socketpair(AF_UNIX, SOCK_STREAM | SOCK_NONBLOCK | SOCK_CLOEXEC, 0, fds)) return 1;
    int domain = 0;
    socklen_t size = sizeof(domain);
    if (getsockopt(fds[0], SOL_SOCKET, SO_DOMAIN, &domain, &size) || domain != AF_UNIX) return 2;
    result = wrapped_queue(fds[0], fds[1]);
    if (result == 0) result = messages(fds[0], fds[1]);
    if (result == 0) result = aliases(fds[0], fds[1]);
    if (result == 0) result = pressure();
    if (result == 0) puts("Native Unix socket pairs completed IPC");
    return result;
}
