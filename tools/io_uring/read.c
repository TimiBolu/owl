#include "ring.h"
/* Random reads of 16 KiB, so many at once. depth 0 is pread. */
int main(int argc, char **argv) {
    const char *path = argv[1]; int direct = atoi(argv[2]), depth = atoi(argv[3]), n = atoi(argv[4]);
    size_t total = 1u << 30, size = 16384;
    int fd = open(path, O_RDWR|O_CREAT, 0600);
    char *buf; if (posix_memalign((void**)&buf, 4096, 1 << 20)) DIE("memalign"); memset(buf, 7, 1 << 20);
    if (lseek(fd, 0, SEEK_END) < (off_t)total) { for (size_t at = 0; at < total; at += 1 << 20) if (pwrite(fd, buf, 1 << 20, at) != 1 << 20) DIE("fill"); fsync(fd); }
    close(fd);
    fd = open(path, O_RDONLY | (direct ? O_DIRECT : 0)); if (fd < 0) DIE("reopen");
    if (!direct) for (size_t at = 0; at < total; at += 1 << 20) if (pread(fd, buf, 1 << 20, at) < 0) DIE("warm");
    srand(1);
    size_t blocks = total / size;
    struct rusage a, b; getrusage(RUSAGE_SELF, &a); double began = now_us();
    if (depth == 0) for (int i = 0; i < n; i++) { if (pread(fd, buf, size, (rand() % blocks) * size) != (ssize_t)size) DIE("pread"); }
    else {
        struct ring r; ring_init(&r, depth);
        int sent = 0, done = 0;
        for (; sent < depth && sent < n; sent++) ring_sqe(&r, IORING_OP_READ, fd, buf + sent * size, size, (rand() % blocks) * size, sent);
        struct io_uring_cqe c;
        while (done < n) { ring_enter(&r, 1); while (ring_pop(&r, &c)) { if (c.res != (int)size) DIE("short"); done++; if (sent < n) { ring_sqe(&r, IORING_OP_READ, fd, buf + c.user_data * size, size, (rand() % blocks) * size, c.user_data); sent++; } } }
    }
    double wall = now_us() - began; getrusage(RUSAGE_SELF, &b);
    printf("%-9s %-14s depth %2d  reads/s %8.0f  %6.1f us each  cpu %5.1f us\n", direct ? "disk" : "cached", depth ? "io_uring" : "pread", depth ? depth : 1, n / wall * 1e6, wall / n, (cpu_us(&b) - cpu_us(&a)) / n);
    return 0;
}
