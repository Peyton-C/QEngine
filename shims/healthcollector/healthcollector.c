/* healthcollector: QEngine's guest-side collector for its health probes, MONTERO's
 * mod in Engine (shims/montero/mods/qengine-health) and the library preloaded into
 * MPC, Force and MPC Sample (shims/qengine-health).
 *
 *   healthcollector serve [--unit engine.service] [--exe /usr/Engine/Engine]
 *                         [--state /run/qengine-health/health.json] [--app]
 *   healthcollector snapshot [--state ...]
 *   healthcollector replay [--unit ...] [--exe ...] [--app]
 *
 * serve binds the abstract datagram socket the probe sends to,
 * @montero/<MONTERO_SESSION>/qengine/health, or @montero/qengine/health without
 * a session, and keeps what it accepted in a JSON state file it replaces
 * whole, at least once a second. snapshot prints that file with the time on
 * this collector's clock, CLOCK_MONOTONIC, which is what every age in the file
 * is measured on: the host's clock and the guest's wall clock are never
 * compared with it. qengine reads snapshot over guest access.
 *
 * A datagram is accepted only from the live Engine: the kernel's credentials
 * for the sender (SO_PASSCRED), not anything the payload claims, give its PID;
 * that PID must run the Engine executable inside the unit's cgroup, and the
 * PID and start time the payload states must be that process's. Anything else
 * in the guest that can reach the socket is counted and dropped.
 *
 * Samples are kept per generation: one Engine process, by PID and start time,
 * and one probe within it, by the random gen it sends. A sample from a process
 * that started before the current generation's is an old generation and is
 * rejected, as is one from a probe the current process has since replaced; one
 * from a later process starts a new generation and forgets the old one's
 * samples, so nothing cached outlives an Engine restart. Within a
 * generation seq must go up: a repeat or a step back is out of order and
 * rejected, a step of more than one is a gap, counted with the samples
 * missed. The first sample of a generation sets where it starts, so samples
 * sent before the collector was listening are not counted as a gap.
 *
 * The state file also says when this collector started and when it last wrote,
 * so a caller can tell a collector that stopped from an Engine that stopped
 * sending: a heartbeat that has gone quiet means nothing on its own. Stopped
 * cleanly, it removes the file.
 *
 * --app is for the preloaded library, whose message, QEA, has none of Engine's
 * objects and says which build it is from, when it was sent and how often it cut
 * a sleep short; without it only Engine's, QEH, is taken, and everything here is
 * as it was before there was another. When a heartbeat was sent is kept beside
 * when it was received, both on CLOCK_MONOTONIC: one that waited while this was
 * stopped, or while its guest was a snapshot, is as old as its sending. For the
 * same reason the state says when this last came back from a pause of its own. A
 * second process of the application never displaces a live first, which would
 * otherwise be the old generation for good.
 *
 * replay reads datagrams from stdin instead, one a line, with what the kernel
 * and /proc would have said about the sender, and prints the state after the
 * last: "<mono_ms> <cred pid or -> <exe> <in unit 0|1> <start ticks> <payload>".
 * With --app a tab separates the fields, since MPC Sample's executable has a
 * space, and before the payload comes whether the process whose generation is
 * held still lives, 0 or 1.
 * QEngine's fast tests run the same rules through it on the host, which is why
 * everything Linux-only is kept to serve.
 */
#define _GNU_SOURCE
#include <errno.h>
#include <limits.h>
#include <poll.h>
#include <signal.h>
#include <stddef.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/types.h>
#ifdef __linux__
#include <sys/socket.h>
#include <sys/un.h>
#endif
#include <time.h>
#include <unistd.h>

#define STATE_VERSION 1
/* Sequence numbers above this are refused, so one sample cannot push a
 * generation to where no later sample can follow it. A probe sending twice a
 * second reaches it in 140 million years. */
#define MAX_SEQ (1LL << 53)
/* Probes a process has retired, kept for its lifetime so a stale one cannot
 * come back. A process that replaces its probe more often than this gets no
 * new generation: the probe is created once per Engine, so that many is
 * already wrong. */
