#define _GNU_SOURCE
#include <errno.h>
#include <linux/futex.h>
#include <pthread.h>
#include <stdint.h>
#include <stdio.h>
#include <sys/syscall.h>
#include <sys/time.h>
#include <time.h>
#include <unistd.h>

enum { NANOS = 1000000000 };

static int64_t nanos(struct timespec value) {
    return (int64_t)value.tv_sec * NANOS + value.tv_nsec;
}

static struct timespec add_ns(struct timespec value, long amount) {
    value.tv_nsec += amount;
    value.tv_sec += value.tv_nsec / NANOS;
    value.tv_nsec %= NANOS;
    return value;
}

static int clocks(void) {
    struct timespec resolution, mono, uptime, real, coarse;
    if (clock_getres(CLOCK_MONOTONIC, &resolution) || nanos(resolution) != 10000000) return 10;
    if (clock_getres(CLOCK_MONOTONIC, NULL)) return 11;
    if (clock_gettime(CLOCK_MONOTONIC, &mono) || clock_gettime(CLOCK_BOOTTIME, &uptime) ||
        nanos(uptime) < nanos(mono)) return 12;
    if (clock_gettime(CLOCK_REALTIME, &real) || real.tv_sec < TEST_EPOCH || real.tv_sec > TEST_EPOCH + 45)
        return 13;
    if (clock_gettime(CLOCK_REALTIME_COARSE, &coarse) || nanos(coarse) < nanos(real)) return 14;
    struct timeval tv;
    if (gettimeofday(&tv, NULL) || tv.tv_sec < real.tv_sec || (unsigned long)tv.tv_usec >= 1000000)
        return 15;
    time_t via_time = 0;
    time_t returned = time(&via_time);
    if (returned != via_time || via_time < real.tv_sec || via_time > real.tv_sec + 1) return 16;
    if (syscall(SYS_clock_gettime, CLOCK_MONOTONIC, 1) != -1 || errno != EFAULT) return 17;
    if (syscall(SYS_clock_gettime, 12345, &mono) != -1 || errno != EINVAL) return 18;
    return 0;
}

static int single_thread_wait(void) {
    int word = 7;
    struct timespec before, after, timeout = {.tv_nsec = 40000000};
    struct timespec bad = {.tv_nsec = NANOS};
    int relative = FUTEX_WAIT | FUTEX_PRIVATE_FLAG;
    int absolute = FUTEX_WAIT_BITSET | FUTEX_PRIVATE_FLAG;
    if (syscall(SYS_futex, &word, relative, 7, &bad, NULL, 0) != -1 || errno != EINVAL) return 20;
    if (syscall(SYS_futex, &word, relative, 7, 1, NULL, 0) != -1 || errno != EFAULT) return 21;
    if (syscall(SYS_futex, &word, relative, 8, &timeout, NULL, 0) != -1 || errno != EAGAIN) return 22;
    if (clock_gettime(CLOCK_MONOTONIC, &before)) return 23;
    if (syscall(SYS_futex, &word, relative, 7, &timeout, NULL, 0) != -1 || errno != ETIMEDOUT) return 24;
    if (clock_gettime(CLOCK_MONOTONIC, &after) || nanos(after) - nanos(before) < nanos(timeout)) return 25;
    timeout = add_ns(after, 35000000);
    if (syscall(SYS_futex, &word, absolute, 7, &timeout, NULL, FUTEX_BITSET_MATCH_ANY) != -1 ||
        errno != ETIMEDOUT) return 26;
    if (clock_gettime(CLOCK_MONOTONIC, &after) || nanos(after) < nanos(timeout)) return 27;
    if (syscall(SYS_futex, &word, absolute, 7, &before, NULL, FUTEX_BITSET_MATCH_ANY) != -1 ||
        errno != ETIMEDOUT) return 28;
    return 0;
}

static void *wake(void *argument) {
    long count = syscall(SYS_futex, argument, FUTEX_WAKE | FUTEX_PRIVATE_FLAG, 1, NULL, NULL, 0);
    return (void *)(intptr_t)count;
}

