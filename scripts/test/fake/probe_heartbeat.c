/* Like MPC, enter poll on a JUCE queue and then stay away from it. The
 * stand-in has its own heartbeat so a running MPC cannot answer for us. */
#include "fake.h"
#include <poll.h>
#include <stdio.h>
#include <sys/eventfd.h>
#include <sys/prctl.h>
#include <unistd.h>

static unsigned sample(void) {
    FILE *f = fopen("/run/qengine-fake/beat", "r");
    if (!f) return 0;
    unsigned pid, seq;
    int ok = fscanf(f, "%u%u", &pid, &seq) == 2 && pid == (unsigned)getpid();
    fclose(f);
    return ok ? seq : 0;
}

void probe_heartbeat(void) {
    if (access("/run/qengine-fake/shims/qengine-health.so", F_OK)) {
        t_skip("heartbeat", "needs the working tree probe");
        return;
    }
    char name[16];
    prctl(PR_GET_NAME, name);
    prctl(PR_SET_NAME, "JUCE Message Thread");
    struct pollfd queue = {eventfd(0, EFD_CLOEXEC), POLLIN, 0};
    prctl(PR_SET_NAME, name);
    int result = poll(&queue, 1, 1200);
    unsigned seq = sample();
    usleep(600000);
    if (result || seq < 2 || sample() != seq)
        t_fail("heartbeat", "poll=%d, sequence=%u", result, seq);
    else
        t_ok("heartbeat", "idle poll advanced, stalled thread did not");
    close(queue.fd);
}
