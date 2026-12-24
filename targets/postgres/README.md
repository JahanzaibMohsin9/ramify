# PostgreSQL

A primary and two replicas, unmodified, under steady writes. A write is acknowledged once one of the replicas has it on its disk too. The checks ask for three promises: the replicas follow the primary, an acknowledged write is never lost, and all three hold the same rows.

```bash
targets/postgres/build                                              # the load and the checker; needs Go
ramify explore targets/postgres/14.18.toml --faults kill,power
targets/postgres/quiet targets/postgres/14.18.toml 48 45 6          # the experiment below
```

## What was found

Replicas that stop following, in three ways. In all of them the primary carries on and nothing is lost, but whoever reads from a replica sees old data.

`quiet` measures it: it cuts the primary's power for 1.5 s under load, ends the load, and asks whether the replicas get one small write made after that. In a quiet database that is all there is. Each try is a fork of the same healthy cluster.

On two servers:

| PostgreSQL | Did not follow | What ended it |
|---|---|---|
| 14.0 | 4 of 48 | not 2 minutes of small writes, nor 2 MB more and 2 minutes after that; only a new start of the replica |
| 14.15 | 10 of 24 | 2 MB more, within a second |
| 14.16 | 12 of 72 | the same |
| 14.18 | 14 of 48 | the same |
| 14.19 | none of 48 | |
| 14.20 | none of 48 | |
| 14.25 | none of 72 | |
| 18.7 | none of 24 | |

On one server, 5 of 24 on 14.15 did not follow, and none of 24 on each of 14.16, 14.25 and 18.7. So one server might have told us that 14.16 is fine. The logs are in [results/postgres](../../results/postgres).

**In 14.0, a replica can be stuck for good.** The primary died while a long record lay across the end of a log segment, came back, and wrote over the record's first half, which the replica had already. The replica then logged `invalid contrecord length` more than 200 times. It got neither the small writes of 2 minutes nor 2 MB more. Starting it anew cured it. This is a known bug, fixed in 14.1.

**In 14.15, a replica can loop.** It asks for the same page again and again, and logs `invalid magic number 0000 in log segment ..., offset 1040384` every half second. We opened one such cluster: after a minute of silence and 200 small writes, the replica was still 17 MB behind, while the other followed ([log](../../results/postgres/how-long-14.15-loop.log)). This is known too, and fixed in 14.16.

**Up to 14.18, replicas can wait for the end of a record that will never come.** Both replicas have the whole log, and leave the last part of it unapplied, up to 1.8 MB here. Nothing is logged. As soon as enough new log arrives, they go on. In a busy database nobody would notice; in a quiet one it lasts. In one fork that we opened, it lasted for 5 minutes of silence and 26 small writes, and ended with the 27th, when the log reached its next page ([log](../../results/postgres/how-long-14.15-waits.log)).

We did not know this one, and 14.16 was meant to be our example of a version without bugs. The release notes we read first did not explain it, so we measured the releases in between: 14.18 has it, 14.19 does not. Between the two is [a commit](https://github.com/postgres/postgres/commit/bedfdb85b0a344c84b04c234339075d676b7b608) that describes the same wait. Its message and the release notes speak of logical decoding only, but the code it changes also reads the log for a replica's replay. We take that to be the cure, and have not built 14.18 with that commit alone to prove it.

## What explorations find

`quiet` is an experiment for a bug that is known already. These are searches: 60 branches of each version, with kills and power cuts, the same seed, and a check that gives a replica 60 s in which to move on.

| PostgreSQL | Findings | |
|---|---|---|
| 14.0 | none | on two servers |
| 14.15 | none | on two servers |
| 14.18 | 1 | on one server; both replicas had the whole log and left its end unapplied |
| 14.19 | none | on one server |
| 18.7 | none | on two servers, with every kind of fault and with moves; made with an earlier check, which gave a replica 25 s |

The walk back from the finding in 14.18 blames the kill of the primary, and nothing before it:

```
  8ebc800d  ....................  0 of 12 broken (0 to 24%)    the last point known to be well
  7c06aea4  ....................  0 of 12 broken (0 to 24%)    after: at 258 ms cut the power of 3, off 294 ms
  53ee3f42  ....................  0 of 12 broken (0 to 24%)    after: at 658 ms kill postgres on 3, down 42 ms
  b3039f54  #################### 12 of 12 broken (76 to 100%)  after: at 613 ms kill postgres on 1, down 257 ms
```

In these searches a kill reached PostgreSQL's first process only, and the others end by themselves when they notice; a stall stopped that one alone. Since v0.1.1 both reach every process at once. `quiet` cuts the power, and is not touched by this.

Taken again, that kill did it in 3 of 12. Finding nothing in 14.0 and 14.15 says how rare these bugs are in a search, not that they are gone: the table above has them. An earlier search of 14.15 did run into the loop.

## What it took to believe it

- **Late is not stuck.** The first check gave a replica 25 s, and the second counted those that stood still for 25 s. Both blamed replicas that caught up later: with hundreds of MB to fetch from a busy disk, one can stand still for that long. Now it is 60 s. `how-long` opens a finding and watches what ends it: silence, or one small write after another.
- **Clocks.** The clock of a fork jumps ahead by as much as its group point is old, and PostgreSQL's replication timeouts go by the wall clock. It dropped both replicas, until we had TCP find the dead connections (see [start](start)).
- **The segments are 1 MB, not 16**, so that their ends come more often, and the load writes a long record now and then, as an outbox does. All three bugs are about records that go on in the next page or segment.
