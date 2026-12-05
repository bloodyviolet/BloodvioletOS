#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <pthread.h>
#include <sched.h>
#include <stdint.h>
#include <stdio.h>
#include <sys/mman.h>
#include <sys/syscall.h>
#include <sys/wait.h>
#include <unistd.h>

static int exited(pid_t pid, unsigned code) {
    int status;
    return waitpid(pid, &status, 0) == pid && WIFEXITED(status) && WEXITSTATUS(status) == code;
}

static void *worker(void *argument) {
    pthread_mutex_t *gate = argument;
    if (pthread_mutex_lock(gate) || pthread_mutex_unlock(gate)) return NULL;
    return argument;
}

static int aggregate_threads(void) {
    enum { GROUPS = 3, WORKERS = 44 };
    int reports[2], release[2];
    pid_t groups[GROUPS];
    if (pipe(reports) || pipe(release)) return 30;
    for (unsigned group = 0; group < GROUPS; group++) {
        groups[group] = fork();
        if (groups[group] < 0) return 31;
        if (groups[group] != 0) continue;
        close(reports[0]);
        close(release[1]);
        pthread_mutex_t gate = PTHREAD_MUTEX_INITIALIZER;
        pthread_t workers[WORKERS];
        if (pthread_mutex_lock(&gate)) _exit(32);
        for (unsigned index = 0; index < WORKERS; index++) {
            if (pthread_create(&workers[index], NULL, worker, &gate)) {
                write(reports[1], "e", 1);
                _exit(33);
            }
        }
        char byte;
        if (write(reports[1], "r", 1) != 1 || read(release[0], &byte, 1) != 1 ||
            byte != 'x' || pthread_mutex_unlock(&gate)) _exit(34);
        for (unsigned index = 0; index < WORKERS; index++) {
            void *result;
            if (pthread_join(workers[index], &result) || result != &gate) _exit(35);
        }
        _exit(0);
    }
    close(reports[1]);
    close(release[0]);
    for (unsigned group = 0; group < GROUPS; group++) {
        char report;
        if (read(reports[0], &report, 1) != 1 || report != 'r') return 36;
    }
    if (write(release[1], "xxx", GROUPS) != GROUPS) return 37;
    for (unsigned group = 0; group < GROUPS; group++) {
        if (!exited(groups[group], 0)) return 38;
    }
    if (close(reports[0]) || close(release[1])) return 39;
    puts("Native Linux held 136 live threads across four processes");
    return 0;
}

static int record_locks(void) {
    const char path[] = "/home/span/fork-record-locks";
    int fd = open(path, O_CREAT | O_TRUNC | O_RDWR, 0600);
    int alias = fd < 0 ? -1 : dup(fd);
    int to_child[2], to_parent[2];
    if (alias < 0 || ftruncate(fd, 64) || pipe(to_child) || pipe(to_parent)) return 80;

    struct flock lock = {.l_type = F_WRLCK, .l_whence = SEEK_SET, .l_start = 10, .l_len = 20};
    if (fcntl(fd, F_SETLK, &lock)) return 81;
    lock = (struct flock){.l_type = F_UNLCK, .l_whence = SEEK_END, .l_start = -45, .l_len = -5};
    if (fcntl(fd, F_SETLK, &lock)) return 82; // Leaves [10, 14) and [19, 30).
    pid_t child = fork();
    if (child < 0) return 83;
    if (!child) {
        close(to_child[1]);
        close(to_parent[0]);
        lock = (struct flock){.l_type = F_WRLCK, .l_whence = SEEK_SET, .l_start = 12, .l_len = 1};
        if (fcntl(fd, F_GETLK, &lock) || lock.l_type != F_WRLCK || lock.l_pid != getppid() ||
            lock.l_start != 10 || lock.l_len != 4) _exit(84);
        if (fcntl(fd, F_SETLK, &lock) != -1 || errno != EAGAIN) _exit(85);
        lock = (struct flock){.l_type = F_RDLCK, .l_whence = SEEK_SET, .l_start = 14, .l_len = 5};
        if (fcntl(fd, F_SETLK, &lock) || write(to_parent[1], "r", 1) != 1) _exit(86);
        char release;
        if (read(to_child[0], &release, 1) != 1 || release != 'g') _exit(87);
        lock = (struct flock){.l_type = F_WRLCK, .l_whence = SEEK_SET, .l_start = 10, .l_len = 20};
        if (fcntl(fd, F_SETLK, &lock)) _exit(88);
        _exit(0);
    }

    close(to_child[0]);
    close(to_parent[1]);
    char ready;
    if (read(to_parent[0], &ready, 1) != 1 || ready != 'r') return 89;
    lock = (struct flock){.l_type = F_WRLCK, .l_whence = SEEK_SET, .l_start = 14, .l_len = 1};
    if (fcntl(fd, F_GETLK, &lock) || lock.l_type != F_RDLCK || lock.l_pid != child ||
        lock.l_start != 14 || lock.l_len != 5) return 90;
    if (close(alias) || write(to_child[1], "g", 1) != 1 || !exited(child, 0)) return 91;
    lock = (struct flock){.l_type = F_WRLCK, .l_whence = SEEK_SET};
    if (fcntl(fd, F_SETLK, &lock) || close(fd) || close(to_child[1]) ||
        close(to_parent[0]) || unlink(path)) return 92;
    puts("Native record-lock owners, split ranges, and close cleanup passed");
    return 0;
}

