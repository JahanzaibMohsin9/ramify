# Ramify

**Fork a whole running cluster, break each copy differently, and find the moment it was doomed.**

[Virtax](https://virtax.dev) forks one running machine in well under a second. Ramify does it for a *cluster*: every machine at one consistent instant, with the TCP connections between them still open. On top of that it has two tools:

- **`ramify explore`** grows a tree of futures from one running cluster. Each future gets its own faults (kills, power cuts, partitions, bad networks, wrong clocks), and at its end the system is asked whether it kept its promises.
- **`ramify walkback`** takes a broken future and forks every point on its path many times, with nothing more going wrong. The share of those futures that break shows *when* the failure became certain, which can be long before anything notices.

It runs on a stock Virtax install and changes nothing in Virtax. All of it was built during the Virtax holiday hackathon, by team Splitbrain.

The forks are quick: a stored group point of three machines is a running cluster again 0.4 s after the command ([recording](results/video/fork-after.cast)).

## What it found

etcd 3.5.1 has [a real bug](https://github.com/etcd-io/etcd/blob/main/Documentation/postmortems/v3.5-data-inconsistency.md) for which its maintainers [advised against using it](https://groups.google.com/g/etcd-dev/c/sad9tgmKU7Y): a killed member can end up with different data from the others, for good, and nothing in etcd notices. Ramify is told only two promises (all members hold the same data; an acknowledged write is never lost) and finds it by itself:

```
BROKEN  branch 16  at 91 ms move the clock of 3 by -55967 ms | run on for 1500 ms | at 717 ms kill etcd on 3, down 81 ms
        members differ at the same applied index 7689: member 1 revision 7679 hash f3af8e3c,
        member 2 revision 7679 hash f3af8e3c, member 3 revision 7678 hash 91a6bffe
```

Member 3's clock jumped back by almost a minute, and later its etcd was killed. Which one did it? `ramify walkback` forks each point 12 times:

```
  60a9e406  ....................  0 of 12 broken (0 to 24%)    the last point known to be well
  9f23531f  ....................  0 of 12 broken (0 to 24%)    after: at 91 ms move the clock of 3 by -55967 ms
  73fb4516  ....................  0 of 12 broken (0 to 24%)    after: run on for 1500 ms
  db46ebf6  #################### 12 of 12 broken (76 to 100%)  after: at 717 ms kill etcd on 3, down 81 ms
```

The kill did it. The clock looks suspicious, and had nothing to do with it. Both sides of that moment are live clusters you can open: `ramify fork 73fb4516` and `ramify fork db46ebf6`.

In 80 branches it found this 4 times. The counter-check: 80 branches with the same seed, faults and checks on etcd 3.5.3, which has the fix, find **nothing**.

**A second bug, of another kind.** etcd 3.5.0 to 3.5.5 can apply writes twice when a member [crashes around a defragmentation](https://github.com/etcd-io/etcd/pull/14685). With members defragmented now and then, Ramify finds that one in 23 seconds, and nothing in 80 branches on 3.5.6, which has the fix. `walkback --zoom` then takes the guilty step again with group points *within* it:

```
  01331896  ....................  0 of 12 broken (0 to 24%)    just before the fault
  2087c5a0  #################### 12 of 12 broken (76 to 100%)  while the fault holds
  9c9a6c53  #################### 12 of 12 broken (76 to 100%)  just after the fault
```

"While the fault holds" is a cluster in which etcd is dead and has not been started again. All its futures are broken already, so the damage was in etcd's files the moment it died, and its restart only revealed it.

The newest etcd when this was written, 3.7.5, kept every promise in 150 branches with every kind of fault ([current.toml](targets/etcd/current.toml)). That is not a proof that it has no bug, only that these faults did not reach one.

## Measured

On one 16-core server on Google Cloud (n2-standard-16, nested virtualization). [results/](results) has the logs, and `scripts/reproduce` makes them again.

**Are group points consistent?** Four clusters of six machines were captured at the same time, over and over, while every machine streamed to every other (`scripts/under-load`):

| | Forks in which every connection carried on |
|---|---|
| Virtax's captures alone, asked for at the same moment | 18 of 24; the other 6 had damaged streams |
| Ramify | 24 of 24 |

With only one cluster on the server, Virtax's captures alone passed too, 22 of 22: their pauses overlap by luck. Captures taken one after another always broke (`ramify selftest --control apart`).

**How long does the app stand still?** Under 0.1 s for three machines on an idle server, though about one capture in ten takes 1.5 s, spent inside Virtax, and about 1 s when five clusters are explored at once.

**Does forking find bugs faster than booting a new cluster for every try? Not here.** The same faults, checks and width, taking turns on the server (`scripts/compare`):

| Each branch starts | Branches a minute | Frequent bug (3.5.5) | Rare bug (3.5.1) |
|---|---|---|---|
| at the end of an earlier branch (the default) | 20 to 22 | 22 of 60 | 3 of 160 |
| always at the first group point | 20 to 24 | 34 of 60 | 2 of 160 |
| at a newly booted cluster | 20 to 22 | 24 of 60 | 0 of 160 |

etcd starts in seconds, so there is little to save, and taking group points costs about as much. The rare bug showed too seldom to tell the three apart. A system that takes minutes to reach an interesting state should gain more, but we have not measured one. What a booted cluster cannot give is the walk back: there is nothing to go back to.

## How a cluster is captured at one instant

Capturing every machine "at the same time" is not enough. If one machine's snapshot is a moment older than another's, the second can hold a reply to something the first has not said yet, and the forked cluster is in a state that never existed.

Each machine runs `ramify-agent`, a Virtax guest service. It carries the traffic between members over an overlay with fixed addresses, so that a fork keeps its addresses and connections. To capture:

1. Every agent freezes its app (the cgroup freezer) and closes its gate on the overlay.
2. When **all** have confirmed, every machine is captured.
3. Virtax's guest module logs `resumed` in the guest right after its snapshot. The agent waits for that, so nobody has to wait for the snapshot to be *stored*.
4. When **all** have been taken, everyone is let go.

Nothing moves between the first snapshot and the last, so nothing can have been received that was not also sent. A packet caught on the wire is lost, and TCP sends it again.

**Every group point carries a proof of this.** The agents number each packet between members. If any snapshot has received a packet that its sender's snapshot has not sent yet, the capture is refused. The numbers are read again from every fork, before it is let go.

If the coordinator dies halfway, each agent lets its machine go by itself. If one member cannot be captured, the group point is removed whole. All state is kept in Virtax labels, so there is no database to lose.

## Run it

You need a [Virtax](https://virtax.dev) cluster (one server is fine), Rust, and [`crane`](https://github.com/google/go-containerregistry) with an image registry that the Virtax hosts reach without a password.

```bash
crane registry serve --address 10.0.0.5:5000 --disk ~/registry &   # if you have no registry
scripts/setup path/to/cluster.toml 10.0.0.5:5000                    # builds, and registers the agent with Virtax
```

Virtax changes its guest services only while no machine runs, so stop yours first.

The command is `target/x86_64-unknown-linux-musl/release/ramify`; put it in your `PATH`. Like `vx`, it finds the cluster by `VIRTAX_API` and `VIRTAX_API_KEY`. Then:

```bash
ramify selftest                    # are group points consistent on this cluster?
ramify selftest --control apart    # the same without the protocol: it must fail

targets/etcd/build                 # fetches etcd and builds the checker; needs Go
ramify explore  targets/etcd/3.5.1.toml --faults kill    # stops at the first finding
ramify walkback targets/etcd/3.5.1.toml runs/etcd-3.5.1-...
```

Each run writes `report.html`, one file that needs nothing else, with the tree of futures and the walk-back.

By hand, for any cluster:

```bash
ramify up mirror.gcr.io/library/alpine:3.22 --members 3 -- sleep infinity
ramify run CLUSTER 1 server -- /bin/my-server     # part of the app: frozen, captured and forked with it
ramify point CLUSTER                              # capture all of it
ramify fork POINT                                 # a second cluster, connections and all
ramify exec FORK 2 -- cat /var/log/ramify/server.log
```

## Test your own system

A scenario is one TOML file: what to run on each member, and commands that exit with 0 when a promise was kept, 1 when it was broken and 2 when they cannot tell. "Cannot tell" is never counted as either. [targets/etcd](targets/etcd) is a complete example.

## What it does not do

- **It is not a replay.** Two forks of one point drift apart, as two real clusters would. That is why walk-back reports a share with a confidence interval, and never "the" cause.
- The first group point is only as good as the checks. They are commands you write.
- The app stands still while it is captured (see the numbers above). Its clocks see that as a pause.

## What is new, and what is not

Forking one machine is Virtax's work. Others have captured groups of machines, and others explore faults:

- [VNsnap](https://www.cs.purdue.edu/homes/dxu/pubs/VNsnap_Tech_Report.pdf) (Purdue, 2009) takes consistent snapshots of networks of Xen machines, and lets them run on for most of it.
- [Staghorn](https://www.sandia.gov/research/publications/details/staghorn-an-automated-large-scale-distributed-system-analysis-platform-2016-09-01/) (Sandia, 2016) snapshots a whole emulated network of KVM machines, packets in transit included, in order to analyse it.
- [Antithesis](https://antithesis.com) explores a whole system in its own deterministic hypervisor. Walk-back is its idea: its reports have a graph of [bug likelihood](https://antithesis.com/docs/reports/likelihood) over time, made by rewinding a failed run and exploring forward from each point. Antithesis can also replay a run exactly, and Ramify cannot.
- [OpenThesis](https://github.com/openthesis/openthesis) is an open-source explorer that branches from snapshots of a machine.
- [Jepsen](https://jepsen.io) set the standard for testing the promises of distributed systems under faults.

What is new here is doing this with ordinary virtual machines. As far as we know, nobody has done these before:

- consistent forks of a whole running cluster on Virtax, each checked by packet numbers before it runs;
- the likelihood of a failure over time, measured on separate machines (each with its own kernel, disk and network stack) with no deterministic hypervisor, and so with confidence intervals in place of certainty.

## Layout

| | |
|---|---|
| `crates/agent` | in each machine: overlay, gate, freezer, snapshot watch, faults |
| `crates/ramify` | the command: group points, explorer, walk-back, report |
| `crates/mesh` | the self-test's app, which streams records that cannot heal unseen |
| `targets/etcd` | the etcd scenarios, their load and their checker |
| `scripts` | setup, the comparison, and a script that breaks captures on purpose |
| `results` | the logs behind every number here, and the [video's recordings](results/video) |

Apache-2.0.
