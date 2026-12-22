# The logs behind the numbers

All from one 16-core server on Google Cloud. `scripts/reproduce` makes most of them again.

| | |
|---|---|
| `selftest.log`, `selftest-apart.log` | group points on an idle server, and captures one after another, which must break |
| `break-captures.log`, `clock.log` | captures broken on purpose; a clock fault through captures and forks |
| `under-load.log`, `under-load-2.log` | the four ways to capture, in two runs |
| `under-load-paused.log` | 48 more rounds of Virtax's pause, capture and resume |
| `explore-*`, `walkback-*`, `blame-*` | what the commands printed; the `.jsonl` is the journal, the `.html` the report |
| `compare.log` | forking against booting anew, measured with the first version of Ramify |
| `virtax/first*` | how the bug in Virtax was found |
| `virtax/calm-*` | a follower that lost power, watched for 10, 5 and 1 minutes with no load, and then the leader's restart |
| `virtax/cut-power-*` | the same with the load going on. Lines written at the same moment overlap in places |
| `virtax/heavy-load-10-minutes.log` | the one cluster in which the leader's restart did not help within a minute |

A run of `scripts/reproduce` is not the same twice: the forks are real machines, and drift apart.
