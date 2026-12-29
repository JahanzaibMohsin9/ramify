# What `ramify where` should name in etcd 3.5.5

Written before its first trial on this bug had ended, so that the answer cannot be bent to what comes out.

etcd fixed the bug in 3.5.6 with commit 563713e12, "call the OnPreCommitUnsafe in unsafeCommit". Outside of tests it moves
one call within `server/mvcc/backend/batch_tx.go`:

- from `(*batchTxBuffered).commit`
- to `(*batchTxBuffered).unsafeCommit`, which a defragmentation calls directly, and which so far wrote what was applied
  without the number of the entry it was applied up to.

It counts as found when one of these is among the first ten that are named:

- `(*batchTxBuffered).commit`, `(*batchTxBuffered).unsafeCommit`
- `OnPreCommitUnsafe` of the backend's hooks

It counts as near when, among the first ten, there is only something of the defragmentation (`(*backend).Defrag`, `defrag`,
`defragdb`), or of saving that number (`cindex`). Anything else is not found.

## How the trials went

Written after them. The rule above was not changed.

| Trial | Machines | What it named |
|---|---|---|
| 1 | 0 of 1 | functions around the transaction buffer, none of the three |
| 2 | 1 of 3 | `unsafeCommit` in the first line on one; nothing useful on the others |
| 3 | 0 of 3 | on all three `hashmapAllocate`, which a commit calls, having run since the last `begin`: the right moment, and not the function |
| 4 | 2 of 2 | with the callers now shown: `hashmapAllocate`, called by way of `unsafeCommit` from `Defrag`, since the last `begin`, in the first line of both, as the ninth name. In 13 of 13 broken futures and 0 of 27 others, and in 17 of 17 and 1 of 23. On a third machine only 2 of 40 broke, and it said that this is too few |

The recorder and the comparison were changed after each of them, knowing the answer. So etcd shows no more than that the
method can work. Whether it does has to be tried on another bug.
