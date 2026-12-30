# Fork a running network, with nothing installed in it

`ramify-tap` captures a network of Virtax machines while it runs, on one server or spread over several, and brings up a copy of it beside the original. The copy has the same addresses, its connections are open, and what was on the wire arrives.

There is no agent in the machines, no overlay between them, and Virtax is as it comes. The machines are never stopped together: each is captured when Virtax gets to it, even two seconds after the first, and together the captures are still a state that the network can have been in. All of this is done from the servers, by programs in their kernels (eBPF).

![A packet from db on one server goes through Virtax's own tunnel to standby on another. Programs in the kernels mark it as sent before or after db was captured.](cut.svg)

```bash
ramify-tap capture mch_db mch_standby mch_client --journal shop.json     # they run on
ramify-tap fork shop.json                                                # a second one, in less than a second
ramify-tap remove 5c44a991                                               # and it is gone
```

This is what we saw with PostgreSQL 18.7 from its own image: a primary, a synchronous standby on another server, and `pgbench` writing all the time. The machines were captured one after another, over two seconds:

- `pgbench` in the copy goes on over the connections it had, with 0 failed transactions.
- The standby in the copy is still connected, by the connection that was opened in the original.
- In both, the books balance: accounts, tellers, branches and history add up to the same.

The same captures without the cut left `pgbench` hanging in every copy. [The numbers](#measured) are below.

## Try a change on a running system

[`scripts/rehearse`](../scripts/rehearse) makes such a cluster, with a transaction that somebody has forgotten to end, and wants to add a column to a table under load:

1. on a database restored from the primary's disk, where it takes some milliseconds;
2. in one copy of the running system, where it stops everyone: the change waits for the forgotten transaction, and all others wait for the change, until it is given up after 15 s;
3. in a second copy of the same second, where it gives up after 0.1 s, looks who holds the table, ends that process and tries again;
4. with `--apply`, in the original, by the steps that worked in the second copy.

![The original goes on. In copy 1 nobody gets in for 14 seconds after the change. In copy 2 the process in the way is found, ended, and the change is done.](rehearsal.svg)

The process in the way has the same number in the copy and in the original, as the copy has the original's memory. No backup and no staging system has that process.

The copies share the servers with the original. While both ran, it did about half of its transactions a second, as all three had to share the processors and the disk. It stopped at no time. If that matters, put the copies on another server with `--elsewhere`.

On two servers it went like that 5 times of 5, two of them with `--elsewhere`: the same process in the way in the copy and in the original, no failed transaction in the original, and not a second without one. The picture is the first of them, and [the logs](../results/live/across) have them all.

## The problem

Virtax captures one machine at a time, and each capture is of a moment of its own. Between the moments of A and B, two things go wrong:

- **From the future.** A is captured, runs on, and sends B a packet. B receives it and is captured. In the copy B has heard something that A never said.
- **Lost.** A sends a packet and is captured. B is captured before it arrives. In the copy A has sent it, B has not got it, and nobody is going to deliver it.

TCP repairs the second, after a while. Nothing repairs the first: the copy is in a state that the original could never have been in.

The usual cure is to stop everything, capture everything, and let go. That is what [Ramify's own agent](../README.md#how-a-cluster-is-captured-at-one-instant) does, and everyone waits for the slowest.

## The cut

Chandy and Lamport showed in 1985 that nothing has to stop. It is enough to know, for each message, which side of the cut its sender was on, and to keep what was under way. Lai and Yang (1987) put one bit on each message for that. On one server Ramify puts nothing on the wire at all, because the kernel sees both ends:

1. **When does a machine change sides?** Before Virtax captures a machine, its monitor takes the network card's queues away from the kernel, with an `ioctl` to vhost-net. That call returns when nothing of the machine is being sent any more. A tracepoint on its return flips the machine's side. From then until the queues are given back, the machine is captured, so every packet that it sends is clearly from before or from after.
2. **Each packet is looked at on its way into the receiver's tap** (a tcx program), and both sides are known there:

   | Sender | Receiver | |
   |---|---|---|
   | before | not captured yet | delivered, and a copy is kept for now |
   | before | captured | **under way**: goes into the journal, and is delivered when the machine runs on |
   | after | not captured yet | **from the future**: held until the receiver is captured |
   | after | captured | delivered |

3. **What had the receiver really read?** A packet in its tap's queue was delivered, but the machine has not seen it. So when the queues are about to be given back, the program walks the tap's rings in the kernel, and reads which of its numbered packets still lie there. They were under way too.

### Between servers

Virtax carries what machines on different servers send each other through a tunnel of its own (Geneve). The receiving server cannot see whether the sender was captured, so here the packet has to say it, as Lai and Yang do.

4. **The mark lies in the inner hardware address that the packet is sent to.** Virtax carries a machine's whole frame, does not look at that address, and writes the receiver's own over it at the end. So the mark needs no room, no checksum changes, and no machine ever sees it. Where the kernel joins small packets or splits large ones, it only joins those with the same mark. A program takes the mark off where packets come out of the tunnel, and from there on it is as on one server.
5. **When is nothing on the wire any more?** What was sent before the cut is counted at both ends, in segments, as a joined packet may arrive in other pieces than it was sent. The capture is done when the numbers agree. What the network has lost between the servers is said, after a second.
6. **No server goes ahead of the others.** The programs that read marks are in place everywhere before anybody writes one, and they stay everywhere until all are done. We first let each server clear up when its own machines were done: what it sent from then on had no mark, and the others took it for something from before the cut.

One `ramify-tap` leads, and starts one on each other server by a command that you name, such as `ssh`. They speak over its input and output, so nothing listens on any port. When the line breaks, each lets everything go that waits, and the capture is given up.

### After a capture

A machine gets its queues back some time before its processors run again, and it is slow for a while after that. On a busy server its queues run over then: Virtax's own captures lose hundreds of UDP datagrams there, and so did ours at first. So the programs stay until Virtax has stored the points, hold back what a machine has no room for, and give it as it reads.

The result is one point of Virtax for each machine, and a journal of the packets that were under way. If anything about a packet cannot be told, or a buffer ran out, the capture is refused and its points are removed.

## The copy

Virtax gives every machine of a cluster an address of its own, so a copy gets new ones. But its programs know the old ones, and have connections open to them. For that, two more programs sit on the taps of the copy:

- Between its machines on one server, packets go from tap to tap under the **old addresses**. They never meet the original's. To another server they go through Virtax's tunnel under the new ones, and are changed back on arrival.
- Towards the outside, addresses are translated in both directions, so Virtax's rules hold as ever. **By default a copy reaches nothing outside**: nothing in it knows that it is a copy, and it would go on with the original's work. `--outside` lets it.
- Virtax's answers to DNS and DHCP are translated as well, so a machine that asks who `db` is, or what its own address is, hears what it always heard.
- Each machine of a copy starts on the server that its original was on, or on another one with `--elsewhere`.
- A machine that is up before the others is given nothing yet, and what is sent to one that is not up waits. Each gets **what was under way first**, and then the rest in order.

In a machine made from an image, Virtax's init sets the new address when it wakes. A program of 0.4 MB is put into it for a moment through Virtax's own file service, gives it the old one back, and is removed again. The image needs no shell. It leaves the machine's interface as init has set it: on a busy server init is told of the network a second time, and whatever it did not set there itself it sets anew, link and all. We lost packets to that before we saw why. So the old address goes on the loopback interface, with rules to speak from it.

A machine with a system of its own needs nothing. Virtax gives it another card when it wakes, with a new hardware address, so what was under way waits until it has asked for its address by DHCP and used it.

You can capture a copy again, and make several copies of one capture at the same time.

## Measured

On two servers of 8 cores (n2-standard-8, Virtax 0.1.27, Linux 7.0), with a machine on each in turn. The rows of a pair ran at the same time on the same two servers:

| Two servers | Apart | Whole copies | Untouched originals |
|---|---|---|---|
| PostgreSQL, two clusters at once | 1 s each, 2 s in all | **20 of 20** | 20 of 20 |
| PostgreSQL, a machine moved to the other server before each capture | 2 s in all | **10 of 10** | 10 of 10 |
| ⤷ beside it, messages | 0.1 s | **20 of 20** | 20 of 20 |
| PostgreSQL, the copy on the other servers | 2 s in all | **10 of 10** | 10 of 10 |
| ⤷ beside it, messages, moved before each capture | 0.1 s | **20 of 20** | 20 of 20 |
| Under too much load: messages, and TCP as fast as it goes | 0.1 s | **69 of 70** | 57 of 70 |
| ⤷ beside it, messages, the copy on the other servers | 0.2 s | **60 of 60** | 46 of 60 |
| Debian 13, booting by itself (UEFI), messages | 0.1 s | **5 of 5** | 5 of 5 |
| *Without the cut:* PostgreSQL | 2 s in all | 0 of 8 | 8 of 8 |
| *Without the cut:* messages | 0.1 s | 0 of 8 | 6 of 8 |
| *Without the cut:* messages, and TCP as fast as it goes | 0.1 s | 1 of 8 | 3 of 8 |

On one server of 16 cores:

| One server | Whole copies | Untouched originals |
|---|---|---|
| messages | **8 of 8** | 8 of 8 |
| messages, and TCP as fast as it goes | **8 of 8** | 8 of 8 |
| PostgreSQL, all at once | **8 of 8** | 8 of 8 |
| PostgreSQL, 0.5 s apart | **8 of 8** | 8 of 8 |
| three clusters at once: messages, bulk, PostgreSQL | **36 of 36** | 36 of 36 |
| *Without the cut:* messages | 0 of 8 | 7 of 8 |
| *Without the cut:* PostgreSQL | 0 of 8 | 8 of 8 |

**The one copy that was not whole** had one TCP connection that did not move within the two seconds that the test then gave it. The test waits up to 15 s for that now, as TCP tries again less and less often after a loss. In the 50 rounds after that no connection was even slow, so we have not seen it again, and cannot say for certain what it was.

**The originals that lost something** lost UDP datagrams, some 1 to 500 of tens of thousands, and never anything of a TCP connection. It happens where the two servers have more to do than they can. Virtax's own captures without our programs do more harm there, in 5 rounds of 8.

| | Two servers | One server |
|---|---|---|
| A machine stands still for its own capture, median | 15 to 56 ms | 13 to 62 ms |
| at the worst, of 834 captures | 1.6 s | 0.6 s |
| The copy is ready, median | 0.8 to 1.7 s | 0.6 to 1.1 s |
| on the other servers: its memory has to go there first | 3.5 s, PostgreSQL 9.5 s | |

Every round is in [`results/live`](../results/live), and `scripts/live-test` repeats them.


*Messages*: every machine sends each other numbered messages, over UDP and TCP, as busybox. In a copy, no machine may have heard a message that its sender does not know of, none may come twice, every TCP connection has to carry on without a gap, and every message that was under way has to arrive.

*PostgreSQL*: as above. Five seconds after the copy is ready, the client has to have gone on without a failure, the standby must not have to connect again, and the books must balance.

*Untouched* means that the original lost nothing, and heard nothing twice, through the capture.

## See it on GitHub's machine

The workflow [`live`](../.github/workflows/live.yml) makes one of GitHub's own machines a Virtax cluster and runs the same test there, with the cut and without it. Without it, the test **must** fail. [One such run](https://github.com/JahanzaibMohsin9/ramify/actions/runs/52737422774): 10 of 10 forks whole with the cut, 0 of 10 without.

## Run it

It runs as root on a worker that the machines are on, with `VIRTAX_API` and `VIRTAX_API_KEY` set. The [release](https://github.com/JahanzaibMohsin9/ramify/releases/latest) has it since 0.1.3, built, with nothing to register:

```bash
curl -fsSL https://github.com/JahanzaibMohsin9/ramify/releases/latest/download/ramify-x86_64.tar.gz | tar -xz && cd ramify
sudo --preserve-env=VIRTAX_API,VIRTAX_API_KEY bin/ramify-tap capture ...
scripts/rehearse --apply      # the example above, made from nothing; it needs vx
scripts/live-test postgres    # and the test
```

From the source it takes `libbpf-dev` and a newer `clang` than 18, which crashes on it; Ubuntu 26.04 has one:

```bash
cargo build --release -p ramify-tap --target x86_64-unknown-linux-musl
sudo --preserve-env=VIRTAX_API,VIRTAX_API_KEY target/x86_64-unknown-linux-musl/release/ramify-tap capture ...
```

When the machines are on several servers, `ramify-tap` has to be installed on each, and the leading one has to be told how to start it there. It can lead from one of them, or from anywhere that reaches Virtax's API and all of them:

```bash
export RAMIFY_TAP_WORKERS="worker-0=ssh me@10.0.0.3 sudo ramify-tap; worker-1=ssh me@10.0.0.4 sudo ramify-tap"
ramify-tap capture ...        # or --worker 'worker-1=ssh me@10.0.0.4 sudo ramify-tap', once for each
```

The points that a capture makes are Virtax's own, named `ramify-tap`; remove them with `vx point remove` when you need no more copies.

## What it does not do

- **A machine of a copy cannot be moved** to another server while it runs, as the programs sit where it is. The original's can, before and after a capture. One that is on its way while it is to be captured makes the capture fail, and nothing is left of it.
- **One capture of a network at a time.**
- **It was tried on two servers.** Nothing in it counts on there being only two.
- **Between the servers it needs Virtax's own network.** Networks that are connected to others with EVPN were not tried.
- **If the leading `ramify-tap` is killed with `kill -9`** during a capture, everything runs on, and the points made until then are left behind, named `ramify-tap`.
- **One net for each machine** in the copy: the one that joins them.
- **A machine does stand still for its own capture**, as with any capture of Virtax: some 15 to 60 ms in the middle, and 1.6 s at the worst, on servers that were busy with several clusters. What is gone is standing still until the last one is done.
- **What a captured machine says to one that is not yet captured waits until that is done.** Asked all at once, as `ramify-tap` does unless told otherwise, that is a matter of some tens to some hundreds of milliseconds. With captures a second apart, as in one of our tests, a client that needs an answer from the first machine waits for that second, in the original too.
- **In a copy, a machine from an image cannot send for a moment** while Virtax's init sets its address. TCP does not mind. A program that sends UDP is told that the network is unreachable, some hundred times in our test that sends without a break, and some 35 to 190 of its datagrams get lost, over all six directions together. In a machine with a system of its own Virtax replaces the card: up to 64 in one direction. These are datagrams sent in the copy after it woke. All those that were under way at the cut arrive.
- **In a copy, a machine from an image has the old address on `lo`** and Virtax's new one on `eth0`. What it sends comes from the old one, but a program that asks which address `eth0` has is told the new one.
- It is not a replay: the copies go their own ways from that instant on.
- What machines share in other ways than by IPv4 on this network, such as a disk, or a server outside, is not part of the cut.

## Whose ideas

The cut is Chandy and Lamport's ([1985](https://lamport.azurewebsites.net/pubs/chandy.pdf)), and telling the sides by the message instead of a marker is Lai and Yang's (1987).

[VNsnap](https://www.cs.purdue.edu/homes/dxu/pubs/VNsnap_Tech_Report.pdf) (Purdue, 2009) already took such a cut outside the machines, which were not changed either: for Xen, in virtual switches of its own. It drops the packets from the future, delivers those under way to the original only, and shows that TCP makes up for both. What we add is that no packet is given up: those from the future wait, and those under way are in every copy. So it holds for UDP as well. And it works on a network that is not ours, in a kernel that is not changed.

[Samewire](https://github.com/Sacura1/samewire), another entry of this hackathon, also forks a network of machines on stock Virtax, with their addresses kept and nothing in the machines. It holds all of them still while they are captured. [virtax-cut](https://github.com/Automationbot24x7/virtax-cut), another one, keeps the packets in flight, with a service in each machine that carries its traffic.