int main(void) {
    const size_t page = 4096, bytes = 16 * 1024 * 1024;
    volatile unsigned char *private = mmap(NULL, bytes, PROT_READ | PROT_WRITE,
                                           MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    volatile unsigned char *reserve = mmap(NULL, page, PROT_NONE,
                                           MAP_PRIVATE | MAP_ANONYMOUS, -1, 0);
    int fd = memfd_create("shared across fork", 0);
    if (private == MAP_FAILED || reserve == MAP_FAILED || fd < 0 || ftruncate(fd, page)) return 10;
    volatile unsigned char *shared = mmap(NULL, page, PROT_READ | PROT_WRITE, MAP_SHARED, fd, 0);
    if (shared == MAP_FAILED || close(fd)) return 11;
    int file = open("/span/apps/hello-fork", O_RDONLY);
    if (file < 0) return 12;
    private[0] = 41;
    private[page] = 42;
    private[bytes - 1] = 43;
    shared[0] = 44;
    if (mprotect((void *)(private + page), page, PROT_READ)) return 13;

    const unsigned flags = CLONE_CHILD_SETTID | CLONE_CHILD_CLEARTID | SIGCHLD;
    int child_tid = -1;
    if (syscall(SYS_clone, flags, 0, 0, 1, 0) != -1 || errno != EFAULT) return 14;
    pid_t child = syscall(SYS_clone, flags, 0, 0, &child_tid, 0);
    if (child < 0) return 15;
    if (child == 0) {
        pid_t self = getpid();
        if (self <= 1 || getppid() != 1 || child_tid != self ||
            private[0] != 41 || private[page] != 42 || private[bytes - 1] != 43 || shared[0] != 44) _exit(20);
        if (read(file, (void *)private, 1) != 1 || private[0] != 0x7f ||
            mprotect((void *)(private + page), page, PROT_READ | PROT_WRITE) ||
            mprotect((void *)reserve, page, PROT_READ | PROT_WRITE) || reserve[0] != 0) _exit(21);
        private[page] = 51;
        private[bytes - 1] = 52;
        reserve[0] = 53;
        shared[0] = 54;
        pid_t grandchild = fork();
        if (grandchild < 0) _exit(22);
        if (grandchild == 0) {
            if (getppid() != self || private[page] != 51 || reserve[0] != 53 || shared[0] != 54) _exit(23);
            private[page] = 61;
            shared[0] = 62;
            _exit(24);
        }
        if (!exited(grandchild, 24) || private[page] != 51 || shared[0] != 62) _exit(25);
        _exit(26);
    }

    if (child_tid != -1 || !exited(child, 26) || child_tid != -1 ||
        private[0] != 41 || private[page] != 42 || private[bytes - 1] != 43 || shared[0] != 62) return 16;
    if (mprotect((void *)reserve, page, PROT_READ | PROT_WRITE) || reserve[0]) return 17;
    char byte;
    if (read(file, &byte, 1) != 1 || byte != 'E' || close(file) ||
        munmap((void *)private, bytes) || munmap((void *)reserve, page) ||
        munmap((void *)shared, page)) return 18;
    pid_t pending[12];
    for (unsigned i = 0; i < sizeof(pending) / sizeof(pending[0]); ++i) {
        pending[i] = fork();
        if (pending[i] < 0) return 27;
        if (pending[i] == 0) _exit((int)i);
    }
    for (unsigned i = 0; i < sizeof(pending) / sizeof(pending[0]); ++i) {
        if (!exited(pending[i], i)) return 28;
    }
    int result = aggregate_threads();
    if (result) return result;
    result = record_locks();
    if (result) return result;
    puts("Native fork preserved copy-on-write, shared frames, TID stores, and nested waits");
    return 0;
}
