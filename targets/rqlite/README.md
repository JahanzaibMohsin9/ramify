# rqlite

Three rqlite members under steady writes, on [the drive](../../docs/drives.md) that loses what was not flushed. The promises: all members hold the same, and an acknowledged write is there, once.

```bash
targets/rqlite/build        # fetches the releases and builds the checker; needs Go
ramify explore targets/rqlite/large.toml --faults power
```

## What it found in 10.10.2 and 10.11.0

**A node may never start again after a power cut.** If the power goes while rqlite writes a snapshot into its database, the file can be left half new, with its old size and time. rqlite checks for that with a checksum in the background, and would then restore from the snapshot. But it opens the damaged file meanwhile. When that fails first, it ends, and the next start does the same.

We reported it on 25 December, and it was fixed the same day: [rqlite/rqlite#3205](https://github.com/rqlite/rqlite/issues/3205), by [#3206](https://github.com/rqlite/rqlite/pull/3206), which is newer than 10.11.0.

The walk back tells the power cut that did it from one that did not:

```
  5313c001  ....................  0 of 10 broken (0 to 28%)     after: member 2 lost its power
  1eb08f68  #################### 10 of 10 broken (72 to 100%)   after: member 3 lost its power
```

With a database of 60 MB we found it in one of 123 futures. Then we opened four forks of that cluster and started the node 30 times in each: it failed 120 times of 120. The data is there: without one small file, `clean_snapshot`, it starts and restores. The snapshots were taken far more often than by default, so that a cut often falls into one.

[half-checkpoint.py](../../results/rqlite/10.11.0/half-checkpoint.py) shows it without virtual machines, from an `rqlited` binary alone:

| | Database | Comes back |
|---|---|---|
| 10.10.2 and 10.11.0 | 2 MB | at the 2nd start |
| 10.10.2 and 10.11.0 | 195 MB | not in 20 starts |
| both, with [six lines changed](trial-fix.patch) | 195 MB | at the 2nd start |

The change is ours, for the test (`build-fixed`, `large-fixed.toml`). The logs are in [results/rqlite/10.11.0](../../results/rqlite/10.11.0).
