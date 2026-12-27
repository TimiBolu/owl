# io_uring against what Owl does now

Measured 2026-12-27 on an i7-1185G7 laptop (4 cores, 8 threads), Linux 7.0,
ext4 on a WDC SN530, a consumer NVMe drive with a volatile write cache. The
programs are in [tools/io_uring](../tools/io_uring). The laptop was in light
other use, so read small differences as none.

## Recommendation

Do not move to io_uring now. On the two paths Owl spends its time on, durable
commits and request and reply over TCP, it was no faster. It is much faster for
many random reads from disk at once, which Owl does not yet ask for.

## What Owl does now

- **Commit:** one `pwrite` to a log whose space is already written, then one
  `fdatasync` shared by the commits waiting at that moment.
- **Network:** a thread to each connection, with a blocking receive and send.
- **Reads:** from memory once loaded. A row not in memory is read with `pread`,
  one at a time.

## Commits

One durable write at a time, 1,000 each, two rounds, 4 KiB. At 64 KiB the
differences were within the spread between rounds.

| Way | p50 µs | CPU µs |
|---|---:|---:|
| `pwrite`, `fdatasync` (Owl) | 246–249 | 10 |
| `pwritev2` with `RWF_DSYNC` | 245–249 | 9–13 |
| `O_DIRECT`, `fdatasync` | 244–245 | 9 |
| `O_DIRECT`, `RWF_DSYNC` (forced unit access) | 220–221 | 13–15 |
| io_uring, linked write and `fsync` | 263–264 | 20 |
| io_uring, `O_DIRECT`, `RWF_DSYNC` | 221 | 11 |

The time is the drive's. The one gain, about a tenth, comes from forced unit
access, which needs no io_uring: it needs `O_DIRECT`, so log frames padded to
4 KiB, and a drive that honours it.

## Request and reply

A server answering 64-byte requests with 256 bytes over loopback, the clients on
the same machine. "Work" is time spent on each request before answering; 10 µs
is near an Owl point read. Requests a second, two rounds:

| Server | 1 conn | 8 conns | 64 conns |
|---|---|---|---|
| **No work** | | | |
| A thread each, receive and send (Owl) | 100–126k | 357–399k | 285–380k |
| A thread each, io_uring | 96–115k | 313–345k | 265–295k |
| 4 event loops, epoll | 95–118k | 247–318k | 262–288k |
| 4 event loops, io_uring | 96–111k | 251–294k | 267–292k |
| **10 µs work** | | | |
| A thread each, receive and send (Owl) | 48–50k | 203–246k | 216–226k |
| A thread each, io_uring | 49–51k | 188–228k | 211–216k |
| 4 event loops, epoll | 48–51k | 192–198k | 195–201k |
| 4 event loops, io_uring | 48–50k | 188–196k | 188–193k |

Owl's present shape was the fastest or level everywhere. A bare exchange cost
the server 4–6 µs of CPU at one connection, against about 14.5 µs for a whole
Owl binary point read, and io_uring did not lower it: it saves entries to the
kernel, not the work of TCP. Event loops used about 3 µs less CPU a request
under load with work, and answered fewer requests.

## Random reads

16 KiB reads scattered over a 1 GiB file, reads a second, two rounds:

| Way | From disk (`O_DIRECT`) | From the page cache |
|---|---:|---:|
| `pread` (Owl) | 11.5–11.9k | 795–804k |
| io_uring, 1 at a time | 11.6–12.0k | 738–741k |
| io_uring, 8 at a time | 70–75k | 794–796k |
| io_uring, 32 at a time | 127–135k | 755–775k |

The gain is from having many reads outstanding, and only from disk. Owl would
first have to know which rows a query will need and ask for them together. Once
it does, threads or `posix_fadvise(WILLNEED)` should be measured beside
io_uring; neither was here.

## What adopting it would cost

- **Where it runs:** Linux only, so the present code stays for macOS and Windows.
- **Containers:** the default seccomp profiles of
  [Docker](https://docs.docker.com/engine/security/seccomp/) and containerd 2.x
  refuse it. A server in a container would fall back unless its operator allowed
  it.
- **Shape:** the large gains published come from designing execution around it.
  [Jasny et al.](https://arxiv.org/abs/2512.04859) measured 1.06× from swapping
  it in for the older asynchronous interface in a storage engine, and 2.05× after
  redesigning for batching. The same
  paper found linking a write to its `fsync` no faster than doing them in turn,
  which matches the table above.

## What would move writes instead

With one write in ten at 8 clients, Owl answers about 23,000 requests a second
and PostgreSQL about 39,000. A sync takes about 250 µs here whichever way it is
asked for. What can change is who waits for it: every read now waits for writes
not yet on disk, related or not. Removing that wait, unsafely, gained about 30%
at 8 clients. [READS_AHEAD_OF_SYNC_DESIGN.md](READS_AHEAD_OF_SYNC_DESIGN.md)
is the safe way to do it.

## Look again when

- data larger than memory is a target, so that reads go to disk; or
- the drives have power-loss protection, where a sync takes microseconds and the
  cost of asking for it starts to show.

## Not measured

Checkpoint writes; a real network between machines; SQPOLL, which gives a core
to polling; zero-copy send, which the paper found worse below about 1 KiB; and
any server drive. The network figures are from a stand-in, not from Owl.
