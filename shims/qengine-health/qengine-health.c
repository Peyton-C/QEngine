/* qengine-health.c: a heartbeat from the UI thread of MPC, Force and MPC Sample,
 * for QEngine's health collector (shims/healthcollector). Preloaded into the
 * application by the ci and desktop profiles.
 *
 * MPC is JUCE 5.4.4. JUCE runs every timer, repaint, touch and dialog from one
 * loop on the process's main thread, which waits in poll() on a set that holds
 * its message queue, an eventfd. When that thread comes back to wait on the queue
 * it has finished what it was doing and will take the next message, so that is
 * when this sends a heartbeat. Nothing else sends one: a handler that hangs, a
 * lock never given up or a call never answered keeps the thread from the queue,
 * and the heartbeat stops with it while the rest of the process runs on.
 *
 * The queue is found by what JUCE does and not by any address: it names the
 * thread "JUCE Message Thread" and makes the queue straight after, so the first
 * eventfd the main thread makes under that name is it. MPC 3.9.1, 3.10.0 and
 * 3.11.0 and MPC Sample 1.3.0 and 1.4.0 all do. The name alone would not do:
 * other threads inherit it and the main one is given another later. Nor would
 * any poll of the main thread, which also waits on the display alone and, through
 * libdbus and for up to 25 s, on a D-Bus reply. A release that does otherwise
 * sends nothing, which health reports as no sample yet, rather than a guess.
 *
 * That loop sleeps with no timeout. A UI with nothing to do would send nothing
 * and look stalled, so a sleep on the queue is cut into 500 ms pieces, with a
 * heartbeat between them, up to the caller's own deadline; the caller sees one
 * poll. It is rarely needed, since some JUCE timer has always been running where
 * this was measured, and `slices` in the message counts how often it was.
 *
 * It does nothing in any other process: the preload reaches the unit's launcher,
 * crashpad_handler and whatever MPC starts. A process is the application when the
 * whole of /proc/self/exe is APP_EXE and that of no parent up to init is, so an
 * MPC started by MPC, or by a shell it ran, is not taken for it. A fork is told by
 * its PID.
 *
 * System calls are made directly where libc's names are ones other preloads hook:
 * dtshim and mpcsurface have open(), and OpenMPC's addins open() and close().
 * Nothing here allocates, locks or blocks once the constructor has run, and no
 * descriptor is kept, since MPC could close one and be given its number for
 * something else.
 *
 * Built with -DAPP_EXE='"/usr/bin/MPC"' -DBUILD_ID='"..."' -fvisibility=hidden.
 *
 * The message, a datagram to @montero/<MONTERO_SESSION>/qengine/health:
 *   QEA 1 pid=N start=N gen=HEX build=ID seq=N sent=MS slices=N
 * sent is CLOCK_MONOTONIC. seq counts what was tried, so a heartbeat lost to a
 * full queue or an absent collector shows as a gap.
 */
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
#include <sys/socket.h>
#include <sys/syscall.h>
#include <sys/un.h>
#include <time.h>
#include <unistd.h>

#if !defined(APP_EXE) || !defined(BUILD_ID)
#error "build with -DAPP_EXE and -DBUILD_ID, as build_mpc_rootfs.sh does"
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
static char head[160];
static size_t head_len;
static struct sockaddr_un to;
static socklen_t to_len;

/* The UI thread's own. */
static int queue = -1;
static int64_t due;
static uint64_t seq, slices;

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
    char exe[sizeof(APP_EXE) + 1];
    read_link(exe_link, exe, sizeof(exe));
    return strcmp(exe, APP_EXE) == 0;
}

/* ---- the heartbeat ---- */

/* On the UI thread, as it goes to wait on the queue. */
static void beat(int64_t now) {
    char buf[sizeof(head) + 80], is[32];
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
    memcpy(buf, head, head_len);
    char *p = put_num(put(buf + head_len, " seq="), ++seq);
    p = put_num(put(p, " sent="), (uint64_t)(now / MS));
    p = put_num(put(p, " slices="), slices);
    long s = syscall(SYS_socket, AF_UNIX, SOCK_DGRAM | SOCK_CLOEXEC | SOCK_NONBLOCK, 0);
    if (s < 0) return;
    syscall(SYS_sendto, s, buf, (size_t)(p - buf), MSG_DONTWAIT | MSG_NOSIGNAL, &to, to_len);
    syscall(SYS_close, s);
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
        slices++;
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
#define START 22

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

/* This process's own generation, which tells a restarted probe from the one
 * before it. Unique rather than secret. */
static char *put_generation(char *p) {
    unsigned char r[8];
    if (syscall(SYS_getrandom, r, sizeof(r), 1 /* GRND_NONBLOCK */) != (long)sizeof(r)) {
        uint64_t v = (uint64_t)now_ns() * 0x9e3779b97f4a7c15ULL ^ (uint64_t)app_pid;
        memcpy(r, &v, sizeof(r));
    }
    for (size_t i = 0; i < sizeof(r); i++) {
        *p++ = "0123456789abcdef"[r[i] >> 4];
        *p++ = "0123456789abcdef"[r[i] & 15];
    }
    return p;
}

/* The collector's address, with MONTERO's own rule for a session it cannot use. */
static void address(void) {
    const char *s = getenv("MONTERO_SESSION");
    size_t n = s ? strlen(s) : 0;
    if (n > 32 || (n && strspn(s, "abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789._-") != n)) n = 0;
    to.sun_family = AF_UNIX;
    char *p = put(to.sun_path + 1, "montero/");
    if (n) p = put(put(p, s), "/");
    p = put(p, "qengine/health");
    to_len = (socklen_t)(offsetof(struct sockaddr_un, sun_path) + (size_t)(p - to.sun_path));
}

__attribute__((constructor)) static void init(void) {
    resolve();
    if (!runs_app("/proc/self/exe")) return;
    app_pid = (int)syscall(SYS_getpid);
    if (from_app() || syscall(SYS_gettid) != app_pid) return;
    uint64_t start = stat_field((uint64_t)app_pid, START);
    if (!start) return;
    char *p = put_num(put(head, "QEA 1 pid="), (uint64_t)app_pid);
    p = put_num(put(p, " start="), start);
    p = put_generation(put(p, " gen="));
    p = put(p, " build=" BUILD_ID);
    head_len = (size_t)(p - head);
    address();
    ui = pthread_self();
    armed = 1;
}
_Static_assert(sizeof(BUILD_ID) <= 65, "a build ID is at most 64 characters");
