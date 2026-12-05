#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <pthread.h>
#include <sched.h>
#include <signal.h>
#include <stdatomic.h>
#include <stdint.h>
#include <stdio.h>
#include <sys/eventfd.h>
#include <sys/socket.h>
#include <sys/syscall.h>
#include <time.h>
#include <ucontext.h>
#include <unistd.h>

static _Thread_local int local = 5;
static pthread_mutex_t mutex = PTHREAD_MUTEX_INITIALIZER;
static pthread_cond_t condition = PTHREAD_COND_INITIALIZER;
static int finished;

static void *worker(void *argument) {
    local += *(int *)argument;
    if (pthread_mutex_lock(&mutex)) return NULL;
    finished = 1;
    if (pthread_cond_signal(&condition) || pthread_mutex_unlock(&mutex)) return NULL;
    // Let the parent enter join before this thread clears its TID on exit.
    if (sched_yield()) return NULL;
    return (void *)(intptr_t)local;
}

static void *wake_poller(void *argument) {
    int fd = *(int *)argument;
    const struct timespec wait = {.tv_sec = 2, .tv_nsec = 250000000};
    return nanosleep(&wait, NULL) || eventfd_write(fd, 2) ? NULL : argument;
}

static int thread_poll(void) {
    int fd = eventfd(0, EFD_NONBLOCK | EFD_CLOEXEC);
    pthread_t thread;
    if (fd < 0 || pthread_create(&thread, NULL, wake_poller, &fd)) return 16;
    struct pollfd entry = {.fd = fd, .events = POLLIN};
    struct timespec timeout = {.tv_sec = 5};
    if (ppoll(&entry, 1, &timeout, NULL) != 1 || entry.revents != POLLIN) return 17;
    void *result;
    if (pthread_join(thread, &result) || result != &fd) return 18;
    eventfd_t count;
    if (eventfd_read(fd, &count) || count != 2) return 19;
    timeout = (struct timespec){.tv_nsec = 10000000};
    if (ppoll(&entry, 1, &timeout, NULL) || entry.revents || close(fd)) return 20;
    timeout.tv_nsec = 1000000000;
    if (syscall(SYS_ppoll, NULL, 0, &timeout, NULL, 8) != -1 || errno != EINVAL) return 21;
    return 0;
}

static void *produce_byte(void *argument) {
    const int fd = *(int *)argument;
    const struct timespec wait = {.tv_sec = 2, .tv_nsec = 250000000};
    if (nanosleep(&wait, NULL) || write(fd, "v", 1) != 1) return NULL;
    return argument;
}

static void *replace_reader(void *argument) {
    const int fd = *(int *)argument;
    const struct timespec wait = {.tv_nsec = 10000000};
    if (nanosleep(&wait, NULL) || close(fd)) return NULL;
    return open("/dev/null", O_RDONLY) == fd ? argument : NULL;
}

static int blocking_io(void) {
    int pair[2];
    pthread_t worker;
    void *result;
    char letter;
    if (socketpair(AF_UNIX, SOCK_STREAM, 0, pair) ||
        pthread_create(&worker, NULL, produce_byte, &pair[1])) return 38;
    if (recv(pair[0], &letter, 1, 0) != 1 || letter != 'v' ||
        pthread_join(worker, &result) || result != &pair[1]) return 39;
    if (recv(pair[0], &letter, 1, MSG_DONTWAIT) != -1 || errno != EAGAIN) return 40;
    if (pthread_create(&worker, NULL, replace_reader, &pair[0])) return 41;
    if (read(pair[0], &letter, 1) != -1 || errno != EBADF ||
        pthread_join(worker, &result) || result != &pair[0]) return 42;
    return close(pair[0]) || close(pair[1]) ? 43 : 0;
}

static void *interrupt_peer(void *argument) {
    atomic_store_explicit((atomic_int *)argument, 1, memory_order_release);
    return argument;
}

static int timer_preemption(void) {
    atomic_int ready = 0;
    pthread_t thread;
    void *result;
    if (pthread_create(&thread, NULL, interrupt_peer, &ready)) return 44;
    while (!atomic_load_explicit(&ready, memory_order_acquire)) {
        __asm__ volatile("pause");
    }
    if (pthread_join(thread, &result) || result != &ready) return 45;
    return 0;
}

static volatile sig_atomic_t delivered;

static void catch_signal(int signo, siginfo_t *info, void *context) {
    if (info->si_signo != signo) { delivered = -1; return; }
    if (signo == SIGILL) {
        ucontext_t *uc = context;
        uc->uc_mcontext.gregs[REG_RIP] += 2; // Resume after UD2.
    } else if (info->si_pid != getpid() || info->si_uid != getuid() || info->si_code != SI_TKILL) {
        delivered = -2;
        return;
    }
    delivered = signo;
}

static int signals(void) {
    struct sigaction action = {.sa_sigaction = catch_signal, .sa_flags = SA_SIGINFO};
    struct sigaction previous;
    sigemptyset(&action.sa_mask);
    if (sigaction(SIGBUS, &action, &previous) || previous.sa_handler != SIG_DFL) return 24;
    sigset_t mask;
    sigemptyset(&mask);
    sigaddset(&mask, SIGBUS);
    if (pthread_sigmask(SIG_BLOCK, &mask, NULL) || raise(SIGBUS) || delivered) return 25;
    if (pthread_sigmask(SIG_UNBLOCK, &mask, NULL) || delivered != SIGBUS) return 26;
    if (sigaction(SIGILL, &action, NULL)) return 27;
    asm volatile("ud2" ::: "memory");
    if (delivered != SIGILL || sigaction(SIGBUS, &previous, NULL)) return 28;
    return 0;
}

int main(void) {
    pthread_attr_t attributes;
    void *stack_base;
    size_t stack_size;
    if (pthread_getattr_np(pthread_self(), &attributes) ||
        pthread_attr_getstack(&attributes, &stack_base, &stack_size) ||
        pthread_attr_destroy(&attributes)) return 22;
    uintptr_t local_address = (uintptr_t)&stack_size;
    if (stack_size != 64 * 4096 || local_address < (uintptr_t)stack_base ||
        local_address - (uintptr_t)stack_base >= stack_size) return 23;
    for (int value = 18; value < 21; ++value) {
        pthread_t thread;
        void *result;
        if (pthread_mutex_lock(&mutex)) return 10;
        finished = 0;
        int error = pthread_create(&thread, NULL, worker, &value);
        if (error) {
            printf("pthread_create returned %d\n", error);
            return 11;
        }
        if (sched_yield()) return 12;
        // The worker must first wait on the mutex held by this thread. The
        // condition wait releases it, then the worker wakes this thread.
        while (!finished) {
            if (pthread_cond_wait(&condition, &mutex)) return 13;
        }
        if (pthread_mutex_unlock(&mutex)) return 14;
        error = pthread_join(thread, &result);
        if (error || (intptr_t)result != value + 5 || local != 5) return 15;
    }
    int poll_result = thread_poll();
    if (poll_result != 0) return poll_result;
    int signal_result = signals();
    if (signal_result != 0) return signal_result;
    int blocking_result = blocking_io();
    if (blocking_result != 0) return blocking_result;
    int preemption_result = timer_preemption();
    if (preemption_result != 0) return preemption_result;
    puts("Native poll and blocking I/O waited for peers beyond two seconds");
    puts("Native pthread create, mutex, condition, and join passed");
    return 0;
}
