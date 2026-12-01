/* Step a process's wall clock without privileges: LD_PRELOAD shim for the core tests.
 *
 * Reads a signed whole number of seconds from the file named by NW_FAKETIME_FILE (at most
 * every 200 ms) and adds it to CLOCK_REALTIME as read by clock_gettime, gettimeofday and
 * time. Monotonic clocks, file times and other processes are untouched, as when a person
 * or NTP steps the system clock under a running program. Linux only.
 */
#define _GNU_SOURCE
#include <fcntl.h>
#include <stdlib.h>
#include <sys/syscall.h>
#include <sys/time.h>
#include <time.h>
#include <unistd.h>

static volatile long long offset_s;
static volatile long long checked_ns;

static void refresh(void)
{
    struct timespec mono;
    syscall(SYS_clock_gettime, CLOCK_MONOTONIC, &mono);
    long long now = (long long)mono.tv_sec * 1000000000LL + mono.tv_nsec;
    if (checked_ns != 0 && now - checked_ns < 200000000LL)
        return;
    checked_ns = now;
    const char *path = getenv("NW_FAKETIME_FILE");
    if (!path)
        return;
    int fd = open(path, O_RDONLY | O_CLOEXEC);
    if (fd < 0)
        return;
    char text[32];
    ssize_t n = read(fd, text, sizeof text - 1);
    close(fd);
    if (n > 0) {
        text[n] = 0;
        offset_s = atoll(text);
    }
}

int clock_gettime(clockid_t id, struct timespec *ts)
{
    int result = (int)syscall(SYS_clock_gettime, id, ts);
    if (result == 0 && (id == CLOCK_REALTIME || id == CLOCK_REALTIME_COARSE)) {
        refresh();
        ts->tv_sec += (time_t)offset_s;
    }
    return result;
}

int gettimeofday(struct timeval *tv, void *tz)
{
    int result = (int)syscall(SYS_gettimeofday, tv, tz);
    if (result == 0 && tv) {
        refresh();
        tv->tv_sec += (time_t)offset_s;
    }
    return result;
}

time_t time(time_t *out)
{
    struct timespec ts;
    clock_gettime(CLOCK_REALTIME, &ts);
    if (out)
        *out = ts.tv_sec;
    return ts.tv_sec;
}
