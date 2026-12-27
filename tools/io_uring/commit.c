#include "ring.h"
/* One durable commit at a time, into a file already written out. */
int main(int argc, char **argv) {
    const char *path = argv[1]; int mode = atoi(argv[2]); size_t size = atoi(argv[3]); int n = atoi(argv[4]);
    static const char *names[] = {"pwrite+fdatasync", "pwritev2 DSYNC", "direct+fdatasync", "direct DSYNC (FUA)", "uring write+fsync linked", "uring direct DSYNC"};
    int direct = mode == 2 || mode == 3 || mode == 5;
    size_t total = 256u << 20;
    char *buf; if (posix_memalign((void**)&buf, 4096, 1 << 20)) DIE("memalign"); memset(buf, 7, 1 << 20);
    int fd = open(path, O_RDWR|O_CREAT, 0600); if (fd < 0) DIE("open");
    if (lseek(fd, 0, SEEK_END) < (off_t)total) { for (size_t at = 0; at < total; at += 1 << 20) if (pwrite(fd, buf, 1 << 20, at) != 1 << 20) DIE("fill"); fsync(fd); }
    close(fd);
    fd = open(path, O_RDWR | (direct ? O_DIRECT : 0)); if (fd < 0) DIE("reopen");
    struct ring r; if (mode >= 4) ring_init(&r, 8);
    double *lat = malloc(n * sizeof *lat);
    struct rusage a, b; getrusage(RUSAGE_SELF, &a); double began = now_us();
    size_t at = 0; struct iovec v = {buf, size};
    for (int i = 0; i < n; i++, at += size) {
        if (at + size > total) at = 0;
        double t = now_us();
        if (mode == 0 || mode == 2) { if (pwrite(fd, buf, size, at) != (ssize_t)size || fdatasync(fd)) DIE("write"); }
        else if (mode == 1 || mode == 3) { if (pwritev2(fd, &v, 1, at, RWF_DSYNC) != (ssize_t)size) DIE("pwritev2"); }
        else {
            struct io_uring_sqe *s = ring_sqe(&r, IORING_OP_WRITE, fd, buf, size, at, 1);
            int want = 1;
            if (mode == 4) { s->flags = IOSQE_IO_LINK; s = ring_sqe(&r, IORING_OP_FSYNC, fd, 0, 0, 0, 2); s->fsync_flags = IORING_FSYNC_DATASYNC; want = 2; }
            else s->rw_flags = RWF_DSYNC;
            int got = 0; struct io_uring_cqe c;
            while (got < want) { ring_enter(&r, want - got); while (ring_pop(&r, &c)) { if (c.res < 0) { errno = -c.res; DIE("cqe"); } got++; } }
        }
        lat[i] = now_us() - t;
    }
    double wall = now_us() - began; getrusage(RUSAGE_SELF, &b);
    qsort(lat, n, sizeof *lat, by_value);
    printf("%-26s size %5zu  p50 %7.0f us  p99 %7.0f us  commits/s %6.0f  cpu %5.1f us\n", names[mode], size, lat[n/2], lat[n*99/100], n / wall * 1e6, (cpu_us(&b) - cpu_us(&a)) / n);
    return 0;
}
