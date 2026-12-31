/* MPC 3.11.0 and MPC Sample 1.4.0 run the JUCE message queue on the
 * main thread. Observe its eventfd poll, including long idle waits, so a
 * hung handler stops the heartbeat even while the service stays active.
 * Store only the latest sample in guest tmpfs for the CLI over SSH. */
#define _GNU_SOURCE
#include <dlfcn.h>
#include <errno.h>
#include <fcntl.h>
#include <poll.h>
#include <pthread.h>
#include <stddef.h>
#include <stdint.h>
#include <stdlib.h>
#include <string.h>
#include <sys/prctl.h>
#include <sys/syscall.h>
#include <time.h>
#include <unistd.h>

#ifdef QENGINE_FAKE
#define BEAT_PATH "/run/qengine-fake/beat"
#else
#define BEAT_PATH "/run/qengine-mpc.beat"
#endif
#define EXPORT __attribute__((visibility("default")))
#define MS 1000000LL
#define BEAT (250 * MS)
#define SLICE (500 * MS)
/* Sets larger than this are waited on as they are, never in slices. MPC's has 4. */
#define MAX_FDS 16
/* "JUCE Message Thread", as much of it as the kernel keeps. */
#define JUCE_NAME "JUCE Message Th"

typedef int (*poll_fn)(struct pollfd *, nfds_t, int);
typedef int (*eventfd_fn)(unsigned int, int);
static poll_fn next_poll;
static eventfd_fn next_eventfd;

/* Written by the constructor, before there is a second thread. */
static int armed;
static pthread_t ui;
static int app_pid;
/* The UI thread's own. */
static int queue = -1;
static int64_t due;
static uint64_t seq;

/* The next definition after this library, by libc's own dlsym: an addin that
 * exports one answers RTLD_NEXT relative to itself (OpenMPC's docs/ADDINS.md).
 * Its versions are 2.34, where it moved into libc, and the architectures' first. */
static void *next_sym(const char *name) {
    static const char *const versions[] = {"GLIBC_2.34", "GLIBC_2.17", "GLIBC_2.4", "GLIBC_2.2.5"};
    void *(*libc_dlsym)(void *, const char *) = NULL;
    for (size_t i = 0; i < sizeof(versions) / sizeof(*versions) && !libc_dlsym; i++)
        libc_dlsym = (void *(*)(void *, const char *))dlvsym(RTLD_DEFAULT, "dlsym", versions[i]);
    return (libc_dlsym ? libc_dlsym : dlsym)(RTLD_NEXT, name);
}

static void resolve(void) {
    if (!next_poll) next_poll = (poll_fn)next_sym("poll");
    if (!next_eventfd) next_eventfd = (eventfd_fn)next_sym("eventfd");
}

static int64_t now_ns(void) {
    struct timespec t;
    clock_gettime(CLOCK_MONOTONIC, &t);
    return (int64_t)t.tv_sec * 1000000000LL + t.tv_nsec;
}

/* ---- text, without stdio ---- */

static char *put(char *p, const char *s) {
    size_t n = strlen(s);
    memcpy(p, s, n);
    return p + n;
}

static char *put_num(char *p, uint64_t v) {
    char d[20];
    int n = 0;
    do d[n++] = (char)('0' + v % 10);
    while (v /= 10);
    while (n) *p++ = d[--n];
    return p;
}

/* Where a /proc link leads, "" when it cannot be read. */
static void read_link(const char *path, char *out, size_t len) {
    long n = syscall(SYS_readlinkat, AT_FDCWD, path, out, len - 1);
    out[n > 0 ? n : 0] = '\0';
}

static int runs_app(const char *exe_link) {
#ifdef QENGINE_FAKE
    char path[64];
    read_link(exe_link, path, sizeof(path));
    return !strcmp(path, "/run/qengine-fake/Engine");
#else
    char exe[64];
    read_link(exe_link, exe, sizeof(exe));
    return !strcmp(exe, "/usr/bin/MPC") || !strcmp(exe, "/usr/bin/MPC Sample");
#endif
}

/* ---- the heartbeat ---- */

/* On the UI thread, as it goes to wait on the queue. */
static void beat(int64_t now) {
    char buf[96], is[32];
    due = now + BEAT;
    /* The queue closed and its number given to something else, as at exit: a wait
     * on that is not the message loop's. Not being able to look, as with no
     * memory to spare, says nothing of the queue and costs one heartbeat. */
    *put_num(put(buf, "/proc/self/fd/"), (uint64_t)queue) = '\0';
    read_link(buf, is, sizeof(is));
    if (strcmp(is, "anon_inode:[eventfd]") != 0) {
        if (is[0] || errno == ENOENT) queue = -1;
        return;
    }
    char *p = put_num(buf, (uint64_t)app_pid);
    p = put_num(put(p, " "), ++seq);
    *p++ = '\n';
    long fd = syscall(SYS_openat, AT_FDCWD, BEAT_PATH,
                      O_CREAT | O_TRUNC | O_NOFOLLOW | O_CLOEXEC | O_WRONLY, 0644);
    if (fd < 0) return;
    syscall(SYS_write, fd, buf, (size_t)(p - buf));
    syscall(SYS_close, fd);
}