#define RETIRED 64
#define MAX_DECKS 64
/* The collector's loop turns every 500 ms. Longer than this between two turns and
 * it was stopped, or its guest was. */
#define PAUSE_NS 1500000000LL

static const char *unit = "engine.service";
static const char *exe_path = "/usr/Engine/Engine";
static const char *state_path = "/run/qengine-health/health.json";
static int app_mode;

/* serve's last turn of its loop. */
static long long last_turn;

/* Replay's clock, when it is replaying. */
static long long replay_now = -1;

static long long mono_ns(void) {
    if (replay_now >= 0) return replay_now;
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return (long long)ts.tv_sec * 1000000000LL + ts.tv_nsec;
}

#ifdef __linux__
/* Field 22 of /proc/<pid>/stat, counted from the last ')' since the command
 * name may hold spaces. 0 when the process is gone. */
static unsigned long long start_ticks_of(int pid) {
    char path[64], buf[1024];
    snprintf(path, sizeof(path), "/proc/%d/stat", pid);
    FILE *f = fopen(path, "r");
    if (!f) return 0;
    size_t n = fread(buf, 1, sizeof(buf) - 1, f);
    fclose(f);
    buf[n] = '\0';
    char *p = strrchr(buf, ')');
    if (!p) return 0;
    p++;
    for (int field = 3; field < 22 && p; field++) p = strchr(p + 1, ' ');
    return p ? strtoull(p + 1, NULL, 10) : 0;
}

static int exe_is(int pid, const char *want) {
    char path[64], exe[PATH_MAX];
    snprintf(path, sizeof(path), "/proc/%d/exe", pid);
    ssize_t n = readlink(path, exe, sizeof(exe) - 1);
    if (n <= 0) return 0;
    exe[n] = '\0';
    return strcmp(exe, want) == 0;
}

/* Whether the process is in the unit's cgroup: some line of /proc/<pid>/cgroup,
 * v2's "0::/system.slice/engine.service" or v1's "1:name=systemd:/...", has a
 * path component that is the unit's name. */
static int in_unit(int pid) {
    char path[64], line[1024];
    snprintf(path, sizeof(path), "/proc/%d/cgroup", pid);
    FILE *f = fopen(path, "r");
    if (!f) return 0;
    size_t ul = strlen(unit);
    int found = 0;
    while (!found && fgets(line, sizeof(line), f)) {
        char *cg = strchr(line, ':');
        cg = cg ? strchr(cg + 1, ':') : NULL;
        if (!cg) continue;
        for (char *p = cg; (p = strchr(p, '/')) != NULL; p++) {
            if (strncmp(p + 1, unit, ul) == 0 && strchr("/\n", p[1 + ul])) {
                found = 1;
                break;
            }
        }
    }
    fclose(f);
    return found;
}

static void read_boot_id(char *out, size_t len) {
    FILE *f = fopen("/proc/sys/kernel/random/boot_id", "r");
    out[0] = '\0';
    if (!f) return;
    if (fgets(out, (int)len, f)) out[strcspn(out, "\n")] = '\0';
    fclose(f);
}
#endif

/* ---- state ---------------------------------------------------------------- */

struct generation {
    int active;
    int pid;
    unsigned long long start;
    char gen[33];
    long long first_seq, last_seq;
    long long first_rx_ns, last_rx_ns;
    unsigned long long accepted, gaps, missed;
    int root, window, visible, planck, decks;
    /* --app */
    char build[65];
    long long last_sent_ns;
    unsigned long long slices;
};

static struct {
    int pid;
    unsigned long long start;
    char boot_id[64];
    char channel[128];
    long long started_ns;
    unsigned long long received, generations;
    unsigned long long no_credentials, not_engine, outside_unit, identity_mismatch, malformed,
        old_generation, out_of_order;
    /* --app: datagrams from a second process of the application, and when this
     * last came back from a pause. */
    unsigned long long other_process;
    long long resumed_ns;
    struct generation g;
    /* Earlier probes of the current generation's process, oldest first. */
    char retired[RETIRED][33];
    int n_retired;
} st;

/* The time, noting a pause since this was last asked: a guest can be stopped
 * between any two lines of the loop. */
