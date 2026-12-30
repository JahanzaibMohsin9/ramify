# What `ramify where` should name in Virtax's two bugs

Written on 29 December 2026, before it was tried on either of them, and committed before the first run. The method was
made on etcd 3.5.5, with the answer known. It was not made on these, and is not changed for them: the first
run is with the commit that adds this sentence. (Two starts ended before anything was compared: the recorder could not be
attached, and the storage was full. What was changed for that is in the commits after it, and the comparison is not.) The programs are `virtax-control` as released, and
nothing is built for the test.

## The rule

The first ten different names that it prints as having run, or as the caller of that, in the order it prints them. What
stands after "since the last" does not count.

- **Found**: one of the functions below is among them.
- **Near**: none is, but one of the group named as near is.
- **Missed**: neither. Also when it says that nothing tells the futures apart.

A machine on which the bug does not come up, or breaks fewer than four futures again, says nothing about the method. It
is listed as such, and is not counted.

## boxd-sh/virtax#1903, in 0.1.17

A follower loses its power between taking a request for changes and answering it. The leader waits for that answer, with
no limit.

- Found: `Peer::append_entries` (the leader's request), or `Replica::learn` or `LearnSvc::call` (the follower's answer)
- Near: `openraft::replication::ReplicationCore`, or `stream_append_sequential`, which make that request

The cure is one line in `Network::new_client`, which makes the connection. That runs once, long before, and in every
future alike. No comparison of what ran can name it, and it is not expected.

## boxd-sh/virtax#2052, in 0.1.20

A leader loses its power while it sends its whole state to a follower, which then holds a lock for good.

- Found: `Peer::full_snapshot` (the leader sends), or `Replica::restore_rows` or `RestoreRowsSvc::call` (the follower
  receives, and holds the lock), or `Keeper::receive`, `Keeper::rows` or `Keeper::finish`, which that calls
- Near: any other function with `snapshot` in its name

## How easy that is

The program has 13,527 functions that can be watched. Far fewer run at all in such a short time, and those around
replication run more than most. So the share of these names among all functions that did run is to be given with the
result.

## What came of it

Written on 30 December 2026, after the run. Scored by a script, by the rule above.

| | Broke again | Verdict |
|---|---|---|
| 0.1.17, machine 1 | 9 of 48 | missed: it says that nothing tells them apart |
| 0.1.17, machine 2 | 29 of 35 | missed |
| 0.1.17, machine 3 | 6 of 48 | missed: it says that nothing tells them apart |
| 0.1.17, machine 4 | 40 of 47 | missed |
| 0.1.20, machine 1 | 50 of 120 | **found**: `restore_rows` is the sixth name |
| 0.1.20, machine 2 | 21 of 120 | missed: `full_snapshot` is the twelfth name |
| 0.1.20, machine 3 | 46 of 120 | missed |
| 0.1.20, machine 4 | 44 of 120 | near, by a function of the database library |

One of eight. **So `ramify where` does not do what it is for, and is not part of Ramify.** It stays on this branch. On
0.1.20 it called up to 39,091 orders of calls better than chance, which says that very much differs between an early
fault and a late one, and that it does not tell what matters from the rest. The share of the expected names among all
that ran, which was promised above, was not worked out, as there is no success to weigh with it.

etcd 3.5.5 with the frozen method, by its own rule: named on 3 of 5 machines, near on 1, missed on 1. That is the bug
that the method was made on.
