#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <linux/futex.h>
#include <sched.h>
#include <stdatomic.h>
#include <stdint.h>
#include <stdio.h>
#include <string.h>
#include <sys/resource.h>
#include <sys/sysinfo.h>
#include <sys/syscall.h>
#include <sys/utsname.h>
#include <unistd.h>

static const int shared = CLONE_VM | CLONE_FS | CLONE_FILES | CLONE_SIGHAND | CLONE_THREAD;
enum { WORKERS = 255 };
static _Alignas(16) unsigned char stacks[WORKERS + 1][8192];

struct Trial {
    uint64_t tls;
    uint64_t gs;
    uint64_t child_gs;
    int fd;
    int parent_tid;
    atomic_int clear_tid;
    atomic_int phase;
    int failure;
};

// The child has independent TLS. Avoid libc calls from its callback.
static long raw(long number, long a, long b, long c) {
    asm volatile("syscall" : "+a"(number) : "D"(a), "S"(b), "d"(c) : "rcx", "r11", "cc", "memory");
    return number;
}

static int yield_preserves(uint64_t marker) {
    long result = SYS_sched_yield;
    uint64_t integer, vector;
    asm volatile("movq %[marker], %%r12\n"
                 "movq %[marker], %%xmm15\n"
                 "syscall\n"
                 "movq %%r12, %[integer]\n"
                 "movq %%xmm15, %[vector]"
                 : "+a"(result), [integer] "=r"(integer), [vector] "=r"(vector)
                 : [marker] "r"(marker)
                 : "rcx", "r11", "r12", "xmm15", "cc", "memory");
    return result == 0 && integer == marker && vector == marker;
}

static int child(void *arg) {
    struct Trial *trial = arg;
    uintptr_t fs = 0;
    uint64_t cookie;
    asm volatile("movq %%fs:0, %0" : "=r"(cookie));
    if (cookie != trial->tls || raw(SYS_arch_prctl, 0x1003, (long)&fs, 0) || fs != (uintptr_t)&trial->tls)
        trial->failure = 1;
    asm volatile("movq %%gs:0, %0" : "=r"(cookie));
    if (cookie != trial->gs || raw(SYS_arch_prctl, 0x1001, (long)&trial->child_gs, 0))
        trial->failure = 6;
    if (raw(SYS_gettid, 0, 0, 0) != trial->parent_tid || raw(SYS_getpid, 0, 0, 0) != 1)
        trial->failure = 2;
    char first = 0;
    if (raw(SYS_read, trial->fd, (long)&first, 1) != 1 || first != '\x7f') trial->failure = 3;
    trial->phase = 1;
    do {
        if (!yield_preserves(0x1952411141951234)) trial->failure = 4;
    } while (trial->phase == 1);
    asm volatile("movq %%fs:0, %0" : "=r"(cookie));
    if (cookie != trial->tls) trial->failure = 5;
    asm volatile("movq %%gs:0, %0" : "=r"(cookie));
    if (cookie != trial->child_gs) trial->failure = 7;
    trial->phase = 3;
    return trial->failure;
}

struct Workers {
    atomic_int start;
    atomic_int ran;
};

static int add_one(void *arg) {
    struct Workers *workers = arg;
    while (!workers->start) sched_yield();
    ++workers->ran;
    return 0;
}

static void wait_for_exit(atomic_int *tid) {
    while (*tid) sched_yield();
}

struct FutexTest {
    int value;
    atomic_int result;
};

static int wake_with_mask(void *arg) {
    struct FutexTest *test = arg;
    int operation = FUTEX_WAKE_BITSET | FUTEX_PRIVATE_FLAG;
    if (syscall(SYS_futex, &test->value, operation, 1, NULL, NULL, 1) != 0) test->result = 1;
    if (syscall(SYS_futex, &test->value, operation, 0, NULL, NULL, 2) != 0) test->result = 2;
    long woke;
    do {
        woke = syscall(SYS_futex, &test->value, operation, 1, NULL, NULL, 2);
        if (woke == 0) sched_yield();
    } while (woke == 0);
    return woke == 1 ? 0 : 3;
}