/* poll on the UI thread. Apart from poll below, which so stays a plain jump to the
 * next one: other threads, realtime audio ones among them, get no frame of ours. */
static __attribute__((noinline)) int poll_ui(struct pollfd *fds, nfds_t n, int timeout) {
    int saved = errno;
    int waits = 0;
    for (nfds_t i = 0; fds && i < n && !waits; i++) waits = fds[i].fd == queue;
    int slice = timeout < 0 || timeout > SLICE / MS;
    int64_t now = waits ? now_ns() : 0;
    /* A child of fork has this thread and all of the above, but not the PID, and
     * one of vfork shares this memory: neither may write any of it. */
    if (!waits || (now < due && !slice) || syscall(SYS_getpid) != app_pid) {
        errno = saved;
        return next_poll(fds, n, timeout);
    }
    if (now >= due) beat(now);
    if (!slice || n > MAX_FDS || queue < 0) {
        errno = saved;
        return next_poll(fds, n, timeout);
    }
    /* The kernel reads the set once in one poll, and so must this in several. */
    struct pollfd set[MAX_FDS];
    memcpy(set, fds, n * sizeof(*set));
    int64_t end = timeout < 0 ? INT64_MAX : now + timeout * MS;
    int r;
    for (;;) {
        if (queue < 0) { /* let go by beat() below: nothing left to cut this for */
            errno = saved;
            r = next_poll(set, n, timeout < 0 ? -1 : (int)((end - now + MS - 1) / MS));
            break;
        }
        int64_t left = end - now < SLICE ? end - now : SLICE;
        int64_t until = now + left;
        errno = saved;
        r = next_poll(set, n, (int)((left + MS - 1) / MS));
        if (r != 0) break;
        now = now_ns();
        /* The caller's time is up, or a hook after this one answered early. */
        if (now >= end || now < until) break;
        if (now >= due) beat(now);
    }
    for (nfds_t i = 0; i < n; i++) fds[i].revents = set[i].revents;
    return r;
}

EXPORT int poll(struct pollfd *fds, nfds_t n, int timeout) {
    if (armed && pthread_equal(pthread_self(), ui) && queue >= 0) return poll_ui(fds, n, timeout);
    if (!next_poll) resolve();
    return next_poll(fds, n, timeout);
}

static __attribute__((noinline)) void maybe_queue(int fd) {
    int saved = errno;
    char name[17] = "";
    if (syscall(SYS_getpid) == app_pid && syscall(SYS_prctl, PR_GET_NAME, name, 0, 0, 0) == 0 &&
        strcmp(name, JUCE_NAME) == 0)
        queue = fd;
    errno = saved;
}

EXPORT int eventfd(unsigned int count, int flags) {
    if (!next_eventfd) resolve();
    int fd = next_eventfd(count, flags);
    if (fd >= 0 && armed && pthread_equal(pthread_self(), ui) && queue < 0) maybe_queue(fd);
    return fd;
}

/* ---- who this is ---- */

#define PPID 4

/* A field of /proc/<pid>/stat, counted from the last ')' since the name may hold
 * spaces. 0 when it cannot be read. */
static uint64_t stat_field(uint64_t pid, int want) {
    char buf[1024];
    *put(put_num(put(buf, "/proc/"), pid), "/stat") = '\0';
    long fd = syscall(SYS_openat, AT_FDCWD, buf, O_RDONLY | O_CLOEXEC, 0);
    if (fd < 0) return 0;
    long n = syscall(SYS_read, fd, buf, sizeof(buf) - 1);
    syscall(SYS_close, fd);
    buf[n > 0 ? n : 0] = '\0';
    char *p = strrchr(buf, ')');
    for (int field = 2; field < want && p; field++) p = strchr(p + 1, ' ');
    return p ? strtoull(p + 1, NULL, 10) : 0;
}

/* Whether the application started this, itself or through a shell. */
static int from_app(void) {
    char exe[40];
    uint64_t pid = (uint64_t)getppid();
    for (int i = 0; i < 32 && pid > 1; i++) {
        *put(put_num(put(exe, "/proc/"), pid), "/exe") = '\0';
        if (runs_app(exe)) return 1;
        pid = stat_field(pid, PPID);
    }
    return 0;
}

__attribute__((constructor)) static void init(void) {
    resolve();
    if (!runs_app("/proc/self/exe")) return;
    app_pid = (int)syscall(SYS_getpid);
    if (from_app() || syscall(SYS_gettid) != app_pid) return;
    ui = pthread_self();
    armed = 1;
}
