# The logs behind the numbers

All from one 16-core server on Google Cloud, but for `two-servers/` and the files named so, which are from two of 8 cores each. `scripts/reproduce` makes most of them again. Virtax was 0.1.17, unless a name says otherwise.

| | |
|---|---|
| `selftest.log`, `selftest-apart.log` | group points on an idle server, and captures one after another, which must break |
| `break-captures.log`, `clock.log` | captures broken on purpose; a clock fault through captures and forks |
| `under-load.log`, `under-load-2.log` | the four ways to capture, in two runs |
| `under-load-paused.log` | 48 more rounds of Virtax's pause, capture and resume |
| `explore-*`, `walkback-*`, `blame-*` | what the commands printed; the `.jsonl` is the journal, the `.html` the report |
| `compare.log` | forking against booting anew, measured with the first version of Ramify |
| `virtax/first*` | how the bug in Virtax was found |
| `virtax/second-*` | the same exploration once more: found again, and `blame` had no answer that time |
| `virtax/planted-*` | a bug planted in Virtax's control server, to show that the checks catch one; two runs |
| `virtax/calm-*` | a follower that lost power, watched for 10, 5 and 1 minutes with no load, and then the leader's restart; `-0.1.17-again` ran beside `-0.1.19`, for 2 minutes |
| `virtax/cut-power-*` | the same with the load going on. The last line, written over the first, spoils it in places |
| `virtax/heavy-load-10-minutes.log` | the one cluster in which the leader's restart did not help within a minute |
| `virtax/0.1.20/` | the second bug: how it was found and walked back, `cut-sender` with every release, the dead connections, and the searches afterwards (`hunt-*`) |
| `virtax/0.1.21/` | the second bug again, on 0.1.20 and on 0.1.21, which fixes it, and two searches (`hunt-*`). The fourth log of the first ends in the middle: Ramify hung there |
| `virtax/0.1.26/` | a search in 0.1.26 (`hunt-*`), and the upgrades under faults, from 0.1.24 to 0.1.25 and on to 0.1.26 (`upgrade-*`) |
| `0.1.20/` | on Virtax 0.1.20: the self-test and its control, on one server and across two, and etcd 3.5.5 found |
| `why/` | the bug of Virtax 0.1.17's control nodes over two servers: found, walked back, and the messages it takes, in two runs, with their reports |
| `drive/` | the drive that loses what was not flushed: the drive itself, a program that flushes too little on it and beside it, etcd with and without flushes, and what it costs; see [docs/drives.md](../docs/drives.md) |
| `0.1.19/` | on Virtax 0.1.19: the self-test and its control, etcd 3.5.5 found and walked back, 3.5.6 with nothing found, and the published release v0.1.0 doing the same |
| `two-servers/selftest*` | group points across two servers; `-moves` with a machine moved before each; `-apart` captured one after another, which must break; `-plain` asked for at the same moment without Ramify's protocol, which did not break on these idle servers |
| `two-servers/explore-*`, `walkback-etcd.log` | explorations with moves among the faults. In the first of etcd, one future failed because Virtax called a move off; Ramify now tries again |
| `postgres/quiet-*` | the primary's power cut 24 to 72 times for each version, and whether the replicas followed afterwards |
| `postgres/explore-*`, `walkback-*` | explorations of each version; the number at the end of a walk back is the branch it started from |
| `postgres/how-long-*` | two stuck replicas, opened and watched: one that waits for more log, and one that loops |
| `rqlite/10.11.0/found.log`, `found-3-MB-*` | rqlite nodes that no longer start after a power cut: with a database of 60 MB, and before that with one of 3 MB, in 10.10.2 |
| `rqlite/10.11.0/walkback.log` | when the first of them was settled |
| `rqlite/10.11.0/large-two-servers-*` | the same scenario over two servers, 48 futures, nothing found |
| `rqlite/10.11.0/starts.log` | four forks of the first: 30 starts each, all failed, and then one with the marker removed |
| `rqlite/10.11.0/half-checkpoint.*` | the same without Ramify and virtual machines: a script, and what it printed for both releases, for the trial fix and for the controls |
| `rqlite/10.11.0/while-checking.log` | what a node answers from such a file until its check is done |
| `rqlite/10.11.0/members-differ.log` | two members that differed when they were read, most likely for that reason. The checker now reads again before it says so |
| `hunts/` | the hunts in rqlite 10.10.2 that led there. `before-the-repair` has findings that were Ramify's fault: a kill reached only a program's first process |

A run of `scripts/reproduce` is not the same twice: the forks are real machines, and drift apart.
