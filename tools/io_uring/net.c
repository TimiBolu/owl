#include "ring.h"
#include <arpa/inet.h>
#include <netinet/tcp.h>
#include <pthread.h>
#include <signal.h>
#include <sys/epoll.h>
#include <sys/socket.h>
#include <sys/wait.h>
#define ASK 64
#define ANSWER 256
#define LOOPS 4
static double work_us;
static void work(void) { if (work_us > 0) { double t = now_us(); while (now_us() - t < work_us) {} } }
static int full(int fd, char *p, int n) { while (n) { ssize_t g = recv(fd, p, n, 0); if (g <= 0) return 0; p += g; n -= g; } return 1; }
static void *by_thread(void *arg) {
    int fd = (intptr_t)arg; char in[ASK], out[ANSWER] = {0};
    while (full(fd, in, ASK)) { work(); if (send(fd, out, ANSWER, 0) != ANSWER) break; }
    return 0;
}
/* A thread to a connection, sending an answer and waiting for the next in one call. */
static void *by_ring_thread(void *arg) {
    int fd = (intptr_t)arg; char in[ASK], out[ANSWER] = {0};
    struct ring r; ring_init(&r, 4);
    ring_sqe(&r, IORING_OP_RECV, fd, in, ASK, 0, 1)->msg_flags = MSG_WAITALL;
    struct io_uring_cqe c;
    for (;;) {
        ring_enter(&r, 1);
        while (ring_pop(&r, &c)) {
            if (c.user_data != 1) continue;
            if (c.res != ASK) return 0;
            work();
            struct io_uring_sqe *s = ring_sqe(&r, IORING_OP_SEND, fd, out, ANSWER, 0, 2); s->flags = IOSQE_CQE_SKIP_SUCCESS;
            ring_sqe(&r, IORING_OP_RECV, fd, in, ASK, 0, 1)->msg_flags = MSG_WAITALL;
        }
    }
}
struct loop { int fds[256], n; char in[256][ASK]; };
static void *by_epoll(void *arg) {
    struct loop *l = arg; char out[ANSWER] = {0};
    int ep = epoll_create1(0);
    for (int i = 0; i < l->n; i++) { struct epoll_event e = {.events = EPOLLIN, .data.u32 = i}; epoll_ctl(ep, EPOLL_CTL_ADD, l->fds[i], &e); }
    struct epoll_event es[256];
    for (;;) {
        int got = epoll_wait(ep, es, 256, -1);
        for (int k = 0; k < got; k++) { int i = es[k].data.u32; if (!full(l->fds[i], l->in[i], ASK)) { epoll_ctl(ep, EPOLL_CTL_DEL, l->fds[i], 0); continue; } work(); if (send(l->fds[i], out, ANSWER, 0) != ANSWER) return 0; }
    }
}
static void *by_uring_loop(void *arg) {
    struct loop *l = arg; static char out[ANSWER];
    struct ring r; ring_init(&r, 512);
    for (int i = 0; i < l->n; i++) ring_sqe(&r, IORING_OP_RECV, l->fds[i], l->in[i], ASK, 0, i)->msg_flags = MSG_WAITALL;
    struct io_uring_cqe c;
    for (;;) {
        ring_enter(&r, 1);
        while (ring_pop(&r, &c)) {
            if (c.user_data == 9999 || c.res != ASK) continue;
            int i = c.user_data; work();
            ring_sqe(&r, IORING_OP_SEND, l->fds[i], out, ANSWER, 0, 9999)->flags = IOSQE_CQE_SKIP_SUCCESS;
            ring_sqe(&r, IORING_OP_RECV, l->fds[i], l->in[i], ASK, 0, i)->msg_flags = MSG_WAITALL;
        }
    }
}
static double until;
static void *client(void *arg) {
    struct sockaddr_in *a = arg; int fd = socket(AF_INET, SOCK_STREAM, 0), one = 1;
    if (connect(fd, (void*)a, sizeof *a)) DIE("connect");
    setsockopt(fd, IPPROTO_TCP, TCP_NODELAY, &one, sizeof one);
    char out[ASK] = {0}, in[ANSWER]; long n = 0; double warm = until - 3e6;
    for (double t; (t = now_us()) < until;) { if (send(fd, out, ASK, 0) != ASK || !full(fd, in, ANSWER)) DIE("ask"); if (t > warm) n++; }
    close(fd);
    return (void*)n;
}
int main(int argc, char **argv) {
    static const char *names[] = {"thread each, recv+send", "thread each, io_uring", "4 loops, epoll", "4 loops, io_uring"};
    int mode = atoi(argv[1]), conns = atoi(argv[2]); work_us = atof(argv[3]);
    signal(SIGPIPE, SIG_IGN);
    int ls = socket(AF_INET, SOCK_STREAM, 0), one = 1;
    struct sockaddr_in a = {.sin_family = AF_INET, .sin_addr.s_addr = htonl(INADDR_LOOPBACK)}; socklen_t len = sizeof a;
    if (bind(ls, (void*)&a, sizeof a) || listen(ls, 256) || getsockname(ls, (void*)&a, &len)) DIE("listen");
    pid_t server = fork();
    if (server == 0) {
        static struct loop loops[LOOPS];
        pthread_t t;
        for (int i = 0; i < conns; i++) {
            int fd = accept(ls, 0, 0); setsockopt(fd, IPPROTO_TCP, TCP_NODELAY, &one, sizeof one);
            if (mode < 2) pthread_create(&t, 0, mode ? by_ring_thread : by_thread, (void*)(intptr_t)fd);
            else { struct loop *l = &loops[i % LOOPS]; l->fds[l->n++] = fd; }
        }
        if (mode >= 2) for (int i = 0; i < LOOPS; i++) if (loops[i].n) pthread_create(&t, 0, mode == 2 ? by_epoll : by_uring_loop, &loops[i]);
        for (;;) pause();
    }
    close(ls);
    until = now_us() + 4e6;
    pthread_t ts[256]; long total = 0, all = 0;
    for (int i = 0; i < conns; i++) pthread_create(&ts[i], 0, client, &a);
    for (int i = 0; i < conns; i++) { void *n; pthread_join(ts[i], &n); total += (long)n; }
    kill(server, SIGKILL);
    struct rusage u; int st; wait4(server, &st, 0, &u);
    all = total * 4 / 3; /* the second of warm-up answered too */
    printf("%-24s conns %2d work %2.0f us  req/s %7.0f  server cpu %5.1f us/req\n", names[mode], conns, work_us, total / 3.0, cpu_us(&u) / all);
    return 0;
}
