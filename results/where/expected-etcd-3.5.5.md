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
