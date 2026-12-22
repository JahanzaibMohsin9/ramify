# Virtax itself, as the system under test

Three of Virtax's own control nodes, the `virtax-control` that comes with the release, run inside Virtax machines, and
Ramify forks and breaks them as it does etcd. They keep their state with Raft, so they make promises of the same kind.

```bash
targets/virtax/build                                       # the checker, and a copy of the installed virtax-control
ramify explore targets/virtax/control.toml
```

Virtax's binaries are not in this repository: `build` copies the one that your own Virtax install runs.

## What it found in Virtax 0.1.17

**A control node whose host loses power may never be sent another change, until the leader restarts.** It comes back, it
answers, it hears the leader's heartbeats, and nothing reports a problem. But it stays where it was. The cluster looks
like three copies and is two, and the next loss stops it.

The leader sends changes over a connection without pings, keepalive or time limit
([network.rs](https://github.com/boxd-sh/virtax/blob/8257df1452b1a319fff4d8ae78135dc0499abeaa/cluster/src/raft/network.rs#L70)).
When the power goes after the follower's kernel took a request and before the program answered it, the leader has
nothing to send again, so nothing tells it that the other end is gone, and it goes on waiting. Heartbeats have a
connection of their own, and recover. When the kernel had not taken the request yet, TCP sends it again, and the leader
finds out by itself, but that can take half a minute.

Here is how that is known, and not only suspected:

- The stuck leader still has a connection established that does not exist on the follower.
- One stuck cluster was watched for five minutes. 58 ms after the leader's process was restarted, the follower had
  everything.
- If this is the reason, a follower that is slow for a moment when the power goes must be lost nearly every time.
  `cut-power control.toml 24 6 30 busy` stops its process for half a second first: **24 of 24** had not come to a new
  change 30 s later. (Without the compaction described below it was 8 of 12; the other 4 came after 26 to 29 s.)
- With one line changed, so that the leader uses the pinged connection that Virtax has for other purposes
  ([fixed.patch](fixed.patch)): **0 of 24**, all back within about 4 s.
- It is not Ramify's doing: it also happens in clusters that were booted new and never captured or forked.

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
targets/virtax/cut-power targets/virtax/control-fixed.toml 24 6 30 busy
```