static int timed_pthread(void) {
    pthread_t worker;
    void *result = NULL;
    int word = 0;
    struct timespec target, actual;
    if (pthread_create(&worker, NULL, wake, &word)) return 30;
    if (clock_gettime(CLOCK_MONOTONIC, &target)) return 31;
    target = add_ns(target, 500000000);
    if (syscall(SYS_futex, &word, FUTEX_WAIT_BITSET | FUTEX_PRIVATE_FLAG, 0, &target, NULL,
                FUTEX_BITSET_MATCH_ANY)) return 32;
    if (clock_gettime(CLOCK_MONOTONIC, &actual) || nanos(actual) >= nanos(target)) return 33;
    if (pthread_join(worker, &result) || (intptr_t)result != 1) return 34;

    pthread_mutex_t mutex = PTHREAD_MUTEX_INITIALIZER;
    pthread_cond_t condition = PTHREAD_COND_INITIALIZER;
    if (pthread_mutex_lock(&mutex) || clock_gettime(CLOCK_REALTIME, &target)) return 35;
    target = add_ns(target, 35000000);
    if (pthread_cond_timedwait(&condition, &mutex, &target) != ETIMEDOUT) return 36;
    if (clock_gettime(CLOCK_REALTIME, &actual) || nanos(actual) < nanos(target)) return 37;
    if (pthread_mutex_unlock(&mutex) || pthread_cond_destroy(&condition) || pthread_mutex_destroy(&mutex))
        return 38;
    return 0;
}

static void *finish(void *argument) {
    return argument;
}

static int sleep_calls(void) {
    struct timespec interval = {.tv_nsec = 25000000};
    struct timespec before, after;
    if (syscall(SYS_nanosleep, 1, NULL) != -1 || errno != EFAULT) return 40;
    if (clock_nanosleep(CLOCK_MONOTONIC, 2, &interval, NULL) != EINVAL) return 41;
    if (clock_gettime(CLOCK_MONOTONIC, &before) || syscall(SYS_nanosleep, &interval, NULL) ||
        clock_gettime(CLOCK_MONOTONIC, &after) || nanos(after) - nanos(before) < nanos(interval))
        return 42;
    if (clock_nanosleep(CLOCK_MONOTONIC, TIMER_ABSTIME, &before, NULL)) return 43;

    pthread_t worker;
    void *result;
    if (pthread_create(&worker, NULL, finish, &interval)) return 44;
    if (clock_gettime(CLOCK_BOOTTIME, &before)) return 45;
    struct timespec target = add_ns(before, 35000000);
    if (clock_nanosleep(CLOCK_BOOTTIME, TIMER_ABSTIME, &target, NULL)) return 46;
    if (clock_gettime(CLOCK_BOOTTIME, &after) || nanos(after) < nanos(target)) return 47;
    if (pthread_join(worker, &result) || result != &interval) return 48;

    if (clock_gettime(CLOCK_MONOTONIC, &before) || nanosleep(&interval, NULL) ||
        clock_gettime(CLOCK_MONOTONIC, &after) || nanos(after) - nanos(before) < nanos(interval))
        return 49;
    return 0;
}

static int sustained_cpu(void) {
    struct timespec begin, now;
    if (clock_gettime(CLOCK_MONOTONIC, &begin)) return 46;
    do {
        for (unsigned i = 0; i < 100000; ++i)
            __asm__ volatile("pause");
        if (clock_gettime(CLOCK_MONOTONIC, &now)) return 47;
    } while (nanos(now) - nanos(begin) < 2300000000);
    puts("Native Linux ran for over two seconds without a CPU cutoff");
    return 0;
}

int main(void) {
    int result = clocks();
    if (result == 0) result = single_thread_wait();
    if (result == 0) result = timed_pthread();
    if (result == 0) result = sleep_calls();
    if (result == 0) result = sustained_cpu();
    if (result == 0) puts("Native clocks, futex deadlines, timed conditions, and sleep passed");
    return result;
}
