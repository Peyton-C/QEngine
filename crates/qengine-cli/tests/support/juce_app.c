/* A stand-in for MPC to try shims/qengine-health in: its main thread takes the name
 * JUCE gives it, makes its message queue, an eventfd, takes another name and then
 * waits in poll on the queue and on stdin, whose lines are what a message would be.
 *
 *   juce_app            the loop
 *   juce_app child MS   the start of one and MS of its loop, for a second process
 */
#define _GNU_SOURCE
#include <dirent.h>
#include <errno.h>
#include <poll.h>
#include <pthread.h>
#include <signal.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/eventfd.h>
#include <sys/prctl.h>
#include <sys/resource.h>
#include <sys/time.h>
#include <sys/wait.h>
#include <time.h>
#include <unistd.h>

static int queue;
static volatile int tick_ms;

static long long now_ms(void) {
    struct timespec t;
    clock_gettime(CLOCK_MONOTONIC, &t);
    return t.tv_sec * 1000LL + t.tv_nsec / 1000000;
}

static void hold(int ms) {
    struct timespec t = {ms / 1000, ms % 1000 * 1000000L};
    while (nanosleep(&t, &t) != 0) {
    }
}

/* Other threads: one that posts to the queue as a JUCE timer does, and one that
 * waits on it all the time, which is not the UI thread waiting on it. */
static void *ticker(void *a) {
    uint64_t one = 1;
    for (;;) {
        int ms = tick_ms;
        hold(ms ? ms : 20);
        if (ms && write(queue, &one, sizeof(one)) < 0) return a;
    }
}

static void *watcher(void *a) {
    struct pollfd p = {.fd = queue, .events = POLLIN};
    for (;;) {
        poll(&p, 1, 700);
        hold(20);
    }
    return a;
}

static void *swapper(void *a) {
    int fd[2];
    hold(200);
    return pipe(fd) == 0 && dup2(fd[0], queue) == queue ? a : NULL;
}

static void on_alarm(int sig) { (void)sig; }

static void queue_loop(int ms) {
    long long end = now_ms() + ms;
    while (now_ms() < end) {
        struct pollfd p = {.fd = queue, .events = POLLIN};
        poll(&p, 1, 100);
    }
}

static int count_fds(void) {
    int n = 0;
    DIR *d = opendir("/proc/self/fd");
    while (readdir(d)) n++;
    closedir(d);
    return n;
}

