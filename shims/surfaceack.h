/* What a panel's shim answers to a command that asks, shared by mpcsurface and
 * midisurface.
 *
 * A write to their fifo says nothing of what became of it. So each makes a file
 * beside its fifo as it starts, FIFO.ack, and a line that begins with a token,
 *
 *   @TOKEN button play 80
 *
 * gets one line there once the command is done, its release included:
 *
 *   TOKEN ok              handed to a port the application has open
 *   TOKEN error REASON    not known here, or nobody to hand it to; a REASON
 *                         that begins with "the release" is a press that
 *                         nobody took back
 *
 * ok says nothing of what the application did with it. A line without a token
 * is worked as it always was and answered by nothing, and a caller that finds
 * no FIFO.ack has a shim from before this. Only the last answer is kept.
 */
#ifndef SURFACEACK_H
#define SURFACEACK_H
#include <fcntl.h>
#include <stdio.h>
#include <string.h>
#include <unistd.h>

static int ack_fd = -1;

/* Why the command under way cannot have worked, the first reason there was. */
static const char *trouble;

static void refuse(const char *why) {
    if (!trouble) trouble = why;
}

/* How often a release that was not taken is tried again, and 20 ms between: a
 * second, which whoever waits for the answer allows for. */
#define RELEASE_TRIES 50

/* The release never went. This outweighs what was said before, since the
 * caller has a button that is still down. */
static void lost_release(void) {
    trouble = "the release was not taken, so it may still be down";
}

/* What became of a message: nobody had the panel open, somebody had and did
 * not take it, everybody took it. */
enum { NOBODY, LOST, TAKEN };

static void ack_open(const char *fifo) {
    char path[256];
    if (snprintf(path, sizeof path, "%s.ack", fifo) >= (int)sizeof path) return;
    /* Not one left by the process before, whose answers are not this one's. */
    unlink(path);
    ack_fd = open(path, O_WRONLY | O_CREAT | O_EXCL | O_CLOEXEC, 0600);
}

/* Begin a line: put its token, or nothing, in token, and return the command. */
static char *ack_begin(char *line, char token[33]) {
    int n = 0;
    token[0] = '\0';
    trouble = NULL;
    if (line[0] != '@' || sscanf(line, "@%32s%n", token, &n) != 1) return line;
    return line + n;
}

static void ack_end(const char *token) {
    char answer[128];
    if (!token[0] || ack_fd < 0) return;
    int n = trouble ? snprintf(answer, sizeof answer, "%s error %s\n", token, trouble)
                    : snprintf(answer, sizeof answer, "%s ok\n", token);
    if (ftruncate(ack_fd, 0) < 0 || pwrite(ack_fd, answer, (size_t)n, 0) != n)
        fprintf(stderr, "surface: could not answer a command\n");
}
#endif
