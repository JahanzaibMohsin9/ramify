# Measured


On one 16-core server on Google Cloud (n2-standard-16, nested virtualization). [results/](../results) has the logs, and `scripts/reproduce` makes them again.

**Are group points consistent?** Four clusters of six machines were captured at the same time, over and over, while every machine streamed to every other (`scripts/under-load`):

| | Forks in which every connection carried on | Stood still: median, longest |
|---|---|---|
| Virtax's captures alone, asked for at the same moment | 38 of 48 | |
| Virtax's pause: pause all, capture all, resume all | 89 of 96 | 1.2 to 1.4 s, 13 s |
| The same, resumed only once every point is ready | 48 of 48 | 2.0 to 2.3 s, 16 s |
| Ramify | 48 of 48 | 0.7 to 0.8 s, 4 s |

The second way looks safe, and mostly is. But when the server is busy, a machine can be resumed before its capture was taken, and then its snapshot is from a later moment than the others. Waiting for every point cures that, and holds the cluster about three times as long as Ramify does. Captures taken one after another broke in 5 of 5 (`ramify selftest --control apart`).

**Does it hold across two servers?** With the members spread over two servers of 8 cores, every fork started on another server than its original, and all connections carried on in 20 of 20. In 20 more, a member was moved to the other server just before each capture, while it ran: all connections carried on through every move and in every fork. Virtax took 0.3 to 2.6 s for a move, and the longest silence on a connection during one was 0.18 s. Captures one after another broke in 20 of 20 here too. `move` is a fault like the others when you have a second server: [how to](../docs/two-servers.md).

**How long does the app stand still?** On an idle server, 8 of 10 captures of three machines took less than 0.1 s, one 0.6 s and one 1.5 s. When five clusters are explored at once, half of the captures take less than 1.0 s, nine in ten less than 2.2 s, and the longest of 720 took 4.6 s (etcd 3.5.1). The machines share the server's disks then, and Virtax takes longer.

**Does forking find bugs faster than booting a new cluster for every try? Not here.** The same faults, checks and width, taking turns on the server (`scripts/compare`, measured with the first version of Ramify):

| Each branch starts | Branches a minute | Frequent bug (3.5.5) | Rare bug (3.5.1) |
|---|---|---|---|
| at the end of an earlier branch (the default) | 20 to 22 | 22 of 60 | 3 of 160 |
| always at the first group point | 20 to 24 | 34 of 60 | 2 of 160 |
| at a newly booted cluster | 20 to 22 | 24 of 60 | 0 of 160 |

etcd starts in seconds, so there is little to save, and taking group points costs about as much. For the frequent bug, starting at the first point even did better than growing a tree. The rare bug showed too seldom to tell the three apart. A system that takes minutes to reach an interesting state should gain more, but we have not measured one. What a booted cluster cannot give is the walk back: there is nothing to go back to.