static long long turn(void) {
    long long now = mono_ns();
    if (now - last_turn > PAUSE_NS) st.resumed_ns = now;
    last_turn = now;
    return now;
}

static void print_app_state(FILE *f) {
    /* The time it says it was written is one a pause before it is known by. */
    long long now = replay_now >= 0 ? replay_now : turn();
    fprintf(f,
            "{\"v\":%d,\"collector\":{\"pid\":%d,\"start_ticks\":%llu,\"boot_id\":\"%s\","
            "\"channel\":\"@%s\",\"unit\":\"%s\",\"probe\":\"app\",\"started_mono_ns\":%lld,"
            "\"resumed_mono_ns\":%lld,\"written_mono_ns\":%lld},"
            "\"received\":%llu,\"generations\":%llu,"
            "\"rejected\":{\"no_credentials\":%llu,\"not_application\":%llu,\"outside_unit\":%llu,"
            "\"identity_mismatch\":%llu,\"malformed\":%llu,\"other_process\":%llu,\"old_generation\":%llu,"
            "\"out_of_order\":%llu},\"generation\":",
            STATE_VERSION, st.pid, st.start, st.boot_id, st.channel, unit, st.started_ns, st.resumed_ns, now,
            st.received, st.generations, st.no_credentials, st.not_engine, st.outside_unit, st.identity_mismatch,
            st.malformed, st.other_process, st.old_generation, st.out_of_order);
    if (!st.g.active) {
        fputs("null}\n", f);
        return;
    }
    fprintf(f,
            "{\"pid\":%d,\"start_ticks\":%llu,\"gen\":\"%s\",\"build\":\"%s\",\"first_seq\":%lld,"
            "\"last_seq\":%lld,\"first_rx_mono_ns\":%lld,\"last_rx_mono_ns\":%lld,\"last_sent_mono_ns\":%lld,"
            "\"accepted\":%llu,\"gaps\":%llu,\"missed\":%llu,\"slices\":%llu}}\n",
            st.g.pid, st.g.start, st.g.gen, st.g.build, st.g.first_seq, st.g.last_seq, st.g.first_rx_ns,
            st.g.last_rx_ns, st.g.last_sent_ns, st.g.accepted, st.g.gaps, st.g.missed, st.g.slices);
}

static void print_state(FILE *f) {
    if (app_mode) {
        print_app_state(f);
        return;
    }
    long long now = mono_ns();
    fprintf(f,
            "{\"v\":%d,\"collector\":{\"pid\":%d,\"start_ticks\":%llu,\"boot_id\":\"%s\","
            "\"channel\":\"@%s\",\"unit\":\"%s\",\"started_mono_ns\":%lld,\"written_mono_ns\":%lld},"
            "\"received\":%llu,\"generations\":%llu,"
            "\"rejected\":{\"no_credentials\":%llu,\"not_engine\":%llu,\"outside_unit\":%llu,"
            "\"identity_mismatch\":%llu,\"malformed\":%llu,\"old_generation\":%llu,\"out_of_order\":%llu},"
            "\"generation\":",
            STATE_VERSION, st.pid, st.start, st.boot_id, st.channel, unit, st.started_ns, now, st.received,
            st.generations, st.no_credentials, st.not_engine, st.outside_unit, st.identity_mismatch,
            st.malformed, st.old_generation, st.out_of_order);
    if (!st.g.active) {
        fputs("null}\n", f);
    } else {
        fprintf(f,
                "{\"pid\":%d,\"start_ticks\":%llu,\"gen\":\"%s\",\"first_seq\":%lld,\"last_seq\":%lld,"
                "\"first_rx_mono_ns\":%lld,\"last_rx_mono_ns\":%lld,\"accepted\":%llu,\"gaps\":%llu,"
                "\"missed\":%llu,\"init\":{\"root\":%d,\"window\":%d,\"visible\":%d,\"planck\":%d,"
                "\"decks\":%d}}}\n",
                st.g.pid, st.g.start, st.g.gen, st.g.first_seq, st.g.last_seq, st.g.first_rx_ns,
                st.g.last_rx_ns, st.g.accepted, st.g.gaps, st.g.missed, st.g.root, st.g.window, st.g.visible,
                st.g.planck, st.g.decks);
    }
}

