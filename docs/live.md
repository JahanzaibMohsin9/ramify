# Fork a running network, with nothing installed in it

`ramify-tap` captures a network of Virtax machines while it runs, and brings up a copy of it beside the original. The copy has the same addresses, its connections are open, and what was on the wire arrives.

There is no agent in the machines, no overlay between them, and Virtax is as it comes. The machines are never stopped together: each is captured when Virtax gets to it, even a second after the first, and together the captures are still a state that the network can have been in. All of this is done from the server, by programs in its kernel (eBPF).

```bash
ramify-tap capture mch_db mch_standby mch_client --journal shop.json     # they run on
ramify-tap fork shop.json                                                # a second one, in about 0.6 s
ramify-tap remove 5c44a991                                               # and it is gone
```

This is what we saw with PostgreSQL 18.7 from its own image: a primary, a synchronous standby, and `pgbench` writing all the time. The machines were captured one after another, over a second:

- `pgbench` in the copy goes on over the connections it had, with 0 failed transactions.
- The standby in the copy is still connected, by the connection that was opened in the original.
- In both, the books balance: accounts, tellers, branches and history add up to the same.

The same captures without the cut left `pgbench` hanging in every copy, 8 of 8. [The numbers](#measured) are below.

## The problem

Virtax captures one machine at a time, and each capture is of a moment of its own. Between the moments of A and B, two things go wrong:

- **From the future.** A is captured, runs on, and sends B a packet. B receives it and is captured. In the copy B has heard something that A never said.
- **Lost.** A sends a packet and is captured. B is captured before it arrives. In the copy A has sent it, B has not got it, and nobody is going to deliver it.

TCP repairs the second, after a while. Nothing repairs the first: the copy is in a state that the original could never have been in.

The usual cure is to stop everything, capture everything, and let go. That is what [Ramify's own agent](../README.md#how-a-cluster-is-captured-at-one-instant) does, and everyone waits for the slowest.

## The cut

Chandy and Lamport showed in 1985 that nothing has to stop. It is enough to know, for each message, which side of the cut its sender was on, and to keep what was under way. Lai and Yang (1987) put one bit on each message for that. Ramify puts nothing on the wire at all, because the server sees both ends:

1. **When does a machine change sides?** Before Virtax captures a machine, its monitor takes the network card's queues away from the kernel, with an `ioctl` to vhost-net. That call returns when nothing of the machine is being sent any more. A tracepoint on its return flips the machine's side. From then until the queues are given back, the machine is captured, so every packet that it sends is clearly from before or from after.
2. **Each packet is looked at on its way into the receiver's tap** (a tcx program), and both sides are known there:

   | Sender | Receiver | |
   |---|---|---|
   | before | not captured yet | delivered, and a copy is kept for now |
   | before | captured | **under way**: goes into the journal, and is delivered when the machine runs on |
   | after | not captured yet | **from the future**: held until the receiver is captured |
   | after | captured | delivered |

3. **What had the receiver really read?** A packet in its tap's queue was delivered, but the machine has not seen it. So when the queues are about to be given back, the program walks the tap's rings in the kernel, and reads which of its numbered packets still lie there. They were under way too.

The result is one point of Virtax for each machine, and a journal of the packets that were under way. If anything about a packet cannot be told, or a buffer ran out, the capture is refused and its points are removed.

## The copy

Virtax gives every machine of a cluster an address of its own, so a copy gets new ones. But its programs know the old ones, and have connections open to them. For that, two more programs sit on the taps of the copy:

- Between its machines, packets go from tap to tap under the **old addresses**. They never meet the original's.
- Towards the outside, addresses are translated in both directions, so Virtax's rules hold as ever. **By default a copy reaches nothing outside**: nothing in it knows that it is a copy, and it would go on with the original's work. `--outside` lets it.
- Virtax's answers to DNS and DHCP are translated as well, so a machine that asks who `db` is, or what its own address is, hears what it always heard.
- A machine that is up before the others is given nothing yet, and what is sent to one that is not up waits. Each gets **what was under way first**, and then the rest in order.

In a machine made from an image, Virtax's init sets the new address when it wakes. A program of 0.4 MB is put into it for a moment through Virtax's own file service, gives it the old one back, and is removed again. The image needs no shell. It leaves the machine's interface as init has set it: on a busy server init is told of the network a second time, and whatever it did not set there itself it sets anew, link and all. We lost packets to that before we saw why. So the old address goes on the loopback interface, with rules to speak from it.

A machine with a system of its own needs nothing. Virtax gives it another card when it wakes, with a new hardware address, so what was under way waits until it has asked for its address by DHCP and used it.

You can capture a copy again, and make several copies of one capture at the same time.

## Measured

Virtax 0.1.27 on one server with 16 cores (n2-standard-16, nested virtualization), with three machines of two cores each. `scripts/live-test` does all of it, and [results/live](../results/live) has every round.

| | Forks that are whole | Originals untouched | Each stood still: median, longest | From first to last capture | Under way | Held, from the future | Copy ready in |
|---|---|---|---|---|---|---|---|
| Messages, asked 40 ms apart | **8 of 8** | 8 of 8 | 14 ms, 283 ms | 86 to 101 ms | 720 to 837 | 287 to 3014 | 0.69 s |
| The same, with TCP as fast as it goes | **8 of 8** | 8 of 8 | 17 ms, 313 ms | 80 to 115 ms | 614 to 919 | 197 to 2199 | 0.75 s |
| PostgreSQL, asked at once | **8 of 8** | 8 of 8 | 87 ms, 428 ms | 0 to 13 ms | 0 to 2 | 0 to 5 | 0.66 s |
| PostgreSQL, asked 500 ms apart | **8 of 8** | 8 of 8 | 55 ms, 348 ms | 1007 to 1233 ms | 12 to 14 | 26 to 35 | 0.65 s |
| *Without the cut:* messages, 40 ms apart | **0 of 8** | 7 of 8 | | | | | 0.67 s |
| *Without the cut:* PostgreSQL, 500 ms apart | **0 of 8** | 8 of 8 | | | | | 0.65 s |

The same with three such clusters on the server at once, each captured and forked while the others are:

| | Forks that are whole | Originals untouched | Each stood still: median, longest | From first to last capture | Under way | Held, from the future | Copy ready in |
|---|---|---|---|---|---|---|---|
| Messages | **12 of 12** | 12 of 12 | 44 ms, 636 ms | 10 to 632 ms | 67 to 5503 | 0 to 3393 | 1.1 s |
| Messages, with TCP as fast as it goes | **12 of 12** | 12 of 12 | 39 ms, 428 ms | 35 to 456 ms | 293 to 1742 | 360 to 2415 | 1.1 s |
| PostgreSQL | **12 of 12** | 12 of 12 | 76 ms, 422 ms | 6 to 188 ms | 0 to 3 | 5 to 13 | 0.8 s |

And machines that boot a system of their own, Debian 13 from its cloud image, with the messages: **5 of 5**, ready in 1.0 to 1.2 s ([log](../results/live/debian.log)).

*Messages*: every machine sends each other numbered messages, over UDP and TCP, as busybox. In a copy, no machine may have heard a message that its sender does not know of, none may come twice, every TCP connection has to carry on without a gap, and every message that was under way has to arrive.

*PostgreSQL*: as above. Five seconds after the copy is ready, the client has to have gone on without a failure, the standby must not have to connect again, and the books must balance.

*Untouched* means that the original lost nothing, and heard nothing twice, through the capture.

## See it on GitHub's machine

The workflow [`live`](../.github/workflows/live.yml) makes one of GitHub's own machines a Virtax cluster and runs the same test there, with the cut and without it. Without it, the test **must** fail. [One such run](https://github.com/JahanzaibMohsin9/ramify/actions/runs/52700147482): 10 of 10 forks whole with the cut, 0 of 10 without.

## Run it

It runs as root on the worker that the machines are on, with `VIRTAX_API` and `VIRTAX_API_KEY` set. Releases after 0.1.2 have it. From the source it takes `libbpf-dev` and a newer `clang` than 18, which crashes on it; Ubuntu 26.04 has one:

```bash
cargo build --release -p ramify-tap --target x86_64-unknown-linux-musl
sudo --preserve-env=VIRTAX_API,VIRTAX_API_KEY target/x86_64-unknown-linux-musl/release/ramify-tap capture ...
```

The points that a capture makes are Virtax's own, named `ramify-tap`; remove them with `vx point remove` when you need no more copies.

## What it does not do

- **One worker.** All machines of the network have to be on the same server. The rest of Ramify works across several.
- **One net for each machine** in the copy: the one that joins them.
- **A machine does stand still for its own capture**, as with any capture of Virtax: 40 ms in the middle, and at the worst 0.4 s, or 0.6 s with three clusters on the server at once. What is gone is standing still until the last one is done.
- **What a captured machine says to one that is not yet captured waits until that is done.** Asked all at once, as `ramify-tap` does unless told otherwise, that is a matter of some tens to some hundreds of milliseconds. With captures a second apart, as in one of our tests, a client that needs an answer from the first machine waits for that second, in the original too.
- **In a copy, a machine from an image cannot send for a moment** while Virtax's init sets its address. TCP does not mind. A program that sends UDP is told that the network is unreachable, some hundred times in our test that sends without a break, and some 35 to 190 of its datagrams get lost, over all six directions together. In a machine with a system of its own Virtax replaces the card: up to 64 in one direction. These are datagrams sent in the copy after it woke. All those that were under way at the cut arrive.
- **In a copy, a machine from an image has the old address on `lo`** and Virtax's new one on `eth0`. What it sends comes from the old one, but a program that asks which address `eth0` has is told the new one.
- It is not a replay: the copies go their own ways from that instant on.
- What machines share in other ways than by IPv4 on this network, such as a disk, or a server outside, is not part of the cut.

## Whose ideas

The cut is Chandy and Lamport's ([1985](https://lamport.azurewebsites.net/pubs/chandy.pdf)), and telling the sides by the message instead of a marker is Lai and Yang's (1987).

[VNsnap](https://www.cs.purdue.edu/homes/dxu/pubs/VNsnap_Tech_Report.pdf) (Purdue, 2009) already took such a cut outside the machines, which were not changed either: for Xen, in virtual switches of its own. It drops the packets from the future, delivers those under way to the original only, and shows that TCP makes up for both. What we add is that no packet is given up: those from the future wait, and those under way are in every copy. So it holds for UDP as well. And it works on a network that is not ours, in a kernel that is not changed.

[Samewire](https://github.com/Sacura1/samewire), another entry of this hackathon, also forks a network of machines on stock Virtax, with their addresses kept and nothing in the machines. It holds all of them still while they are captured. [virtax-cut](https://github.com/Automationbot24x7/virtax-cut), another one, keeps the packets in flight, with a service in each machine that carries its traffic.
