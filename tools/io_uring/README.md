Three programs behind [docs/IO_URING_COMPARISON.md](../../docs/IO_URING_COMPARISON.md).
They call io_uring directly, so they need no library. Linux only.

```bash
for p in commit read net; do gcc -O2 -o $p $p.c -lpthread; done
```

```bash
./commit FILE MODE BYTES COUNT   # MODE 0-5, one durable write at a time
./read FILE DIRECT DEPTH COUNT   # DEPTH 0 is pread
./net MODE CONNECTIONS WORK_US   # MODE 0-3
```

`commit` writes a 256 MiB file and `read` a 1 GiB one. Put them on the disk
being measured, not on a tmpfs.
