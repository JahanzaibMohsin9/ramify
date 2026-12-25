# Ramify

**Fork a whole running cluster, break each copy differently, and find the moment it was doomed.**

[Virtax](https://virtax.dev) forks one running machine in well under a second. Ramify does it for a *cluster*: every machine at one consistent instant, with the TCP connections between them still open. On top of that it has four tools:

- **`ramify explore`** grows a tree of futures from one running cluster. Each future gets its own faults (kills, power cuts, partitions, bad networks, stalls, wrong clocks), and at its end the system is asked whether it kept its promises.
- **`ramify walkback`** takes a broken future and forks every point on its path many times, with nothing more going wrong. The share of those futures that break shows *when* the failure became certain, which can be long before anything notices.
- **`ramify blame`** takes the future again many times, each time with a random half of its faults, and shows *which* of them did it.
- **`ramify why`** takes the guilty step again many times, each time with what one member sends to another held back for a moment, and shows *which messages* the failure takes.

It runs on a stock Virtax install and changes nothing in Virtax. All of it was built during the Virtax holiday hackathon, by team Splitbrain.

The forks are quick: a stored group point of three machines is a running cluster again 0.4 s after the command ([recording](results/video/fork-after.cast)).

## What it found

### In Virtax itself

We ran three of Virtax's own control nodes inside Virtax machines, and pointed Ramify at them. In its third future it found a bug that was not among Virtax's issues: **a control node whose host loses power may be sent no more changes until the leadership changes.** It comes back, answers, and hears the leader's heartbeats, and nothing logs a warning. The cluster looks like three copies and is two. We reported it, and **the Virtax team confirmed it and fixed it in 0.1.19**: [boxd-sh/virtax#1903](https://github.com/boxd-sh/virtax/issues/1903). It reached further than we had seen: workers and ingress nodes get their changes over the same path.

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

Member 3 led at that moment. We had asked three forks of it before `why` had answered, and expected this line, because we knew the cause by then: it lies in what a leader has on its way to a follower whose power goes. In a first run, 2 to 1 was the one with none of 32 ([both](results/why)).

The leader waits, with no time limit, for an answer on a connection that the other end no longer knows. In calm clusters it was still waiting when we stopped looking: after 10 minutes in 4 of 4 on release 0.1.17, and after 5 minutes in 4 of 4 on 0.1.18. On 0.1.19, which has the fix, the follower was up to date at every check for 5 minutes, in 4 of 4, while 0.1.17 beside it on the same server was stuck in 4 of 4 again. [targets/virtax](targets/virtax) has the cause, the evidence, and the mistakes of our own on the way there.

**On 0.1.20 it found a second one** ([boxd-sh/virtax#2052](https://github.com/boxd-sh/virtax/issues/2052)). A node that is far behind gets the whole state from the leader. If the leader's power goes in the middle of that, the node waits for the rest without end, and no later leader gets through to it. It still answers and votes. The walk back pointed there: the stuck node's own power cut had done nothing (0 of 10), and the leader's had (10 of 10). [Three plain processes and no virtual machine](targets/virtax/README.md#what-it-found-in-virtax-0120) show it too: behind at 60 of 60 checks in 10 minutes, and at none of 116 when the leader goes just after.

### In rqlite

**In rqlite 10.10.2, and in 10.11.0 from the day we tested it, a node may never start again after a power cut** ([rqlite/rqlite#3205](https://github.com/rqlite/rqlite/issues/3205)). The drive that loses what was not flushed was what it took. If the power goes while rqlite writes a snapshot into its database, the file can be left half new, with its old size and time. rqlite checks for that with a checksum in the background, and would then restore from the snapshot. But it opens the damaged file meanwhile, and when that fails first, it ends, and the next start does the same.

```
  5313c001  ....................  0 of 10 broken (0 to 28%)     after: member 2 lost its power
  1eb08f68  #################### 10 of 10 broken (72 to 100%)   after: member 3 lost its power
```

With a database of 60 MB we found it in one of 123 futures. Then we opened four forks of that cluster and started the node 30 times in each: it failed 120 times of 120. The data is there: without one small file, it starts and restores. The snapshots were taken far more often than by default, so that a cut often falls into one. [A script](results/rqlite/10.11.0/half-checkpoint.py) shows the same without virtual machines, and [six lines](targets/rqlite/trial-fix.patch) were enough for the second start to work.

### In etcd

These bugs were known, and Ramify is not told of them. It knows only two promises: all members hold the same data, and an acknowledged write is never lost.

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

### In PostgreSQL

A primary and two replicas, with the primary's power cut under load, over and over, each time in a fork of the same cluster on two servers. Do the replicas follow afterwards, when little is written?

| PostgreSQL | Tries in which a replica did not follow | |
|---|---|---|
| 14.0 | 4 of 48 | for good; known, fixed in 14.1 |
| 14.18 | 14 of 48 | they have the whole log, and leave its end unapplied until enough more arrives |
| 14.19 | none of 48 | |
| 18.7 | none of 24 | |

We ran into the second one with a version that was to be our example of one without bugs, and its cause was not where we first looked. By trying the releases in between, Ramify showed that 14.19 ended it. That release has a commit for such a wait, but its notes speak of logical decoding only, not of replicas. [targets/postgres](targets/postgres) has the whole story, a third bug, and the mistakes of our check.

An exploration finds it too: one of 60 futures of 14.18, and none of 60 of 14.19. Member 1 is the primary:

```
  8ebc800d  ....................  0 of 12 broken (0 to 24%)    the last point known to be well
  7c06aea4  ....................  0 of 12 broken (0 to 24%)    after: at 258 ms cut the power of 3, off 294 ms
  53ee3f42  ....................  0 of 12 broken (0 to 24%)    after: at 658 ms kill postgres on 3, down 42 ms
  b3039f54  #################### 12 of 12 broken (76 to 100%)  after: at 613 ms kill postgres on 1, down 257 ms
```

"Nothing found" is not a proof that there is no bug, only that these faults did not reach one.

## Measured

On one 16-core server on Google Cloud (n2-standard-16, nested virtualization). [results/](results) has the logs, and `scripts/reproduce` makes them again.

**Are group points consistent?** Four clusters of six machines were captured at the same time, over and over, while every machine streamed to every other (`scripts/under-load`):

| | Forks in which every connection carried on | Stood still: median, longest |
|---|---|---|
| Virtax's captures alone, asked for at the same moment | 38 of 48 | |
| Virtax's pause: pause all, capture all, resume all | 89 of 96 | 1.2 to 1.4 s, 13 s |
| The same, resumed only once every point is ready | 48 of 48 | 2.0 to 2.3 s, 16 s |
| Ramify | 48 of 48 | 0.7 to 0.8 s, 4 s |

The second way looks safe, and mostly is. But when the server is busy, a machine can be resumed before its capture was taken, and then its snapshot is from a later moment than the others. Waiting for every point cures that, and holds the cluster about three times as long as Ramify does. Captures taken one after another broke in 5 of 5 (`ramify selftest --control apart`).

**Does it hold across two servers?** With the members spread over two servers of 8 cores, every fork started on another server than its original, and all connections carried on in 20 of 20. In 20 more, a member was moved to the other server just before each capture, while it ran: all connections carried on through every move and in every fork. Virtax took 0.3 to 2.6 s for a move, and the longest silence on a connection during one was 0.18 s. Captures one after another broke in 20 of 20 here too. `move` is a fault like the others when you have a second server: [how to](docs/two-servers.md).

**How long does the app stand still?** On an idle server, 8 of 10 captures of three machines took less than 0.1 s, one 0.6 s and one 1.5 s. When five clusters are explored at once, half of the captures take less than 1.0 s, nine in ten less than 2.2 s, and the longest of 720 took 4.6 s (etcd 3.5.1). The machines share the server's disks then, and Virtax takes longer.

**Does forking find bugs faster than booting a new cluster for every try? Not here.** The same faults, checks and width, taking turns on the server (`scripts/compare`, measured with the first version of Ramify):

| Each branch starts | Branches a minute | Frequent bug (3.5.5) | Rare bug (3.5.1) |
|---|---|---|---|
| at the end of an earlier branch (the default) | 20 to 22 | 22 of 60 | 3 of 160 |
| always at the first group point | 20 to 24 | 34 of 60 | 2 of 160 |
| at a newly booted cluster | 20 to 22 | 24 of 60 | 0 of 160 |

etcd starts in seconds, so there is little to save, and taking group points costs about as much. For the frequent bug, starting at the first point even did better than growing a tree. The rare bug showed too seldom to tell the three apart. A system that takes minutes to reach an interesting state should gain more, but we have not measured one. What a booted cluster cannot give is the walk back: there is nothing to go back to.

## How a cluster is captured at one instant

Capturing every machine "at the same time" is not enough. If one machine's snapshot is a moment older than another's, the second can hold a reply to something the first has not said yet, and the forked cluster is in a state that never existed.

Each machine runs `ramify-agent`, a Virtax guest service. It carries the traffic between members over an overlay with fixed addresses, so that a fork keeps its addresses and connections. To capture:

1. Every agent freezes its app (the cgroup freezer) and closes its gate on the overlay.
2. When **all** have confirmed, every machine is captured.
3. Virtax's guest module logs `resumed` in the guest right after its snapshot. The agent waits for that, so nobody has to wait for the snapshot to be *stored*.
4. When **all** have been taken, everyone is let go.

Nothing moves between the first snapshot and the last, so nothing can have been received that was not also sent. A packet caught on the wire is lost, and TCP sends it again.

**Every group point is checked for this.** The agents number each packet between members. If any snapshot has received a packet that its sender's snapshot has not sent yet, the capture is refused. The numbers are read again from every fork, before it is let go. This covers what members send each other over the overlay, and nothing that they exchange in other ways.

Virtax sets the clock of a machine to the host's after a capture and in a fork, which would undo a clock fault. The agent moves it back (`scripts/clock`).

If the coordinator dies halfway, each agent lets its machine go by itself. If one member cannot be captured, the group point is removed whole. All state is kept in Virtax labels, so there is no database to lose.

## Power cuts that lose what was not flushed

Cutting a virtual machine's power is kinder than cutting a server's: its memory is lost, but its disk keeps every write that the kernel had handed over, flushed or not, and in the order they came. A program that relies on that looks fine there, and loses data on a server. With `drive = "/data"` in a scenario, that directory lies on a drive that behaves as real ones do. Writes stay in its cache until a flush, and a power cut keeps nothing of the cache, its first part, or any of it.

The agent serves the drive to the guest's kernel, which has its own ext4 on it, with its real journal. So what an app finds after a cut is what this kernel leaves on such a drive, and nothing is made up. The cache is part of the machine, so it is captured and forked too: one moment can lose its power in many ways. [How it works, and how we know that it loses nothing that was flushed](docs/drives.md).

## See it prove itself

[![prove](https://github.com/JahanzaibMohsin9/ramify/actions/workflows/prove.yml/badge.svg)](https://github.com/JahanzaibMohsin9/ramify/actions/workflows/prove.yml)

You need no server to check what is said here. The workflow [prove](https://github.com/JahanzaibMohsin9/ramify/actions/workflows/prove.yml) starts from nothing on GitHub's own machine: it makes that a Virtax cluster, builds Ramify, captures and forks three machines under load, shows that the same test fails when they are captured one after another, finds a real bug of etcd 3.5.5, and walks back to when it was certain. That takes eight minutes. Its log is public, and a fork of this repository can run it too, under Actions.

## Run it

New to all of this? [The tutorial](docs/tutorial.md) goes from an empty server to a real bug, opened at the instant it happened, and then to a test of your own system.

On an empty Ubuntu 26.04 with KVM, `scripts/one-host` makes the server a Virtax cluster first.

You need a [Virtax](https://virtax.dev) cluster of x86-64 hosts (one server is fine; the numbers here were measured on 0.1.17, and it is tested on 0.1.20), with `vx` and `virtax-install`.

**Without building anything**, from the [release](https://github.com/JahanzaibMohsin9/ramify/releases/latest). Virtax changes its guest services only while no machine runs, so stop yours first.

```bash
curl -fsSL https://github.com/JahanzaibMohsin9/ramify/releases/latest/download/ramify-x86_64.tar.gz | tar -xz && cd ramify
scripts/setup path/to/cluster.toml     # registers the agent, a public image, with Virtax
bin/ramify selftest
```

The checkers for etcd, PostgreSQL and rqlite are in it, built. **From the source**, you also need:

- a Linux machine to build on, with Rust 1.100 or newer and a C compiler for musl (`musl-tools` on Debian and Ubuntu);
- [`crane`](https://github.com/google/go-containerregistry), and an image registry that the Virtax hosts reach without a password.

```bash
mkdir -p ~/registry && crane registry serve --address 10.0.0.5:5000 --disk ~/registry &   # if you have no registry
scripts/setup path/to/cluster.toml 10.0.0.5:5000                    # builds, and registers the agent with Virtax
```

The command is then `target/x86_64-unknown-linux-musl/release/ramify`; put it in your `PATH`. Like `vx`, it finds the cluster by `VIRTAX_API` and `VIRTAX_API_KEY`. Then:

```bash
ramify selftest                    # are group points consistent on this cluster?
ramify selftest --control apart    # the same without the protocol: it must fail

targets/etcd/build                 # fetches etcd and builds the checker; needs Go
ramify explore  targets/etcd/defrag-3.5.5.toml --faults kill    # stops at the first finding, mostly within a minute
ramify walkback targets/etcd/defrag-3.5.5.toml runs/etcd-defrag-3.5.5-... --zoom 60
ramify blame    targets/etcd/defrag-3.5.5.toml runs/etcd-defrag-3.5.5-...
ramify why      targets/etcd/defrag-3.5.5.toml runs/etcd-defrag-3.5.5-...    # after the walk back
```

Each run writes `report.html`, one file that needs nothing else, with the tree of futures, the walk-back, the blame, and the messages it takes.

By hand, for any cluster:

```bash
ramify up mirror.gcr.io/library/alpine:3.22 --members 3 -- sleep infinity
ramify run CLUSTER 1 server -- /bin/my-server     # part of the app: frozen, captured and forked with it
ramify point CLUSTER                              # capture all of it
ramify fork POINT                                 # a second cluster, connections and all
ramify exec FORK 2 -- cat /var/log/ramify/server.log
ramify strike SCENARIO FORK STEP                  # break something in it, as an exploration does
ramify check SCENARIO FORK                        # end the load and ask every check, as at the end of one
```

## Test your own system

A scenario is one TOML file: what to run on each member, and commands that exit with 0 when a promise was kept, 1 when it was broken and 2 when they cannot tell. "Cannot tell" is never counted as either. [The tutorial](docs/tutorial.md#6-your-own-system) goes through one. [targets/etcd](targets/etcd), [targets/postgres](targets/postgres) and [targets/virtax](targets/virtax) are complete examples.

## What it does not do

- **It is not a replay.** Two forks of one point drift apart, as two real clusters would. That is why walk-back reports a share with a confidence interval, and never "the" cause.
- A finding is only as good as the checks. They are commands you write, and ours were wrong more than once before they were right.
- **On Virtax 0.1.11 to 0.1.19, a point's disk can now and then be older than its memory** ([boxd-sh/virtax#1987](https://github.com/boxd-sh/virtax/issues/1987), fixed in 0.1.20). In a fork that then loses its power, that can look like a lost write. Every finding here is held against a version without the bug, under the same faults, or was seen in clusters that were never forked. Take a new one of your own as a suspicion until you have done the same.
- It is for a test network. An agent takes any machine on the cluster's private Virtax network at its word, so do not run forks beside machines you do not trust.
- The app stands still while it is captured (see the numbers above). Its clocks see that as a pause.

## What is new, and what is not

Forking one machine is Virtax's work. Others have captured groups of machines, and others explore faults:

- [VNsnap](https://www.cs.purdue.edu/homes/dxu/pubs/VNsnap_Tech_Report.pdf) (Purdue, 2009) takes consistent snapshots of networks of Xen machines, and lets them run on for most of it.
- [Staghorn](https://www.sandia.gov/research/publications/details/staghorn-an-automated-large-scale-distributed-system-analysis-platform-2016-09-01/) (Sandia, 2016) snapshots a whole emulated network of KVM machines, packets in transit included, in order to analyse it.
- [Antithesis](https://antithesis.com) explores a whole system in its own deterministic hypervisor. Walk-back is its idea: its reports have a graph of [bug likelihood](https://antithesis.com/docs/reports/likelihood) over time, made by rewinding a failed run and exploring forward from each point. Antithesis can also replay a run exactly, and Ramify cannot.
- [OpenThesis](https://github.com/openthesis/openthesis) is an open-source explorer that branches from snapshots of a machine.
- [Multiverse](https://github.com/rhedwan/multiverse), another entry of this hackathon, forks whole running clusters on Virtax too, with their connections open. It also looks through snapshots for the first bad one, and for the smallest set of faults that makes a check fail.
- [blackout](https://github.com/swiftbotlabs/blackout), another entry, freezes a running cluster at one instant and lives through every combination of power cuts from there. It numbers packets to check that the instant is one, as Ramify does, and it tests Virtax's control nodes too. It takes our bug in Virtax through both releases and sees the repair.
- [LazyFS](https://github.com/dsrhaslab/lazyfs) (2024) loses what databases did not flush, by a file system of its own. Ramify's drive does it a layer below, under the kernel's ext4.
- [Jepsen](https://jepsen.io) set the standard for testing the promises of distributed systems under faults.

What is new here is doing this with ordinary virtual machines. As far as we know, nobody had done these before 22 December 2026, when Ramify did. blackout, begun two days later, now does the last two as well:

- the likelihood of a failure over time, and the fault behind it, measured on separate machines (each with its own kernel, disk and network stack) with no deterministic hypervisor, and so with confidence intervals in place of certainty;
- group points of a running Virtax cluster that are checked, packet by packet, in every capture and every fork;
- Virtax's own control plane, tested under faults inside Virtax.

## Layout

| | |
|---|---|
| `crates/agent` | in each machine: overlay, gate, freezer, snapshot watch, faults |
| `crates/ramify` | the command: group points, explorer, walk-back, blame, report |
| `crates/mesh` | the self-test's app, which streams records that cannot heal unseen |
| `targets/etcd` | the etcd scenarios, their load and their checker |
| `targets/postgres` | the same for PostgreSQL, a primary and two replicas |
| `targets/virtax` | the same for Virtax's own control nodes, and what was found there |
| `targets/rqlite` | the same for rqlite, a script that shows its bug without virtual machines, and a trial fix |
| `targets/drive` | programs that flush too little, or enough, to see what the drive finds |
| `docs` | [the tutorial](docs/tutorial.md), [how to run it on two servers](docs/two-servers.md), and [the drive that loses what was not flushed](docs/drives.md) |
| `.github/workflows` | the proof on GitHub's own machine, and a hunt on several of them at once |
| `scripts` | setup, the comparison, and scripts that break captures, and what the checks look at, on purpose |
| `results` | the logs behind every number here, and the [video's recordings](results/video) |

Apache-2.0.