#ifdef __linux__
static void write_state(void) {
    char tmp[PATH_MAX];
    snprintf(tmp, sizeof(tmp), "%s.%d", state_path, (int)getpid());
    FILE *f = fopen(tmp, "w");
    if (!f) return;
    print_state(f);
    if (fclose(f) == 0) rename(tmp, state_path);
    else unlink(tmp);
}
#endif

/* ---- one datagram ----------------------------------------------------------- */

struct sample {
    long long seq;
    int pid;
    unsigned long long start;
    char gen[33];
    int root, window, visible, planck, decks;
    char build[65];
    long long sent_ms, slices;
};

/* "QEA 1 key=value ...", by the same rules as QEH's below. */
static int parse_app(char *msg, struct sample *s) {
    char *save = NULL;
    char *tok = strtok_r(msg, " \n", &save);
    if (!tok || strcmp(tok, "QEA") != 0) return 0;
    tok = strtok_r(NULL, " \n", &save);
    if (!tok || strcmp(tok, "1") != 0) return 0;
    unsigned seen = 0;
    memset(s, 0, sizeof(*s));
    while ((tok = strtok_r(NULL, " \n", &save)) != NULL) {
        char *v = strchr(tok, '=');
        if (!v) return 0;
        *v++ = '\0';
        size_t len = strlen(v);
        if (strcmp(tok, "gen") == 0) {
            if (len == 0 || len >= sizeof(s->gen) || strspn(v, "0123456789abcdef") != len) return 0;
            strcpy(s->gen, v);
            seen |= 1;
            continue;
        }
        if (strcmp(tok, "build") == 0) {
            /* It goes into the state file's JSON, so nothing that needs escaping. */
            if (len == 0 || len >= sizeof(s->build) ||
                strspn(v, "abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789._-") != len)
                return 0;
            strcpy(s->build, v);
            seen |= 2;
            continue;
        }
        static const char *numeric[] = {"seq", "pid", "start", "sent", "slices", NULL};
        int i = 0;
        while (numeric[i] && strcmp(tok, numeric[i]) != 0) i++;
        if (!numeric[i]) continue;
        char *end = NULL;
        errno = 0;
        long long n = strtoll(v, &end, 10);
        if (!*v || *end || n < 0 || errno == ERANGE || n > MAX_SEQ) return 0;
        switch (i) {
            case 0: s->seq = n; break;
            case 1: if (n > INT_MAX) return 0; s->pid = (int)n; break;
            case 2: s->start = (unsigned long long)n; break;
            case 3: s->sent_ms = n; break;
            default: s->slices = n; break;
        }
        seen |= 4u << i;
    }
    /* Sent on this same clock, so never after now. */
    return seen == 127 && s->seq > 0 && s->sent_ms <= mono_ns() / 1000000LL;
}

/* "QEH 1 key=value ...". Every key the format has must be there; unknown keys
 * are skipped, so a later probe can add some without a new version. */
