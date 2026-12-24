# Virtax itself, as the system under test

Three of Virtax's own control nodes, the `virtax-control` that comes with the release, run inside Virtax machines, and
Ramify forks and breaks them as it does etcd. They keep their state with Raft, so they make promises of the same kind.

```bash
targets/virtax/build                                       # the checker, and a copy of the installed virtax-control
ramify explore targets/virtax/control.toml
```

Virtax's binaries are not in this repository: `build` copies the one that your own Virtax install runs. To see the bug
below, put the `virtax-control` of 0.1.17 or 0.1.18 in `bin` instead.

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
