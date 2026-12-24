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
