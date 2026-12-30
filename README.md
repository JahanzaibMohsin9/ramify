# Ramify

**Fork a whole running cluster, across servers, with nothing installed in its machines, without stopping them together, and with every packet that was on the wire. Then ask the copy what you would never dare to ask the original.**

**[Watch it, 2½ minutes](https://jahanzaibmohsin9.github.io/ramify/#video)** · **[How it works](docs/live.md)** · **[See it run on GitHub's own machine](https://github.com/JahanzaibMohsin9/ramify/actions/runs/52737422774)** · **[Run it](#run-it)** · **[What we found with forks](#part-two-what-we-found-with-forks)**

[![A packet from db on one server goes through Virtax's own tunnel to standby on another. Programs in the kernels mark it as sent before or after db was captured.](docs/cut.svg)](docs/live.md)

[Virtax](https://virtax.dev) forks one running machine in well under a second. `ramify-tap` does it for the network that machines make together. Take PostgreSQL 18 from its stock image: a primary on one server, its synchronous standby on another, and a client that writes all the time. The copy has the same addresses, the same processes, and every connection open, and it goes on where the original was.

Nobody stops the cluster for it. Virtax captures one machine after another, up to two seconds apart. eBPF programs in the servers' kernels know for each packet whether its sender was captured before or after it was sent. They hold back what comes "from the future", keep what was under way, and give that to every copy. It is the cut of Chandy and Lamport (1985), for machines that do not know of it.

| PostgreSQL 18 with a standby and `pgbench`, over two servers | Copies that went on whole | Originals that lost nothing |
|---|---|---|
| captured over two seconds, two such clusters at once | **20 of 20** | 20 of 20 |
| captured just after a machine had moved to the other server while it ran | **10 of 10** | 10 of 10 |
| every machine of the copy on the other server than its original | **10 of 10** | 10 of 10 |
| the same captures without our programs, as a control | 0 of 8 | 8 of 8 |

A copy is up in 0.9 s, or in 9 s when all its memory has to go to the other server first. Each machine stands still for its own capture: 55 ms in the middle, and one second at the worst. Debian 13 machines that boot by themselves are forked the same way, 5 of 5.

[Every round, how it works, and what it does not do](docs/live.md).

## Ask it something: try a change on the running system

`alter table … add column` takes 12 ms on a restored backup. On the running system it can stop everything, if somebody has left a transaction open: the change waits for that one, and everyone else waits for the change. A backup cannot tell, as it has no users. A copy of the running system has them all.

[![The original goes on. In copy 1 nobody gets in for 14 seconds after the change. In copy 2 the process in the way is found, ended, and the change is done.](docs/rehearsal.svg)](docs/live.md#try-a-change-on-a-running-system)

[`scripts/rehearse`](scripts/rehearse) makes two copies of one second. In the first it just makes the change. In the second it asks who is in the way, ends that one, and makes the change. The copies have the original's memory, so **the process with the same number is in the way in the original too**, and the same steps work there: from the first capture to the end, no transaction fails. [You can watch this on GitHub's machine](https://github.com/JahanzaibMohsin9/ramify/actions/runs/52737422774), and run it there yourself: fork this repository, and start the workflow `live`.

# Part two: what we found with forks

When a running cluster can be forked, one can break each copy differently, and ask when a failure became certain. `ramify explore` does that. It is the older half of this project, and captures in another way: with an agent in each machine, which can also cut its power, its network and its clock.

[![Two of 15 futures of a running Virtax control plane break. Forks taken before the power cut are well, 12 of 12. Forks taken after it are broken, 12 of 12.](docs/picture.svg)](https://jahanzaibmohsin9.github.io/ramify/virtax.html)

It found three new bugs. We reported them, and all three are fixed:

| | What happened | |
|---|---|---|
| **Virtax** 0.1.17 | a control node that lost its power comes back, looks healthy, and is sent no more changes | [#1903](https://github.com/boxd-sh/virtax/issues/1903), fixed in 0.1.19 |
| **Virtax** 0.1.20 | a leader that loses its power while it sends its state leaves the node it was sending to locked out, until that is restarted | [#2052](https://github.com/boxd-sh/virtax/issues/2052), fixed in 0.1.21 |
| **rqlite** 10.11.0 | a node never starts again after a power cut | [#3205](https://github.com/rqlite/rqlite/issues/3205), the fix merged the same day |

It also finds known bugs of etcd and PostgreSQL that it is not told of, and nothing in the releases that fixed them. [Open a real run](https://jahanzaibmohsin9.github.io/ramify/virtax.html), or [see it prove itself on GitHub](https://github.com/JahanzaibMohsin9/ramify/actions/runs/52532950445).

## What it does

- **`ramify explore`** grows a tree of futures from one running cluster. Each future gets its own faults: kills, power cuts, partitions, bad networks, stalls, wrong clocks. At its end the system is asked whether it kept its promises.
- **`ramify walkback`** takes a broken future and forks every point on its path many times, with nothing more going wrong. The share that breaks shows *when* the failure became certain, which can be long before anything notices.
- **`ramify blame`** takes the future again with random halves of its faults, and shows *which* of them did it.
- **`ramify why`** takes the guilty step again with what one member sends to another held back for a moment, and shows *which messages* the failure takes.

```
$ ramify walkback targets/virtax/control.toml ...
  9f807b57  ....................  0 of 12 broken (0 to 24%)    the last point known to be well
  00fdedfc  #################### 12 of 12 broken (76 to 100%)  after: at 184 ms cut the power of 3, off 83 ms
  8bbdd2ef  #################### 12 of 12 broken (76 to 100%)  after: run on for 1500 ms
  ccd1f80b  #################### 12 of 12 broken (76 to 100%)  after: at 320 ms isolate 2 for 477 ms
```

Any of those moments is a live cluster that you can open: `ramify fork 9f807b57`.

## How it uses Virtax

Ramify runs on a stock install, through the Rust SDK, and without Virtax there is nothing left of it.

| Virtax gives | Ramify makes of it |
|---|---|
| **Captures that a machine runs on after** | A cut through a running cluster, one machine at a time. |
| **A network that is eBPF programs on taps, and a tunnel** | Ours stand beside them on the same hooks (tcx). They mark and hold packets on Virtax's own path, and change nothing of it. |
| **Forks of running machines** | Every future, and every answer. The walk back above is 48 forks of a whole cluster. |
| **Guest services** | An agent in each machine freezes the app, closes its network, numbers its packets, and serves it a drive that loses what was not flushed. |
| **The guest module's log** | It says when a machine's snapshot was taken, so that the cluster goes on without waiting until it is stored. |
| **Live moves** | A cluster is forked just after a member has changed servers. For the explorer a move is a fault like any other. |
| **Points on several hosts** | Forks start on another server than their original. |
| **Networks and labels** | Each fork has its own private network. All of Ramify's state is in labels, so there is no database to lose. |

And it gives something back: Virtax's own control nodes, run inside Virtax, are one of the systems it tests. That is where both bugs came from.

## See it prove itself

[![prove](https://github.com/JahanzaibMohsin9/ramify/actions/workflows/prove.yml/badge.svg)](https://github.com/JahanzaibMohsin9/ramify/actions/workflows/prove.yml)

You need no server to check this. [One workflow](https://github.com/JahanzaibMohsin9/ramify/actions/runs/52532950445) starts from nothing on GitHub's own machine, and takes about eight minutes:

1. it makes that machine a Virtax cluster, and builds Ramify;
2. it captures and forks three machines under load, and their connections carry on;
3. it does the same with the machines captured one after another, which **must fail**, and does;
4. it finds a real bug of etcd 3.5.5, and walks back to when it was certain.

Another one takes three releases of Virtax and [shows the second bug](https://github.com/JahanzaibMohsin9/ramify/actions/runs/52666649399): the node stays locked out on 0.1.20, 3 of 3, and recovers on 0.1.21 and 0.1.27, 3 of 3 each.

Fork this repository, and you can run them yourself, under Actions.

## What it found

| System | Bug | Broken futures | In the fixed release |
|---|---|---|---|
| [Virtax 0.1.17](targets/virtax/README.md#what-it-found-in-virtax-0117-fixed-in-0119) | a node is sent no more changes | the 3rd future | up to date at every check, 4 of 4 clusters |
| [Virtax 0.1.20](targets/virtax/README.md#what-it-found-in-virtax-0120-fixed-in-0121) | a node is locked out by half a state | 4 of 40, then 2 of 40 | in 0.1.21: up to date again within 60 s, 3 of 3 |
| [rqlite 10.11.0](targets/rqlite/README.md) | a node never starts again | 1 of 123; then 120 starts of 120 | with our trial fix: starts at the 2nd try |
| [etcd 3.5.1](targets/etcd/README.md#what-was-found) | members hold different data, for good | 5 of 240 | none of 240 |
| [etcd 3.5.5](targets/etcd/README.md#what-was-found) | writes applied twice | 3 of the first 5, in 24 s | none of 80 |
| [PostgreSQL 14.0](targets/postgres/README.md) | a replica stops following, for good | 4 of 48 | none of 48 in 14.19 |
| [PostgreSQL 14.18](targets/postgres/README.md) | replicas leave the end of the log unapplied | 14 of 48 | none of 48 in 14.19 |

The etcd and PostgreSQL bugs were known. Ramify knows only the promises: for etcd, that all members hold the same data, and that an acknowledged write is never lost. Both bugs in Virtax were then shown without any fork, and the second one and rqlite's without any virtual machine.

**And an upgrade, while things go wrong.** Virtax raises its cluster's rules with a new release, and then there is no way back. Ramify took three control nodes from 0.1.24 to 0.1.25 and from 0.1.25 to 0.1.26, one node after another, under kills, power cuts, stalls and partitions. In 590 of 648 futures the faults left both releases running side by side. Every upgrade could still be finished, and nothing that was acknowledged was missing. [What was tested, and what was not](targets/virtax-upgrade/README.md).

## Measured

Captured under load, over and over, while every machine streams to every other:

| | Forks in which every connection carried on | Stood still, median |
|---|---|---|
| Virtax's captures alone, asked for at the same moment | 38 of 48 | |
| Pause all, capture all, resume all | 89 of 96 | 1.2 to 1.4 s |
| The same, resumed only once every point is ready | 48 of 48 | 2.0 to 2.3 s |
| **Ramify** | **48 of 48** | **0.7 to 0.8 s** |

Across two servers, with a machine moved while it ran before every capture: 20 of 20. [All the numbers](docs/measured.md), what they cost, and the logs behind them.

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

## Run it

New to all of this? [The tutorial](docs/tutorial.md) goes from an empty server to a real bug, opened at the instant it happened, and then to a test of your own system.

On an empty Ubuntu 26.04 with KVM, `scripts/one-host` makes the server a Virtax cluster first.

You need a [Virtax](https://virtax.dev) cluster of x86-64 hosts (one server is fine; the numbers here were measured on 0.1.17, and it is tested on 0.1.27), with `vx` and `virtax-install`.

**Without building anything**, from the [release](https://github.com/JahanzaibMohsin9/ramify/releases/latest). Virtax changes its guest services only while no machine runs, so stop yours first.

```bash
curl -fsSL https://github.com/JahanzaibMohsin9/ramify/releases/latest/download/ramify-x86_64.tar.gz | tar -xz && cd ramify
scripts/setup path/to/cluster.toml     # registers the agent, a public image, with Virtax
bin/ramify selftest
```

The checkers for etcd, PostgreSQL and rqlite are in it, built. The workflow `released` does all this on GitHub's own machine, with the published archive. **From the source**, you also need:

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

To fork a running network from outside, with nothing in its machines, you need only `ramify-tap` on the servers. It is in the release, as `bin/ramify-tap`:

```bash
ramify-tap capture mch_db mch_standby mch_client --journal shop.json    # they run on
ramify-tap fork shop.json                                               # a second one beside it
scripts/rehearse --apply                                                # or all of the example above, made from nothing
```

[How to run it on several servers](docs/live.md#run-it). By hand, for any cluster of Ramify's own:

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

- **It is not a replay.** Two forks of one point drift apart, as two real clusters would. So walk-back gives a share with a confidence interval, and never "the" cause.
- **It finds what your checks can see.** "Nothing found" means that these faults did not reach a bug.
- **It is not a faster way to the first failure.** For etcd, which starts in seconds, booting a new cluster for every try finds bugs [about as fast](docs/measured.md). What that cannot give is the walk back.
- On Virtax 0.1.11 to 0.1.19, a point's disk can now and then be older than its memory ([#1987](https://github.com/boxd-sh/virtax/issues/1987)). Use 0.1.20 or newer. The findings here were held against a version without the bug, or seen in clusters that were never forked.
- It is for a test network: an agent trusts any machine on the cluster's private network.

## What is new, and what is not

Forking one machine is Virtax's work. Others have captured groups of machines, and others explore faults:

- [VNsnap](https://www.cs.purdue.edu/homes/dxu/pubs/VNsnap_Tech_Report.pdf) (Purdue, 2009) takes consistent snapshots of networks of Xen machines, and lets them run on for most of it.
- [Staghorn](https://www.sandia.gov/research/publications/details/staghorn-an-automated-large-scale-distributed-system-analysis-platform-2016-09-01/) (Sandia, 2016) snapshots a whole emulated network of KVM machines, packets in transit included, in order to analyse it.
- [Antithesis](https://antithesis.com) explores a whole system in its own deterministic hypervisor. Walk-back is its idea: its reports have a graph of [bug likelihood](https://antithesis.com/docs/reports/likelihood) over time, made by rewinding a failed run and exploring forward from each point. Antithesis can also replay a run exactly, and Ramify cannot.
- [OpenThesis](https://github.com/openthesis/openthesis) is an open-source explorer that branches from snapshots of a machine.
- [Samewire](https://github.com/Sacura1/samewire), another entry of this hackathon, forks a network of stock machines with their addresses kept and nothing in them, as `ramify-tap` does, and holds them all still for it. [virtax-cut](https://github.com/Automationbot24x7/virtax-cut), another one, keeps packets in flight, with a service in each machine. [More on whose ideas these are](docs/live.md#whose-ideas).
- [Multiverse](https://github.com/rhedwan/multiverse), another entry of this hackathon, forks whole running clusters on Virtax too, with their connections open. It also looks through snapshots for the first bad one, and for the smallest set of faults that makes a check fail.
- [blackout](https://github.com/swiftbotlabs/blackout), another entry, freezes a running cluster at one instant and lives through every combination of power cuts from there. It numbers packets to check that the instant is one, as Ramify does, and it tests Virtax's control nodes too. It takes our bug in Virtax through both releases and sees the repair.
- [noreturn](https://github.com/17291856/noreturn), another entry, asks the same question as `walkback`: when was it too late? It runs three nodes in the network namespaces of one machine, heals the system in a fork of each moment, and places its forks by a Bayesian search.
- [splitbrain](https://github.com/satanrayshe/splitbrain), another entry, gives every fork of a running Redis cluster a failure of its own. It has nothing to do with our team, which has the same name.
- [LazyFS](https://github.com/dsrhaslab/lazyfs) (2024) loses what databases did not flush, by a file system of its own. Ramify's drive does it a layer below, under the kernel's ext4.
- [Jepsen](https://jepsen.io) set the standard for testing the promises of distributed systems under faults.

What is new here is doing this with ordinary virtual machines. As far as we know, nobody had done these before 22 December 2026, when Ramify did. blackout and noreturn were begun two days later: blackout now does the last two as well, and noreturn finds the moment of no return within one machine:

- the likelihood of a failure over time, and the fault behind it, measured on separate machines (each with its own kernel, disk and network stack) with no deterministic hypervisor, and so with confidence intervals in place of certainty;
- group points of a running Virtax cluster that are checked, packet by packet, in every capture and every fork;
- Virtax's own control plane, tested under faults inside Virtax.

## Layout

| | |
|---|---|
| `crates/agent` | in each machine: overlay, gate, freezer, snapshot watch, faults |
| `crates/ramify` | the command: group points, explorer, walk-back, blame, report |
| `crates/tap` | capturing and forking a network from outside: the kernel's programs, and the command |
| `crates/mesh` | the self-test's app, which streams records that cannot heal unseen |
| `targets/etcd` | the etcd scenarios, their load and their checker |
| `targets/postgres` | the same for PostgreSQL, a primary and two replicas |
| `targets/virtax` | the same for Virtax's own control nodes, and what was found there |
| `targets/virtax-upgrade` | the same while they are upgraded from one release to the next |
| `targets/rqlite` | the same for rqlite, a script that shows its bug without virtual machines, and a trial fix |
| `targets/drive` | programs that flush too little, or enough, to see what the drive finds |
| `docs` | [the numbers](docs/measured.md), [the tutorial](docs/tutorial.md), [how to run it on two servers](docs/two-servers.md), [forking from outside](docs/live.md), and [the drive that loses what was not flushed](docs/drives.md) |
| `.github/workflows` | the proof on GitHub's own machine, the same with the published release, the second bug on 0.1.20, 0.1.21 and 0.1.27, and a hunt on several of them at once |
| `scripts` | setup, the comparison, and scripts that break captures, and what the checks look at, on purpose |
| `results` | the logs behind every number here, and the [video's recordings](results/video) |

Built during the Virtax holiday hackathon by team Splitbrain. Apache-2.0.