int main(int argc, char **argv) {
    /* One made before the thread has its name is not the queue. */
    int other = eventfd(0, 0);
    prctl(PR_SET_NAME, "JUCE Message Thread");
    queue = eventfd(0, EFD_NONBLOCK);
    int second = eventfd(0, 0);
    prctl(PR_SET_NAME, "MPC 3 Main");
    if (argc > 2) {
        queue_loop(atoi(argv[2]));
        return 0;
    }
    /* A signal is this thread's, whoever else there is. */
    sigset_t alarm_only;
    sigemptyset(&alarm_only);
    sigaddset(&alarm_only, SIGALRM);
    signal(SIGALRM, on_alarm);
    pthread_t t;
    pthread_sigmask(SIG_BLOCK, &alarm_only, NULL);
    pthread_create(&t, NULL, ticker, NULL);
    pthread_sigmask(SIG_UNBLOCK, &alarm_only, NULL);
    printf("ready %d\n", (int)getpid());
    fflush(stdout);
    long returns = 0;
    for (;;) {
        struct pollfd p[2] = {{.fd = queue, .events = POLLIN}, {.fd = 0, .events = POLLIN}};
        int r = poll(p, 2, -1);
        returns++;
        if (r <= 0) {
            printf("poll without a timeout gave %d\n", r);
            return 1;
        }
        uint64_t v;
        if (p[0].revents & POLLIN) (void)!read(queue, &v, sizeof(v));
        if (!p[1].revents) continue;
        char line[256];
        if (read(0, line, 1) != 1) return 0;
        size_t n = 1;
        while (line[n - 1] != '\n' && n < sizeof(line) - 1 && read(0, line + n, 1) == 1) n++;
        line[n - 1] = '\0';
        char *arg = strchr(line, ' ');
        if (arg) *arg++ = '\0';
        int ms = arg ? atoi(arg) : 0;
        if (strcmp(line, "tick") == 0) {
            tick_ms = ms;
            printf("ok\n");
        } else if (strcmp(line, "watch") == 0) {
            pthread_create(&t, NULL, watcher, NULL);
            printf("ok\n");
        } else if (strcmp(line, "returns") == 0) {
            printf("%ld\n", returns);
            returns = 0;
        } else if (strcmp(line, "hold") == 0) {
            hold(ms);
            printf("ok\n");
        } else if (strcmp(line, "other") == 0) {
            /* A wait of the UI thread's that is not its loop's. */
            struct pollfd o[2] = {{.fd = other, .events = POLLIN}, {.fd = second, .events = POLLIN}};
            printf("%d\n", poll(o, 2, ms));
        } else if (strcmp(line, "wait") == 0 || strcmp(line, "many") == 0) {
            struct pollfd set[20];
            nfds_t k = line[0] == 'w' ? 1 : 20;
            for (nfds_t i = 0; i < k; i++) set[i] = (struct pollfd){.fd = i ? other : queue, .events = POLLIN, .revents = 99};
            errno = E2BIG;
            long long from = now_ms();
            int got = poll(set, k, ms);
            int e = errno;
            printf("%d %lld %d %d %d\n", got, now_ms() - from, e == E2BIG, set[0].revents, set[k - 1].revents);
        } else if (strcmp(line, "signal") == 0) {
            /* One that comes in a later piece ends the wait as it would end one poll. */
            struct itimerval in = {.it_value = {ms / 1000, ms % 1000 * 1000}};
            struct pollfd q = {.fd = queue, .events = POLLIN};
            long long from = now_ms();
            setitimer(ITIMER_REAL, &in, NULL);
            errno = 0;
            int got = poll(&q, 1, 5000);
            int e = errno;
            printf("%d %d %lld\n", got, e == EINTR, now_ms() - from);
        } else if (strcmp(line, "fork") == 0) {
            pid_t c = fork();
            if (c == 0) {
                /* Short waits and one long enough to be cut, were this the application. */
                queue_loop(ms / 2);
                long long from = now_ms();
                /* For nothing: the queue is the parent's too, and posted to there. */
                struct pollfd q = {.fd = queue};
                int got = poll(&q, 1, ms / 2);
                _exit(got == 0 && now_ms() - from >= ms / 2 ? 0 : 1);
            }
            int st = 1;
            printf("%d\n", waitpid(c, &st, 0) == c && st == 0);
        } else if (strcmp(line, "spawn") == 0) {
            pid_t c = fork();
            if (c == 0) {
                execl(arg, arg, "child", "900", (char *)NULL);
                _exit(1);
            }
            int st = 1;
            printf("%d\n", waitpid(c, &st, 0) == c && st == 0);
        } else if (strcmp(line, "fds") == 0) {
            printf("%d\n", count_fds());
        } else if (strcmp(line, "reuse") == 0) {
            /* The queue's number, given to something else. */
            int fd[2];
            printf("%d\n", pipe(fd) == 0 && dup2(fd[0], queue) == queue);
        } else if (strcmp(line, "swap") == 0) {
            /* The same while the UI thread waits on it, and how often it woke. */
            struct pollfd q = {.fd = queue, .events = POLLIN};
            struct rusage before, after;
            pthread_create(&t, NULL, swapper, NULL);
            long long from = now_ms();
            getrusage(RUSAGE_THREAD, &before);
            int got = poll(&q, 1, ms);
            getrusage(RUSAGE_THREAD, &after);
            printf("%d %lld %ld\n", got, now_ms() - from, after.ru_nvcsw - before.ru_nvcsw);
        } else {
            printf("? %s\n", line);
        }
        fflush(stdout);
    }
}
