# Virtax itself, as the system under test

Three of Virtax's own control nodes, the `virtax-control` that comes with the release, run inside Virtax machines, and
Ramify forks and breaks them as it does etcd. They keep their state with Raft, so they make promises of the same kind.

```bash
targets/virtax/build                                       # the checker, and a copy of the installed virtax-control
ramify explore targets/virtax/control.toml
```

Virtax's binaries are not in this repository: `build` copies the one that your own Virtax install runs. To see the bug
below, put the `virtax-control` of 0.1.17 or 0.1.18 in `bin` instead.

## What it found in Virtax 0.1.20, fixed in 0.1.21

**A leader that loses its power while it sends its state leaves the node it was sending to behind for good.** A node that
is far behind gets the whole state from the leader. If the leader's host goes halfway, no later leader can bring that
node up to date. It answers and votes, but its state stays where it was until its own process is started again. If the
other follower goes too, two of three nodes are up, and changes are no longer answered.

The node takes a lock before it receives a state, and then waits for the next piece without a time limit
([replica.rs](https://github.com/boxd-sh/virtax/blob/v0.1.20/cluster/src/replica.rs#L128)). A leader that is gone without
a word sends none, and the connection has no keepalive. So that wait does not end, and each later leader waits for the
lock until it gives up. Unlike in the first bug, the new leader logs that it cannot bring the node up to date.

`ramify explore` met it in 4 of 40 futures with power cuts, and in 2 of 40 in a second run. Five of the six were watched
for 4 more minutes with no load (`late`), and stayed behind. All five held connections to leaders that no longer knew them.

The walk back pointed at it. In one of those futures node 2 is the one that stays behind, and three nodes had lost their
power, node 2 first. That did it no harm. It turned when node 1 went, which led then:

```
  627e1a17  ....................  0 of 10 broken (0 to 28%)    the last point known to be well
  a6b396e2  ....................  0 of 10 broken (0 to 28%)    after: at 500 ms cut the power of 2, off 202 ms
  55033425  #################### 10 of 10 broken (72 to 100%)  after: at 129 ms cut the power of 1, off 193 ms
  b32d8623  #################### 10 of 10 broken (72 to 100%)  after: at 149 ms cut the power of 3, off 149 ms
```

Taken again ten times, that step never broke: the leader has to go in the instant in which it sends its state.

`cut-sender` then shows it without Ramify and without a virtual machine: three `virtax-control` as plain processes, and
the leader's network namespace deleted while it sends its state, or once it has.

| Behind at the end | leader gone halfway | leader gone after it |
|---|---|---|
| 0.1.20 as released, 30 s | 3 of 3 | none of 3 |
| 0.1.20 as released, 10 minutes | 2 of 2 | none of 2 |
| 0.1.20 built from its source, 30 s | 3 of 3 | none of 3 |
| the same with [a limit on the wait](fixed-0.1.20.patch), 30 s | none of 3 | none of 3 |
| **0.1.21 as released**, 60 s | **none of 3** | none of 3 |
| 0.1.19 as released, 30 s | 2 of 2 | none of 2 |
| 0.1.17 as released, 30 s | 2 of 2 | none of 2 |

The link of the leader is slowed there, so that there is a "halfway" to hit. The futures of `explore` had no slow link.
With that limit in place, 180 more futures, with every kind of fault, had nothing wrong. Nor had 1,296 futures of 0.1.20 as released, on GitHub's runners, with every kind of fault but power cuts: it takes one of those.
0.1.21 as released had nothing wrong in 1,463 futures with kills, power cuts, stalls and partitions, 696 of them with a power cut ([logs](../../results/virtax/0.1.21)). One more never ended: a wait of Ramify's own had no limit, and has one now. Nor had 0.1.26, in 768 futures ([logs](../../results/virtax/0.1.26)), nor the [upgrade to it](../virtax-upgrade/README.md). Nor had 0.1.27, in 1,487 futures, 738 of them with a power cut ([logs](../../results/virtax/0.1.27)). One more could not be judged: a worker had not let go of a disk in time.

The logs are in [results/virtax/0.1.20](../../results/virtax/0.1.20).

We reported it on 25 December, and the Virtax team confirmed it with a test of its own and fixed it the same day:
[boxd-sh/virtax#2052](https://github.com/boxd-sh/virtax/issues/2052), fixed by
[#2061](https://github.com/boxd-sh/virtax/pull/2061), released in 0.1.21. A node now gives up a state whose next
piece has not come for 20 seconds. Workers and ingress nodes take in the state the same way, so the same held for them.

The workflow [locked-out](../../.github/workflows/locked-out.yml) runs `cut-sender` with both releases on GitHub's own
machines, for 60 s each. On 0.1.20 the node was behind at every check, in 3 of 3. On 0.1.21 it was behind at one of 10
checks and up to date at the end, in 3 of 3 ([log](../../results/virtax/0.1.21/cut-sender.log)).

## What it found in Virtax 0.1.17, fixed in 0.1.19

**A control node whose host loses power may be sent no more changes until the leadership changes.** It comes back, it
answers, it hears the leader's heartbeats, and nothing reports a problem. But it stays where it was. The cluster looks
like three copies and is two, and the next loss stops it. In a calm cluster, that can last long. Release 0.1.18 has it
too. We reported it, and the Virtax team confirmed the cause and fixed it in 0.1.19:
[boxd-sh/virtax#1903](https://github.com/boxd-sh/virtax/issues/1903). They found that it reached further than we had seen: workers
and ingress nodes receive their changes over the same path.

The leader sends changes over a connection without pings, keepalive or time limit
([network.rs](https://github.com/boxd-sh/virtax/blob/8257df1452b1a319fff4d8ae78135dc0499abeaa/cluster/src/raft/network.rs#L70)).
When the power goes after the follower's kernel took a request and before the program answered it, the leader has
nothing to send again, so nothing tells it that the other end is gone, and it goes on waiting. Heartbeats have a
connection of their own, and recover. An election ends it, because the leader then starts its replication anew.

Here is how that is known, and not only suspected. In all of these the follower's process was stopped for half a second
before the power went, so that the leader was sure to be waiting for it. The first row is `calm`, the second `cut-power ... busy`; the logs are
in [results/virtax](../../results/virtax):

| | 0.1.17 | 0.1.18 | 0.1.17 with [one line changed](fixed.patch) | 0.1.19 |
|---|---|---|---|---|
| The load ends with the power cut | 4 of 4 stayed behind for all of 10 minutes | 4 of 4 stayed behind for all of 5 minutes | 4 of 4 were up to date at every check | 4 of 4 were up to date at every check, for 5 minutes |
| The load goes on, on a crowded host with frequent elections | 24 of 24 caught up, after about 38 to 54 s | 24 of 24 caught up, after about 37 to 67 s | 24 of 24 caught up, within 3 s | 24 of 24 caught up, within 5 s |

- The last column is from two days later, with 0.1.19 under Ramify too. To be sure that the test still caught the bug
  there, 0.1.17's control nodes ran beside it: 4 of 4 stayed behind for all of the 2 minutes.
- The stuck leader still has a connection established that does not exist on the follower. Neither of them logs a
  warning.
- In the eight calm clusters that stayed behind, the leader's process was then restarted, and the next change reached
  every node within 150 ms.
- Without the stop, under load, 7 of 24 took 8 to 100 s, and the rest less than 5 s.
- It is not Ramify's doing: it also happens in clusters that were booted new and never captured or forked.
- One thing is not explained: in one cluster that stayed under heavy load for 10 minutes, the follower had not caught up
  60 s after the leader's restart. The Virtax team did not reproduce it, and puts it down to our test: it purges the log
  every two seconds, so under load a node that needs the whole state keeps coming back to a log already cut past it. We
  have not tested that.

### How Ramify came to it

It was in the third future of the first exploration:

```
BROKEN  branch 3  at 184 ms cut the power of 3, off 83 ms | run on for 1500 ms | at 320 ms isolate 2 for 477 ms
        nodes follow (member 1): 10.200.0.3 answers, but has not come to a change that was agreed 30 s ago
```

Was it the power cut, or the partition? `ramify walkback` says when it was settled:

```
  9f807b57  ....................  0 of 12 broken (0 to 24%)    the last point known to be well
  00fdedfc  #################### 12 of 12 broken (76 to 100%)  after: at 184 ms cut the power of 3, off 83 ms
  8bbdd2ef  #################### 12 of 12 broken (76 to 100%)  after: run on for 1500 ms
  ccd1f80b  #################### 12 of 12 broken (76 to 100%)  after: at 320 ms isolate 2 for 477 ms
```

And `ramify blame` takes that future again 64 times, each with a random half of its faults:

```
   8 of 32 broken (13 to 42%)  with: at 184 ms cut the power of 3, off 83 ms
   0 of 32 broken (0 to 11%)   without: at 184 ms cut the power of 3, off 83 ms
   2 of 32 broken (2 to 20%)   with: at 320 ms isolate 2 for 477 ms
   6 of 32 broken (9 to 35%)   without: at 320 ms isolate 2 for 477 ms
what matters: at 184 ms cut the power of 3, off 83 ms
```

Which messages does it take? In another run on 0.1.17, over two servers, it turned when member 2 lost its power. `ramify why` took that step again 224 times. In each it held back what one member sends to another, from 150 ms before the cut to 150 ms after it, and then let it go, so that nothing was lost:

```
  ####................  7 of 32 broken (11 to 39%)  nothing held back
  #########........... 14 of 32 broken (28 to 61%)  held back: 1 to 2
  ########............ 12 of 32 broken (23 to 55%)  held back: 1 to 3
  #######............. 11 of 32 broken (20 to 52%)  held back: 2 to 1
  ##..................  3 of 32 broken (3 to 24%)   held back: 2 to 3
  #######............. 11 of 32 broken (20 to 52%)  held back: 3 to 1
  ....................  0 of 32 broken (0 to 11%)   held back: 3 to 2   <- without it, less often
it takes what went from 3 to 2 within 150 ms of it
```

Member 3 led at that moment. We had asked three forks of it before `why` had answered, and expected this line, because we knew the cause by then: it lies in what a leader has on its way to a follower whose power goes. In a first run, 2 to 1 was the one with none of 32 ([both](../../results/why)).

### What we got wrong at first

We first watched for 30 s only, and took a follower that was late for one that was lost. The check "nodes follow" still
waits 30 s, so what it reports is a follower that is that late, not that it never comes.

Nothing that was acknowledged was lost in any future, and nodes that had caught up never differed.

## The load and the checks

`ctlcheck` makes, changes and removes networks through the control API, eight writers on each member, and notes on disk
what it asked for and what was acknowledged. Every node is told to snapshot its state and purge its log every two
seconds, so that recovery from a snapshot is met often. (The bug above does not need that.) At the end of each future,
with no more faults and no more load, a network is made as a mark. Once a node has come to the mark, it has applied
everything agreed before it.

- **nodes follow**: every node that answers comes to the mark within 30 s.
- **nodes agree**: at the mark, all three hold the same.
- **acknowledged changes are kept**: at the mark, each node holds all that was acknowledged.
- **no node finds itself wrong**: Virtax compares its state with a second copy, and says so in its log when they differ.

Each node is asked directly. Virtax's own client starts at the node it is given, but then follows the leader. The first
version of this checker did not know that, and did not wait for the mark: it reported 14 broken futures, all of them a
follower that was a few milliseconds behind, which Virtax says a follower may be. They were false alarms.

## Can it find anything?

A check that finds nothing says little unless it is known to find something. [planted.patch](planted.patch) puts a
bug into Virtax's source: a node that restarts skips the first entry of its log after its snapshot. Ramify finds it, and
the walk back points at the kill.

```bash
git clone https://github.com/boxd-sh/virtax && git -C virtax checkout 8257df1452b1    # 0.1.17
SOURCE=$PWD/virtax targets/virtax/build
ramify explore targets/virtax/control-planted.toml
targets/virtax/calm targets/virtax/control.toml 4 300
targets/virtax/calm targets/virtax/control-fixed.toml 4 300
```
