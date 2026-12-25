/* A stand-in for an addin beside shims/qengine-health: it hooks poll and eventfd
 * itself, takes open and close as OpenMPC's do, and exports a dlsym of its own,
 * which answers RTLD_NEXT relative to this library whoever asks. */
#define _GNU_SOURCE
#include <dlfcn.h>
#include <errno.h>
#include <poll.h>
#include <stdio.h>
#include <stdlib.h>

static void *(*libc_dlsym)(void *, const char *);

static void *next(const char *name) {
    if (!libc_dlsym) {
        static const char *const v[] = {"GLIBC_2.34", "GLIBC_2.17", "GLIBC_2.4", "GLIBC_2.2.5"};
        for (int i = 0; i < 4 && !libc_dlsym; i++)
            libc_dlsym = (void *(*)(void *, const char *))dlvsym(RTLD_NEXT, "dlsym", v[i]);
    }
    void *volatile found = libc_dlsym(RTLD_NEXT, name);
    return found;
}

/* What libc's dlsym is asked from here is answered by who asks, its return address,
 * so the calls must not be jumps, which would leave the caller's there. */
void *dlsym(void *handle, const char *name) {
    void *volatile found = NULL;
    if (handle == RTLD_NEXT) found = next(name);
    else next(""), found = libc_dlsym(handle, name);
    return found;
}

static long polls, eventfds;

int poll(struct pollfd *f, nfds_t n, int timeout) {
    static int (*real)(struct pollfd *, nfds_t, int);
    if (!real) real = (int (*)(struct pollfd *, nfds_t, int))next("poll");
    __sync_fetch_and_add(&polls, 1);
    return real(f, n, timeout);
}

int eventfd(unsigned int count, int flags) {
    static int (*real)(unsigned int, int);
    if (!real) real = (int (*)(unsigned int, int))next("eventfd");
    __sync_fetch_and_add(&eventfds, 1);
    return real(count, flags);
}

/* The library may not go through a name another preload has. */
static void used(const char *name) {
    fprintf(stderr, "addin_hooks: %s\n", name);
    abort();
}

int socket(int domain, int type, int protocol) {
    (void)domain, (void)type, (void)protocol;
    used("socket");
    return -1;
}

int open(const char *path, int flags, ...) {
    (void)path, (void)flags;
    used("open");
    return -1;
}

int close(int fd) {
    (void)fd;
    used("close");
    return -1;
}

__attribute__((destructor)) static void bye(void) {
    fprintf(stderr, "addin_hooks: polls=%d eventfds=%ld\n", polls > 0, eventfds);
}