static int parse(char *msg, struct sample *s) {
    char *save = NULL;
    char *tok = strtok_r(msg, " \n", &save);
    if (!tok || strcmp(tok, "QEH") != 0) return 0;
    tok = strtok_r(NULL, " \n", &save);
    if (!tok || strcmp(tok, "1") != 0) return 0;
    unsigned seen = 0;
    memset(s, 0, sizeof(*s));
    while ((tok = strtok_r(NULL, " \n", &save)) != NULL) {
        char *eq = strchr(tok, '=');
        if (!eq) return 0;
        *eq = '\0';
        const char *v = eq + 1;
        char *end = NULL;
        if (strcmp(tok, "gen") == 0) {
            if (strlen(v) == 0 || strlen(v) >= sizeof(s->gen) || strspn(v, "0123456789abcdef") != strlen(v)) return 0;
            strcpy(s->gen, v);
            seen |= 1;
            continue;
        }
        static const char *numeric[] = {"seq", "pid", "start", "root", "window", "visible", "planck", "decks", NULL};
        int known = 0;
        for (int i = 0; numeric[i]; i++) known |= strcmp(tok, numeric[i]) == 0;
        if (!known) continue;
        errno = 0;
        long long n = strtoll(v, &end, 10);
        if (!*v || *end || n < 0 || errno == ERANGE || n > MAX_SEQ) return 0;
        /* Flags are 0 or 1 and the deck count small, checked before any
         * narrowing, so 4294967297 cannot become 1. */
        if ((strcmp(tok, "root") == 0 || strcmp(tok, "window") == 0 || strcmp(tok, "visible") == 0 ||
             strcmp(tok, "planck") == 0) && n > 1)
            return 0;
        if (strcmp(tok, "decks") == 0 && n > MAX_DECKS) return 0;
        if (strcmp(tok, "seq") == 0) { s->seq = n; seen |= 2; }
        else if (strcmp(tok, "pid") == 0) { if (n > INT_MAX) return 0; s->pid = (int)n; seen |= 4; }
        else if (strcmp(tok, "start") == 0) { s->start = (unsigned long long)n; seen |= 8; }
        else if (strcmp(tok, "root") == 0) { s->root = (int)n; seen |= 16; }
        else if (strcmp(tok, "window") == 0) { s->window = (int)n; seen |= 32; }
        else if (strcmp(tok, "visible") == 0) { s->visible = (int)n; seen |= 64; }
        else if (strcmp(tok, "planck") == 0) { s->planck = (int)n; seen |= 128; }
        else if (strcmp(tok, "decks") == 0) { s->decks = (int)n; seen |= 256; }
    }
    return seen == 511 && s->seq > 0;
}

/* What the kernel and /proc say about a datagram's sender. */
struct sender {
    int has_cred;
    int pid;
    int is_engine;
    int in_unit;
    unsigned long long start;
    /* --app: whether the process whose generation is held still lives. */
    int held_lives;
};

static void take(char *msg, const struct sender *from) {
    st.received++;
    if (!from->has_cred) { st.no_credentials++; return; }
    if (!from->is_engine) { st.not_engine++; return; }
    if (!from->in_unit) { st.outside_unit++; return; }
    struct sample s;
    if (!(app_mode ? parse_app : parse)(msg, &s)) { st.malformed++; return; }
    if (s.pid != from->pid || from->start == 0 || s.start != from->start) { st.identity_mismatch++; return; }

    long long now = mono_ns();
    struct generation *g = &st.g;
    int same_process = g->active && g->pid == s.pid && g->start == s.start;
    if (app_mode && g->active && !same_process && from->held_lives) { st.other_process++; return; }
    if (g->active && !same_process && s.start < g->start) { st.old_generation++; return; }
    if (same_process) {
        for (int i = 0; i < st.n_retired; i++)
            if (strcmp(st.retired[i], s.gen) == 0) { st.old_generation++; return; }
    }
    if (!same_process || strcmp(g->gen, s.gen) != 0) {
        /* A new probe in the same process retires the one before it; a new
         * process forgets the old process's probes with its samples. */
        if (same_process) {
            if (st.n_retired == RETIRED) { st.old_generation++; return; }
            strcpy(st.retired[st.n_retired++], g->gen);
        } else {
            st.n_retired = 0;
        }
        memset(g, 0, sizeof(*g));
        g->active = 1;
        g->pid = s.pid;
        g->start = s.start;
        strcpy(g->gen, s.gen);
        g->first_seq = s.seq;
        g->last_seq = s.seq - 1;
        g->first_rx_ns = now;
        st.generations++;
    }
    if (s.seq <= g->last_seq) { st.out_of_order++; return; }
    if (s.seq > g->last_seq + 1) {
        g->gaps++;
        g->missed += (unsigned long long)(s.seq - g->last_seq - 1);
    }
    g->last_seq = s.seq;
    g->last_rx_ns = now;
    g->accepted++;
    g->root = s.root;
    g->window = s.window;
    g->visible = s.visible;
    g->planck = s.planck;
    g->decks = s.decks;
    strcpy(g->build, s.build);
    g->last_sent_ns = s.sent_ms * 1000000LL;
    g->slices = (unsigned long long)s.slices;
}

