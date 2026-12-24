# Power cuts that lose what was never flushed

A database that says "written" has to have flushed first. Whether it did shows only when the power goes at a bad moment, and a virtual machine is kinder than a server there: cutting its power loses its memory, but its disk keeps every write that the kernel had handed over, flushed or not.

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
ramify explore targets/drive/careless.toml --faults power     # promises without flushing: must be found
scripts/drive-check                                           # the same by hand, with e2fsck as a second opinion
```
