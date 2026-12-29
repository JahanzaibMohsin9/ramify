# Upgrading Virtax while things go wrong

An upgrade is the one time at which a cluster runs two releases at once, and for Virtax it is a way with no return: once
every node has the newer release, the leader raises the cluster's rules, and the older one is not let in again. This
scenario has Ramify break things on that way.

Three control nodes of the older release, under a steady load of changes, are given the newer one after another, as the
installer does it: a node's turn comes when the cluster knows of every node before it that its build applies the newer
rules. That is noted on the disk before the node is ended, so that a power cut never takes one back. Meanwhile Ramify
kills, cuts the power, stalls and cuts off nodes. A future may end anywhere on the way. It is then judged twice:

1. **as it is**, mostly with nodes of both releases: every node comes to a new change, all hold the same, and everything
   that was acknowledged is there;
2. **at the end of the upgrade**: with nothing more going wrong, the nodes that are left are upgraded at once. Within 90 s
   all must run the newer build at its rules, and the same three promises must hold again.

## What came out

On 29 December 2026, on GitHub's own machines, four at a time:

| | Futures | Ended with both releases running | With a power cut | Broken |
|---|---|---|---|---|
| 0.1.25 to 0.1.26 (rules 13 to 14) | 192 | 176 | 90 | none |
| 0.1.24 to 0.1.25 (rules 12 to 13) | 456 | 414 | 215 | none |

So these faults found nothing wrong with either upgrade. Every one could be finished, in 41 s at the median for 0.1.26,
whose leader waits at least 30 s before it raises the rules. The logs are in
[results/virtax/0.1.26](../../results/virtax/0.1.26).

**What this does not cover.** Only the control nodes are upgraded, not workers, host modules or ingress nodes. The time
before a raise is set to 3 s, not the usual hour. In nearly every future the rules were raised after the last fault, in the
second part, and not while things went wrong. The nodes are ended with SIGTERM, without Virtax's installer.

**Would it notice?** An upgrade that does not come to its end, yes: given 0.1.25 as the "newer" release too, the
cluster stays at rules 13, and the scenario is refused before any fault, 4 of 4
([log](../../results/virtax/0.1.26/upgrade-to-the-same-release.log)). That lost changes are noticed was not tried again
here. The checks for those are the ones of [targets/virtax](../virtax/README.md), where a planted bug shows that they can fail.

## Run it

```bash
targets/virtax-upgrade/build 0.1.25 0.1.26        # the checker, and both releases' control servers, checked against their sums
ramify explore targets/virtax-upgrade/upgrade.toml --faults power,kill,stall,isolate --width 1
```

For another pair of releases, change the rules that `finish` waits for in the scenario. Or fork this repository and start
the workflow `hunt` with `scenario` and `versions`.