#ifdef __linux__
static volatile sig_atomic_t stopping;
static void on_signal(int sig) { (void)sig; stopping = 1; }

/* Take one datagram, 0 when there is none. */
static int receive(int fd) {
    char buf[2048];
    char ctl[CMSG_SPACE(sizeof(struct ucred))];
    struct iovec iov = {.iov_base = buf, .iov_len = sizeof(buf) - 1};
    struct msghdr m = {.msg_iov = &iov, .msg_iovlen = 1, .msg_control = ctl, .msg_controllen = sizeof(ctl)};
    ssize_t n = recvmsg(fd, &m, MSG_DONTWAIT);
    if (n < 0) return 0;
    buf[n] = '\0';
    struct ucred cred = {0};
    int has = 0;
    for (struct cmsghdr *c = CMSG_FIRSTHDR(&m); c; c = CMSG_NXTHDR(&m, c)) {
        if (c->cmsg_level == SOL_SOCKET && c->cmsg_type == SCM_CREDENTIALS) {
            memcpy(&cred, CMSG_DATA(c), sizeof(cred));
            has = 1;
        }
    }
    struct sender from = {.has_cred = has && !(m.msg_flags & MSG_TRUNC), .pid = cred.pid};
    if (from.has_cred) {
        from.is_engine = exe_is(cred.pid, exe_path);
        from.in_unit = in_unit(cred.pid);
        from.start = start_ticks_of(cred.pid);
        from.held_lives = app_mode && st.g.active && start_ticks_of(st.g.pid) == st.g.start &&
                          exe_is(st.g.pid, exe_path);
    }
    take(buf, &from);
    return 1;
}

static int serve(void) {
    const char *session = getenv("MONTERO_SESSION");
    size_t sl = session ? strlen(session) : 0;
    if (sl > 32 || (sl && strspn(session, "abcdefghijklmnopqrstuvwxyzABCDEFGHIJKLMNOPQRSTUVWXYZ0123456789._-") != sl)) {
        /* MONTERO treats such a value as unset, and so does the probe. */
        sl = 0;
    }
    snprintf(st.channel, sizeof(st.channel), "montero/%.*s%sqengine/health", (int)sl, sl ? session : "",
             sl ? "/" : "");
    st.pid = (int)getpid();
    st.start = start_ticks_of(st.pid);
    st.started_ns = mono_ns();
    read_boot_id(st.boot_id, sizeof(st.boot_id));

    int fd = socket(AF_UNIX, SOCK_DGRAM | SOCK_CLOEXEC, 0);
    if (fd < 0) { perror("healthcollector: socket"); return 1; }
    int one = 1;
    if (setsockopt(fd, SOL_SOCKET, SO_PASSCRED, &one, sizeof(one)) != 0) {
        perror("healthcollector: SO_PASSCRED");
        return 1;
    }
    struct sockaddr_un addr;
    memset(&addr, 0, sizeof(addr));
    addr.sun_family = AF_UNIX;
    size_t nl = strlen(st.channel);
    memcpy(addr.sun_path + 1, st.channel, nl); /* [0] = '\0': abstract */
    if (bind(fd, (struct sockaddr *)&addr, (socklen_t)(offsetof(struct sockaddr_un, sun_path) + 1 + nl)) != 0) {
        fprintf(stderr, "healthcollector: bind @%s: %s\n", st.channel, strerror(errno));
        return 1;
    }
    signal(SIGTERM, on_signal);
    signal(SIGINT, on_signal);
    fprintf(stderr, "healthcollector: listening on @%s for %s in %s\n", st.channel, exe_path, unit);
    last_turn = mono_ns();
    write_state();

    long long last_write = mono_ns();
    while (!stopping) {
        struct pollfd p = {.fd = fd, .events = POLLIN};
        int r = poll(&p, 1, 500);
        turn();
        if (r > 0 && (p.revents & POLLIN)) {
            /* The application's samples say when they were sent, so a state written
             * with later ones still queued would have it staler than it is. More
             * than the queue holds is a sender that never stops. */
            for (int i = 0; receive(fd) && app_mode && i < 1024; i++) {
            }
        }
        long long now = mono_ns();
        if (r > 0 || now - last_write >= 500000000LL) {
            write_state();
            last_write = now;
        }
    }
    unlink(state_path);
    return 0;
}
#else
static int serve(void) {
    fprintf(stderr, "healthcollector: serve needs Linux\n");
    return 1;
}
#endif

