# Power cuts that lose what was never flushed

A database that says "written" has to have flushed first. Cutting a virtual machine's power shows some of the mistakes, as what is still in the kernel's memory is lost. But the machine's disk keeps every write that the kernel had handed over, flushed or not, and in the order they came. A server's drive does not.

So a plain power cut finds an etcd that was told not to flush, in 24 of 40 futures here, and needs no such drive. What it cannot find is a program that takes a write for lasting because the drive has answered it, or that counts on the order of two writes with no flush between them.

One line in a scenario takes that kindness away:

```toml
drive = "/data"
```

`/data` is then a drive of its own in every member. A real drive answers a write once that is in its cache, and only a flush makes it lasting. This one does the same, and when Ramify cuts the power, it draws what becomes of the cache:

| What is kept of the cache | When a real drive does that |
|---|---|
| nothing | it had not begun to write it out |
| the first part of it | it wrote it out in order |
| any part of it, each block by itself | it wrote it out in the order that suited it, as most do |

Before the cut the kernel is also made to write some changed pages of some files to the drive, as it does by itself at any time.

```
BROKEN  at 727 ms cut the power of 1, off 169 ms, its drive keeping 89% of its cache, any of it
```

The draw is kept in the journal, so `walkback` and `blame` cut the same way again.

## Nothing is made up

What an app finds after such a cut is what the same kernel and the same file system leave on such a drive. That is so because Ramify knows nothing of files. The agent serves one file over FUSE, puts a loop device on it, and mounts a plain ext4 from that:

```
app  ->  ext4  ->  loop device  ->  FUSE  ->  the agent: cache  ->  the machine's disk
                         a flush goes all the way down
```

A flush of the kernel, from `fsync` or from ext4's own journal, reaches the agent as one, and is over only when everything before it is flushed to the machine's disk. The cache is memory of the agent, so it is captured and forked with the rest of the cluster, and a fork's power can be cut with the cache of that very moment.

A block of 4 KiB is written whole or not at all, as drives with 4 KiB sectors do. So Ramify does not test what a torn sector does.

## Is the drive itself right?

If it lost something that was flushed, every finding on it would be false. So it is tested as a system of its own ([targets/drive](../targets/drive)): a program writes records and flushes them, replaces a file by renaming, and all the while writes blocks that it never flushes. After each cut it looks at what is there.

```bash
ramify explore targets/drive/drive.toml --faults power        # nothing may be found
ramify explore targets/drive/careless.toml --faults power     # takes an answered write for lasting: must be found
scripts/drive-check                                           # the same by hand, with e2fsck as a second opinion
```

With the same faults, on Virtax 0.1.19:

| The program | on this drive | on the machine's own disk |
|---|---|---|
| flushes, then promises | broken in 0 of 40 futures | |
| promises once the drive has answered | broken in **16 of 40** | broken in **0 of 40** |

The second row is what the drive is for: a plain power cut found nothing wrong with that program.

In 72 cuts by hand everything flushed was there, and e2fsck had no complaint in 24 checks. When any part of the cache was kept, 14 of 18 cuts left a hole: a write was gone, and one made after it was there. With the other ways to cut there never was one, as it should be.

etcd 3.7.5 keeps its promises on this drive: nothing was found in 40 futures, each with up to three power cuts of its own after those of its past. ([The logs](../results/drive))

## What it costs

In a machine of its own, in three rounds: a flushed write of 4 KiB takes 0.5 to 1.0 ms on this drive, and 0.3 to 0.5 ms on the machine's own disk. Writing 200 MiB and then flushing once is about as fast on both, and depends more on what the server does meanwhile.

A flush waits for the server's disk. When that is at its limit, a flush can take longer than the 5 s that a program has to stand still for a capture, and the capture is given up. Such a future counts as "failed", and says nothing about the app.

## What is new, and what is not

[LazyFS](https://github.com/dsrhaslab/lazyfs) ([paper](https://www.vldb.org/pvldb/vol17/p3017-ramos.pdf), 2024, written with the author of Jepsen) did this first for databases: a FUSE file system with its own page cache, which can be told to forget what was not flushed. It works on files, and this works a layer below, on blocks: the file system here is the kernel's own ext4, with its real journal, and it recovers after the cut as it would on a server. And here the cache belongs to a machine that can be forked, so one moment can have its power cut in many ways.
