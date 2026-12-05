#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/auxv.h>
#include <sys/syscall.h>
#include <unistd.h>

static const char executable[] = "/span/apps/hello-exec";
static volatile int previous_image;

static void handler(int signal) {
    (void)signal;
}

static int after_exec(int argc, char **argv) {
    const char *token = getenv("TEST_TOKEN");
    if (argc != 3 || strcmp(argv[0], "from execve") || strcmp(argv[1], "two words") ||
        argv[2][0] || !token || strcmp(token, "violet") || getenv("HOME") || previous_image) return 20;
    if (getpid() != 1 || strcmp((const char *)getauxval(AT_EXECFN), executable)) return 21;
    uintptr_t gs = 1;
    if (syscall(SYS_arch_prctl, 0x1004, &gs) || gs) return 25;
    if (fcntl(8, F_GETFD) != 0 || fcntl(9, F_GETFD) != -1 || errno != EBADF) return 22;
    char data[2];
    if (read(8, data, sizeof(data)) != sizeof(data) || memcmp(data, "LF", sizeof(data))) return 23;
    struct sigaction action;
    sigset_t mask;
    if (sigaction(SIGUSR1, NULL, &action) || action.sa_handler != SIG_DFL ||
        sigaction(SIGUSR2, NULL, &action) || action.sa_handler != SIG_IGN ||
        sigprocmask(SIG_SETMASK, NULL, &mask) || sigismember(&mask, SIGUSR1) != 1) return 24;
    puts("Native execve replaced the image and preserved only inherited descriptors");
    return 0;
}

int main(int argc, char **argv) {
    if (argc > 1) return after_exec(argc, argv);

    int fd = open(executable, O_RDONLY);
    if (fd < 0 || lseek(fd, 2, SEEK_SET) != 2 ||
        dup2(fd, 8) != 8 || dup3(fd, 9, O_CLOEXEC) != 9 || close(fd)) return 10;
    struct sigaction action = { .sa_handler = handler };
    if (sigaction(SIGUSR1, &action, NULL)) return 11;
    action.sa_handler = SIG_IGN;
    if (sigaction(SIGUSR2, &action, NULL)) return 12;
    sigset_t mask;
    sigemptyset(&mask);
    sigaddset(&mask, SIGUSR1);
    if (sigprocmask(SIG_BLOCK, &mask, NULL)) return 13;

    char *arguments[] = {"from execve", "two words", "", NULL};
    char *environment[] = {"TEST_TOKEN=violet", NULL};
    if (execve("/span/apps/readme.txt", arguments, environment) != -1 || errno != ENOEXEC ||
        fcntl(9, F_GETFD) != FD_CLOEXEC) return 14;
    if (syscall(SYS_execve, executable, 1, environment) != -1 || errno != EFAULT) return 15;
    char *too_many[66] = {0};
    for (int index = 0; index < 65; ++index) too_many[index] = "";
    if (execve(executable, too_many, environment) != -1 || errno != E2BIG) return 16;

    previous_image = 61;
    if (syscall(SYS_arch_prctl, 0x1001, &previous_image)) return 18;
    execve(executable, arguments, environment);
    return 17;
}
