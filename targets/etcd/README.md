# etcd

Three etcd members under steady writes, and two promises: all members hold the same data, and an acknowledged write is never lost. Ramify is told nothing about these bugs.

| Scenario | etcd | What must happen |
|---|---|---|
| [3.5.1.toml](3.5.1.toml) | has [issue 13766](https://github.com/etcd-io/etcd/issues/13766): a killed member can lose track of what it had applied, and skip writes | members differ, sooner or later |
| [3.5.3.toml](3.5.3.toml) | has the fix | nothing is found |
| [defrag-3.5.5.toml](defrag-3.5.5.toml) | has [14685](https://github.com/etcd-io/etcd/pull/14685): a member that dies around a defragmentation applies some writes twice. Each member is defragmented every 300 ms, far more often than anyone would | members differ, soon |
| [defrag-3.5.6.toml](defrag-3.5.6.toml) | has the fix | nothing is found |
| [current.toml](current.toml) | 3.7.5, the newest when this was written | nobody knows; nothing was found in 150 branches |
| [drive.toml](drive.toml) | 3.7.5 on [the drive](../../docs/drives.md) that loses what was not flushed, defragmented every 3 s | nothing was found in 40 branches with power cuts |
| [no-fsync.toml](no-fsync.toml) | the same, told not to flush (`--unsafe-no-fsync`) | broken in 17 of 40, and 16 could not be told |
| [no-fsync-plain.toml](no-fsync-plain.toml) | the same, on the machine's own disk | broken in 24 of 40, and 10 could not be told. A plain power cut finds this too: what the kernel had not written yet is lost with its memory |

```bash
targets/etcd/build          # fetches the releases and builds the checker; needs Go
ramify explore targets/etcd/defrag-3.5.5.toml --faults kill
ramify walkback targets/etcd/defrag-3.5.5.toml runs/etcd-defrag-3.5.5-... --zoom 60
```

`check/` is the load and the checker. It exits with 0 for a promise kept, 1 for one broken, and 2 when it cannot tell, such as when the members never settle.

A checked write never uses a key again. An earlier version counted up in one key, and once blamed etcd 3.5.3 for losing a write: the count went from 40 back to 20. The key's history, read in a fork of that very cluster, showed that write 20 had timed out and landed late, over 40. That is allowed: a write whose answer never came may still take effect.

## What was found

| etcd | Known bug | Broken futures |
|---|---|---|
| 3.5.1 | [a killed member can end up with different data](https://github.com/etcd-io/etcd/blob/main/Documentation/postmortems/v3.5-data-inconsistency.md), for good, and etcd does not notice | 5 of 240 |
| 3.5.3 | fixed | none of 240 |
| 3.5.5, defragmented often | [writes applied twice](https://github.com/etcd-io/etcd/pull/14685) when a member dies around a defragmentation | 3 of the first 5, in 24 s |
| 3.5.6, defragmented often | fixed | none of 80 |
| 3.7.5, the newest when this was written | none known | none of 150 |

The same seed, faults and checks are used for each pair. For 3.5.1 and 3.5.3, chance alone would put all five on the side with the bug once in 33 times.

One of the futures of 3.5.1 had six faults, among them a power cut, a clock that jumped back by 39 s, and two kills. The walk back finds the one that did it:

```
  976c5c95  ....................  0 of 12 broken (0 to 24%)    the last point known to be well
  a4cf8bbd  #################### 12 of 12 broken (76 to 100%)  after: at 721 ms kill etcd on 1, down 90 ms
  84f57d58  #################### 12 of 12 broken (76 to 100%)  after: at 731 ms deafen 1 for 403 ms
  a7d358b0  #################### 12 of 12 broken (76 to 100%)  after: at 421 ms kill etcd on 1, down 408 ms
```

`walkback --zoom` then takes the guilty step again, with group points *within* it, until it breaks once more:

```
  5cc96082  ....................  0 of 12 broken (0 to 24%)    just before the fault
  994ba7c1  #################### 12 of 12 broken (76 to 100%)  while the fault holds
  7d52b594  #################### 12 of 12 broken (76 to 100%)  just after the fault
```

"While the fault holds" is a cluster in which etcd is dead and has not been started again. All its futures are broken already, so the damage was in etcd's files the moment it died, and its restart only revealed it. Both sides of that moment are live clusters that you can open with `ramify fork`.

`blame` gave no answer for either etcd bug, and says so. The kill does its harm only at the right instant: taken again, that step broke 1 time in 12, and none of the 64 futures of `blame` broke. It needs a fault that does harm often enough. In a second run on the bug in Virtax it had no answer for the same reason, while the walk back was as sharp as in the first.
