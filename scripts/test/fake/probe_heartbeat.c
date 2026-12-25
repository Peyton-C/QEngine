/* heartbeat: qengine-health's hooks on poll and eventfd, and what it sends.
 *
 * MPC's UI thread is its main thread. JUCE names it "JUCE Message Thread", makes
 * its message queue, an eventfd, and from then on waits in poll with the queue in
 * the set. This plays that part: it waits on a queue nothing is posted to, which
 * has to come back to it as one poll that ran out, with a heartbeat every half
 * second meanwhile, and then stays away from the queue, which has to send none.
 *
 * The library sends only for the executable it was built for. build_shims.sh
 * builds it for this program; as an instance has it, it is for MPC, and all there
 * is to see here is that the hooks pass their calls on. */
#define _GNU_SOURCE
#include <errno.h>
#include <poll.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/eventfd.h>
#include <sys/prctl.h>
#include <sys/socket.h>
#include <sys/un.h>
#include <time.h>
#include <unistd.h>
#include "fake.h"

static int listen_as_collector(void) {
    struct sockaddr_un a;
    const char *s = getenv("MONTERO_SESSION");
    memset(&a, 0, sizeof(a));
    a.sun_family = AF_UNIX;
    int n = snprintf(a.sun_path + 1, sizeof(a.sun_path) - 1, "montero/%s%sqengine/health", s ? s : "",
                     s && *s ? "/" : "");
    int fd = socket(AF_UNIX, SOCK_DGRAM | SOCK_NONBLOCK | SOCK_CLOEXEC, 0);
    if (fd < 0 || bind(fd, (struct sockaddr *)&a, (socklen_t)(offsetof(struct sockaddr_un, sun_path) + 1 + n)) != 0) {
        if (fd >= 0) close(fd);
        return -1;
    }
    return fd;
}

/* Datagrams waiting that are this process's heartbeats, and any that are not. */
static int take(int fd, int *strange) {
    char buf[512], mine[64];
    int n = 0;
    snprintf(mine, sizeof(mine), "QEA 1 pid=%d start=", (int)getpid());
    for (ssize_t r; (r = recv(fd, buf, sizeof(buf) - 1, 0)) >= 0;) {
        buf[r] = '\0';
        if (strncmp(buf, mine, strlen(mine)) == 0) n++;
        else (*strange)++;
    }
    return n;
}

/* Whether the library file names this program as the one it is for. */
static int built_for_this(const char *path) {
    char self[256];
    ssize_t n = readlink("/proc/self/exe", self, sizeof(self) - 1);
    if (n <= 0) return 0;
    self[n] = '\0';
    FILE *f = fopen(path, "r");
    if (!f) return 0;
    int found = 0;
    ssize_t at = 0;
    for (int c; !found && (c = getc(f)) != EOF;) {
        at = c == self[at] ? at + 1 : c == self[0];
        found = at == n;
    }
    fclose(f);
    return found;
}

static long long now_ms(void) {
    struct timespec t;
    clock_gettime(CLOCK_MONOTONIC, &t);
    return t.tv_sec * 1000LL + t.tv_nsec / 1000000;
}

void probe_heartbeat(void) {
    const char *lib = NULL;
    for (int i = 0; i < nshims; i++)
        if (strstr(shims[i].path, "qengine-health")) lib = shims[i].path;
    if (!lib) {
        t_skip("heartbeat", "no qengine-health preloaded");
        return;
    }
    int armed = built_for_this(lib), strange = 0;
    int from = listen_as_collector();
    char was[17] = "";
    prctl(PR_GET_NAME, was, 0, 0, 0);
    prctl(PR_SET_NAME, "JUCE Message Thread", 0, 0, 0);
    int queue = eventfd(0, EFD_NONBLOCK);
    prctl(PR_SET_NAME, was, 0, 0, 0);
    if (queue < 0) {
        t_fail("heartbeat.poll", "eventfd: %s", strerror(errno));
        return;
    }
    struct pollfd p = {.fd = queue, .events = POLLIN, .revents = 0};
    long long start = now_ms();
    int r = poll(&p, 1, 1700);
    long long took = now_ms() - start;
    if (r != 0 || p.revents || took < 1700)
        t_fail("heartbeat.poll", "a wait of 1700 ms gave %d, revents %d, after %lld ms", r, p.revents, took);
    else {
        eventfd_write(queue, 1);
        r = poll(&p, 1, -1);
        if (r != 1 || p.revents != POLLIN) t_fail("heartbeat.poll", "a posted queue gave %d, revents %d", r, p.revents);
        else t_ok("heartbeat.poll", "waited its %lld ms, then woke for the queue", took);
    }
    if (!armed || from < 0) {
        t_skip("heartbeat.sent", armed ? "something else has the collector's address"
                                       : "%s is for another executable", lib);
        t_skip("heartbeat.held", "as above");
    } else {
        int n = take(from, &strange);
        if (n < 3 || strange) t_fail("heartbeat.sent", "%d while idle, and %d of something else", n, strange);
        else t_ok("heartbeat.sent", "%d while idle", n);
        struct timespec away = {1, 0};
        nanosleep(&away, NULL);
        n = take(from, &strange);
        if (n) t_fail("heartbeat.held", "%d with the thread away from its queue", n);
        else t_ok("heartbeat.held", "none with the thread away from its queue");
    }
    if (from >= 0) close(from);
    close(queue);
}
