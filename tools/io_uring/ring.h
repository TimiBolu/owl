#define _GNU_SOURCE
#include <errno.h>
#include <fcntl.h>
#include <linux/io_uring.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/resource.h>
#include <sys/syscall.h>
#include <sys/uio.h>
#include <time.h>
#include <unistd.h>
#define DIE(x) do { perror(x); exit(1); } while (0)
struct ring { int fd; unsigned *sqh, *sqt, *sqm, *sqa, *cqh, *cqt, *cqm; struct io_uring_sqe *sqes; struct io_uring_cqe *cqes; unsigned queued; };
static void ring_init(struct ring *r, unsigned entries) {
    struct io_uring_params p = {0};
    p.flags = IORING_SETUP_SINGLE_ISSUER | IORING_SETUP_DEFER_TASKRUN;
    r->fd = syscall(__NR_io_uring_setup, entries, &p);
    if (r->fd < 0) DIE("io_uring_setup");
    char *sq = mmap(0, p.sq_off.array + p.sq_entries * 4, PROT_READ|PROT_WRITE, MAP_SHARED, r->fd, IORING_OFF_SQ_RING);
    char *cq = mmap(0, p.cq_off.cqes + p.cq_entries * sizeof(struct io_uring_cqe), PROT_READ|PROT_WRITE, MAP_SHARED, r->fd, IORING_OFF_CQ_RING);
    r->sqes = mmap(0, p.sq_entries * sizeof(struct io_uring_sqe), PROT_READ|PROT_WRITE, MAP_SHARED, r->fd, IORING_OFF_SQES);
    r->sqh = (void*)(sq + p.sq_off.head); r->sqt = (void*)(sq + p.sq_off.tail); r->sqm = (void*)(sq + p.sq_off.ring_mask); r->sqa = (void*)(sq + p.sq_off.array);
    r->cqh = (void*)(cq + p.cq_off.head); r->cqt = (void*)(cq + p.cq_off.tail); r->cqm = (void*)(cq + p.cq_off.ring_mask); r->cqes = (void*)(cq + p.cq_off.cqes);
    r->queued = 0;
}
static struct io_uring_sqe *ring_sqe(struct ring *r, int op, int fd, const void *addr, unsigned len, uint64_t off, uint64_t data) {
    unsigned tail = *r->sqt, i = tail & *r->sqm;
    struct io_uring_sqe *s = &r->sqes[i];
    memset(s, 0, sizeof *s);
    s->opcode = op; s->fd = fd; s->addr = (uintptr_t)addr; s->len = len; s->off = off; s->user_data = data;
    r->sqa[i] = i;
    __atomic_store_n(r->sqt, tail + 1, __ATOMIC_RELEASE);
    r->queued++;
    return s;
}
static void ring_enter(struct ring *r, unsigned wait) {
    int n = syscall(__NR_io_uring_enter, r->fd, r->queued, wait, IORING_ENTER_GETEVENTS, NULL, 0);
    if (n < 0) { if (errno == EINTR) return; DIE("io_uring_enter"); }
    r->queued -= n;
}
static int ring_pop(struct ring *r, struct io_uring_cqe *out) {
    unsigned head = *r->cqh;
    if (head == __atomic_load_n(r->cqt, __ATOMIC_ACQUIRE)) return 0;
    *out = r->cqes[head & *r->cqm];
    __atomic_store_n(r->cqh, head + 1, __ATOMIC_RELEASE);
    return 1;
}
static double now_us(void) { struct timespec t; clock_gettime(CLOCK_MONOTONIC, &t); return t.tv_sec * 1e6 + t.tv_nsec / 1e3; }
static double cpu_us(struct rusage *u) { return (u->ru_utime.tv_sec + u->ru_stime.tv_sec) * 1e6 + u->ru_utime.tv_usec + u->ru_stime.tv_usec; }
static int by_value(const void *a, const void *b) { double x = *(const double*)a, y = *(const double*)b; return (x > y) - (x < y); }
