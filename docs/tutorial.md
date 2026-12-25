# From nothing to a bug, opened at the instant it happened

This starts with a bug that is nearly always found within a minute. It is a real one, in a released version of etcd: a member that dies around a defragmentation applies some writes twice, and says nothing. Then it shows how to test a system of your own.

You need one server with KVM, and an account on it with `sudo` that needs no password. We used 16 cores and 64 GB; 8 cores are enough for this page.

## 1. Virtax

On an empty Ubuntu 26.04 server, `scripts/one-host` of this repository does this step for you, and says what to do next. Else follow [Install a cluster](https://docs.virtax.dev/setup/install), with the file for one host. Name the version, so that you get the one this was tested with:

```toml
[release]
version = "0.1.20"
```

You are done when `vx node list` shows your worker as `alive`. Ramify finds the cluster as `vx` does, by `VIRTAX_API` and `VIRTAX_API_KEY`.

## 2. Ramify

On a Linux machine that reaches the server, and may be the server itself. The quickest way is [the release](../README.md#run-it), which needs no compiler: unpack it, run `scripts/setup path/to/cluster.toml`, put its `bin` in your `PATH`, and skip `targets/etcd/build` below.

To build it yourself, the machine needs Rust, Go, a C compiler for musl (`musl-tools` on Debian and Ubuntu) and [`crane`](https://github.com/google/go-containerregistry):

```bash
git clone https://github.com/JahanzaibMohsin9/ramify && cd ramify
mkdir -p ~/registry && crane registry serve --address 10.0.0.5:5000 --disk ~/registry &    # the address at which the server reaches it
scripts/setup path/to/cluster.toml 10.0.0.5:5000
export PATH=$PWD/target/x86_64-unknown-linux-musl/release:$PATH
```

`setup` builds everything, puts the agent's image in that registry, and registers the agent with Virtax. Virtax allows that only while no machine runs.

Is it well? This streams records between three machines, captures and forks them five times, and looks whether one record was lost, repeated or changed:

```console
$ ramify selftest
PASS: every stream carried on in all 5 forks
$ ramify selftest --control apart
CONTROL: 5 of 5 forks broke, as they should
```

The second captures the machines one after another, as one would without Ramify. It has to fail, or the first would show nothing.

## 3. Find the bug

```console
$ targets/etcd/build
$ ramify explore targets/etcd/defrag-3.5.5.toml --faults kill
BROKEN  branch   4  depth  0  14.4 s  at 742 ms kill etcd on 2, down 192 ms | run on for 1500 ms | at 402 ms kill etcd on 3, down 344 ms
        members agree (member 1): members differ at the same applied index 4200: member 1 revision 4190 hash c4481be5, member 2 revision 4191 hash 985634d2, member 3 revision 4190 hash c4481be5
```

What happened: three etcd members were started and given work. All three were captured at one instant, and that group point was forked, several times over. In every fork etcd was killed at other moments. Then the work was ended, and a small program asked all members for a hash of their data. Here member 2 holds something else than the others.

Nothing knew where to look. The scenario, [defrag-3.5.5.toml](../targets/etcd/defrag-3.5.5.toml), says only what to run and what has to stay true.

## 4. When was it settled?

Two kills happened in that future. Give `walkback` the run's directory, which `explore` printed at its end:

```console
$ ramify walkback targets/etcd/defrag-3.5.5.toml runs/etcd-defrag-3.5.5-... --tries 12 --zoom 60
  3a9b8c56  ....................  0 of 12 broken (0 to 24%)  after: the last point known to be well
  5a6d7192  #################### 12 of 12 broken (76 to 100%)  after: at 742 ms kill etcd on 2, down 192 ms
  1de63e17  #################### 12 of 12 broken (76 to 100%)  after: run on for 1500 ms
  1435a1a4  #################### 12 of 12 broken (76 to 100%)  after: at 402 ms kill etcd on 3, down 344 ms
it turned with: at 742 ms kill etcd on 2, down 192 ms
...
  a5cc4d88  ....................  0 of 12 broken (0 to 24%)  just before the fault
  b4aa518f  #################### 12 of 12 broken (76 to 100%)  while the fault holds
open the cluster just before: ramify fork 3a9b8c56212a346c
open the cluster just after:  ramify fork 5a6d71928c62b436
```

Twelve more futures were taken from each point along the way, without any fault. Before the first kill all of them end well. After it none do, whatever happens next. The second kill had nothing to do with it.

The lower part looks inside that step. The data was wrong while etcd was still dead, before it was started again: so the damage was done as it died.

## 5. Open it

Both sides of that moment are clusters that you can start as often as you like. They run on from there, with their connections open:

```console
$ ramify fork 3a9b8c56212a346c
b69566264f399005
$ ramify check targets/etcd/defrag-3.5.5.toml b695
kept    members agree (member 1): all members agree at applied index 3393, revision 3386
kept    acknowledged writes are kept (member 1): all 105 acknowledged writes are there
...
$ ramify fork 5a6d71928c62b436
c5ee9c287f02ecce
$ ramify check targets/etcd/defrag-3.5.5.toml c5ee
BROKEN  members agree (member 1): members differ at the same applied index 3881: member 1 revision 3923 hash 115a0a71, member 2 revision 3873 hash bfa32be4, ...
$ ramify rm b695 c5ee
```

`check` ends the work in the cluster and asks what an exploration asks at its end. Before that, look around: `ramify exec c5ee 2 -- ps` runs a command in a member, any that its image has.

`report.html` in the run's directory shows all of this as one page: the tree of futures, the walk back, and the blame and the messages if you asked for them. `ramify clean` removes the forks and the points when you are done.

There is also `ramify blame`, which takes the future again 64 times with a random half of its faults. It works when a fault does harm often enough, as with [the bug we found in Virtax](../targets/virtax). For this one it had no answer, and said so.

And there is `ramify why`, for after a walk back. It takes the step that did it again, each time with what one member sends to another held back around the fault, and says which messages the failure takes. If it breaks as often whatever is held back, then no single one of them matters, and it says that. [The bug in Virtax](../targets/virtax/README.md#how-ramify-came-to-it) shows what an answer looks like.

## 6. Your own system

A scenario has four parts. This is what the one for PostgreSQL says ([targets/postgres](../targets/postgres)):

**What to run it in.** An ordinary image, as it is:

```toml
name = "postgres-14.0"
image = "mirror.gcr.io/library/postgres:14.0"
members = 3
memory_mib = 256
```

**What to put in.** Files from beside the scenario, such as a script that starts your system, and your checker:

```toml
[files]
"/opt/start" = "start"
"/opt/pgcheck" = "bin/pgcheck"
```

**What to run.** Members have fixed addresses, 10.200.0.1 and so on. A program with `load = true` is the work the system does meanwhile. Faults never hit it, and it is ended before the checks:

```toml
[[programs]]
name = "postgres"
argv = ["/opt/start", "{index}", "10.200.0.1"]

[[programs]]
name = "load"
load = true
argv = ["/opt/pgcheck", "load", "10.200.0.1", "2", "m{index}", "/acknowledged"]
```

**What must stay true.** Commands that end with 0 for a promise kept, 1 for one broken, and 2 when they cannot tell:

```toml
[[checks]]
name = "acknowledged writes are kept"
argv = ["/opt/pgcheck", "kept", "10.200.0.1", "/acknowledged"]
```

Each check runs on every member, or on one with `on = 1`. It gets 40 s, or as long as you say with `seconds = 120`.

If your system keeps data that must outlive a power cut, say where, and cuts get as harsh as on real drives ([how](drives.md)):

```toml
drive = "/data"
```

`ready` names a command that ends with 0 once the system is up. The first group point is taken a little after that. The system is checked there without any fault, and Ramify refuses to go on if a promise is broken already.

What we learned the hard way:

- **Most first findings are mistakes in the check.** A write whose answer never came may still take effect later. Open the broken cluster, and read, before you believe it.
- **Make sure the check can fail.** `scripts/checks-can-fail` does that for ours: it takes rows away behind their back.
- **The programs are started again after a kill or a power cut** by the same command, so a start has to cope with what the last run left behind. A kill and a stall reach every process that the command started.
- **The clock jumps ahead in a fork**, by as much as its group point is old. A system that times out by the wall clock will notice. PostgreSQL dropped both replicas, until we had it find dead connections through TCP.
- **Late is not stuck.** Our first check gave a replica 25 s to catch up. Some that failed it were moving on well, with a lot to fetch. The second counted only replicas that stood still for 25 s, and even those went on later when the disk was busy. Now it is 60 s. So look on for longer than your check does before you call something stuck.
- **Look at the servers too.** When the disks are at their limit, everything takes longer, and a check that waits too briefly will blame the wrong one.