/* A line of --app's replay: its fields up to the payload, each ended by a tab. */
static int replay_app_line(char *line, long long *ms, struct sender *from, char **payload) {
    char *f[6];
    for (int i = 0; i < 6; i++) {
        char *tab = strchr(line, '\t');
        if (!tab) return 0;
        *tab = '\0';
        f[i] = line;
        line = tab + 1;
    }
    *ms = atoll(f[0]);
    *from = (struct sender){.has_cred = strcmp(f[1], "-") != 0, .pid = atoi(f[1]),
                            .is_engine = strcmp(f[2], exe_path) == 0, .in_unit = atoi(f[3]),
                            .start = strtoull(f[4], NULL, 10), .held_lives = atoi(f[5])};
    *payload = line;
    return 1;
}

static int replay(void) {
    char line[4096];
    snprintf(st.channel, sizeof(st.channel), "montero/qengine/health");
    st.pid = 1;
    replay_now = 0;
    while (fgets(line, sizeof(line), stdin)) {
        long long ms;
        if (app_mode) {
            struct sender from;
            char *payload;
            if (!replay_app_line(line, &ms, &from, &payload)) continue;
            replay_now = ms * 1000000LL;
            take(payload, &from);
            continue;
        }
        char pid[32], exe[4096];
        int unit_ok, off = 0;
        unsigned long long start;
        if (sscanf(line, "%lld %31s %4095s %d %llu %n", &ms, pid, exe, &unit_ok, &start, &off) != 5 || !off) continue;
        replay_now = ms * 1000000LL;
        struct sender from = {.has_cred = strcmp(pid, "-") != 0, .pid = atoi(pid), .is_engine = strcmp(exe, exe_path) == 0,
                              .in_unit = unit_ok, .start = start};
        take(line + off, &from);
    }
    print_state(stdout);
    return 0;
}

static int snapshot(void) {
    char *buf = NULL;
    size_t len = 0;
    const char *error = "null";
    FILE *f = fopen(state_path, "r");
    if (!f) {
        error = errno == ENOENT ? "\"missing\"" : "\"unreadable\"";
    } else {
        buf = malloc(65536);
        len = buf ? fread(buf, 1, 65535, f) : 0;
        fclose(f);
        if (buf) buf[len] = '\0';
        while (len && (buf[len - 1] == '\n' || buf[len - 1] == ' ')) buf[--len] = '\0';
        if (!len) error = "\"empty\"";
    }
    printf("{\"v\":%d,\"now_mono_ns\":%lld,\"error\":%s,\"state\":%s}\n", STATE_VERSION, mono_ns(), error,
           len ? buf : "null");
    free(buf);
    return 0;
}

int main(int argc, char **argv) {
    if (argc < 2) {
        fprintf(stderr, "usage: healthcollector serve|snapshot [--unit U] [--exe PATH] [--state PATH] [--app]\n");
        return 2;
    }
    for (int i = 2; i < argc; i += 2) {
        if (strcmp(argv[i], "--app") == 0) { app_mode = 1; i--; continue; }
        if (i + 1 == argc) break;
        if (strcmp(argv[i], "--unit") == 0) unit = argv[i + 1];
        else if (strcmp(argv[i], "--exe") == 0) exe_path = argv[i + 1];
        else if (strcmp(argv[i], "--state") == 0) state_path = argv[i + 1];
        else { fprintf(stderr, "healthcollector: unknown option %s\n", argv[i]); return 2; }
    }
    if (strcmp(argv[1], "serve") == 0) return serve();
    if (strcmp(argv[1], "snapshot") == 0) return snapshot();
    if (strcmp(argv[1], "replay") == 0) return replay();
    fprintf(stderr, "healthcollector: unknown command %s\n", argv[1]);
    return 2;
}