int main(void) {
    cpu_set_t cpus;
    if (sched_getaffinity(0, sizeof(cpus), &cpus) || CPU_COUNT(&cpus) != 1 || !CPU_ISSET(0, &cpus)) return 30;
    struct sysinfo info;
    if (sysinfo(&info) || info.procs != 1 || info.mem_unit != 1 ||
        info.totalram <= 30 * 1024 * 1024 || info.freeram >= info.totalram) return 31;
    struct utsname system;
    if (uname(&system) || strcmp(system.sysname, "BloodvioletOS") || strcmp(system.machine, "x86_64")) return 32;
    uid_t real, effective, saved;
    if (getresuid(&real, &effective, &saved) || real != getuid() || real != effective || real != saved) return 33;
    errno = 0;
    if (getpriority(PRIO_PROCESS, 0) != 0 || errno) return 34;
    unsigned char random[8];
    if (syscall(SYS_getrandom, random, sizeof(random), 4) != sizeof(random)) return 35;
    if (syscall(SYS_getpid) != 1 || syscall(SYS_gettid) != 1) return 10;
    uintptr_t main_fs = 0, resumed_fs = 0;
    if (syscall(SYS_arch_prctl, 0x1003, &main_fs) || !main_fs) return 11;
    struct Trial trial = {.tls = 0x4242424242424242, .clear_tid = -1};
    trial.fd = open("/lib/x86_64-linux-gnu/libc.so.6", O_RDONLY);
    if (trial.fd < 0) return 12;
    trial.gs = 0x69259d123451bc07;
    trial.child_gs = 0x7aa32f29994cb995;
    if (syscall(SYS_arch_prctl, 0x1001, &trial.gs)) return 36;
    void *stack = stacks[0] + sizeof(stacks[0]);
    if (clone(child, stack, shared | CLONE_PARENT_SETTID, &trial, (void *)1, NULL, NULL) != -1 || errno != EFAULT)
        return 13;
    if (clone(child, stack, CLONE_THREAD, &trial) != -1 || errno != EINVAL) return 14;
    const int flags = shared | CLONE_SETTLS | CLONE_PARENT_SETTID | CLONE_CHILD_CLEARTID;
    int tid = clone(child, stack, flags, &trial, &trial.parent_tid, &trial.tls, &trial.clear_tid);
    if (tid != 2 || trial.parent_tid != tid || trial.clear_tid != -1) return 15;
    do {
        if (!yield_preserves(0xaabbccddeeff4400)) return 16;
    } while (trial.phase == 0);
    if (trial.phase != 1) return 16;
    if (syscall(SYS_arch_prctl, 0x1003, &resumed_fs) || resumed_fs != main_fs || syscall(SYS_gettid) != 1) return 17;
    char second = 0;
    if (read(trial.fd, &second, 1) != 1 || second != 'E' || close(trial.fd)) return 18;
    trial.phase = 2;
    do {
        if (!yield_preserves(0x2134567876543210)) return 19;
    } while (trial.clear_tid);
    if (trial.phase != 3 || trial.failure) return 19;
    uintptr_t gs = 0;
    if (syscall(SYS_arch_prctl, 0x1004, &gs) || gs != (uintptr_t)&trial.gs) return 37;

    struct Workers workers = {0};
    atomic_int cleared[WORKERS];
    for (unsigned i = 0; i < WORKERS; ++i) {
        cleared[i] = -1;
        if (clone(add_one, stacks[i] + sizeof(stacks[i]), shared | CLONE_CHILD_CLEARTID,
                  &workers, NULL, NULL, &cleared[i]) != (int)i + 3) return 20;
    }
    // glibc writes the callback and argument before entering clone, even when
    // the kernel rejects it. Keep those writes off every live worker's stack.
    void *unused = stacks[WORKERS] + sizeof(stacks[WORKERS]);
    if (clone(add_one, unused, shared, &workers) != -1 || errno != EAGAIN || workers.ran) return 21;
    workers.start = 1;
    for (unsigned i = 0; i < WORKERS; ++i) wait_for_exit(&cleared[i]);
    if (workers.ran != WORKERS) return 22;
    cleared[0] = -1;
    if (clone(add_one, stack, shared | CLONE_CHILD_CLEARTID,
              &workers, NULL, NULL, &cleared[0]) != 3 + WORKERS) return 23;
    wait_for_exit(&cleared[0]);
    if (workers.ran != WORKERS + 1) return 23;

    struct FutexTest test = {.value = 1};
    int wait = FUTEX_WAIT_BITSET | FUTEX_PRIVATE_FLAG;
    if (syscall(SYS_futex, &test.value, wait, 0, NULL, NULL, 2) != -1 || errno != EAGAIN) return 25;
    if (syscall(SYS_futex, &test.value, wait, 1, NULL, NULL, 0) != -1 || errno != EINVAL) return 26;
    if (syscall(SYS_futex, (char *)&test.value + 1, wait, 1, NULL, NULL, 2) != -1 || errno != EINVAL) return 27;
    if (syscall(SYS_futex, &test.value, wait, 1, NULL, NULL, 2) != -1 || errno != EDEADLK) return 28;
    cleared[0] = -1;
    if (clone(wake_with_mask, stack, shared | CLONE_CHILD_CLEARTID,
              &test, NULL, NULL, &cleared[0]) != 4 + WORKERS) return 29;
    if (syscall(SYS_futex, &test.value, wait, 1, NULL, NULL, 2)) return 30;
    wait_for_exit(&cleared[0]);
    if (test.result != 0) return 30;
    // Leave one suspended to exercise cleanup when libc calls exit_group.
    workers.start = 0;
    if (clone(add_one, stack, shared, &workers) != 5 + WORKERS) return 24;
    puts("Native Linux threads resumed with isolated TLS and registers");
    return 0;
}
