# On two servers

One server is enough for everything Ramify does. With two, the members of a cluster talk over a real network, every fork begins on another server than its original did, and a machine can be moved from one to the other while it runs, as one more fault.

When a cluster has more than one worker, Ramify puts neighbours on different ones, and starts from another one with each fork. There is nothing to set.

```bash
ramify selftest --moves            # moves a member before every capture, and looks at every connection
ramify move CLUSTER MEMBER         # by hand
ramify explore SCENARIO --faults kill,power,isolate,move
```

`move` is a fault only when you name it, as it needs a second server. A group point cannot be taken of a machine in the middle of a move: either the capture comes out right, or it is refused.

## A cluster of two ordinary servers

Virtax needs storage that all workers share. If you have no such device, one of the servers can lend its disk. This is what we did, with two virtual machines of 8 cores:

```bash
# on the first server, 10.0.0.3
sudo scripts/share-disk 10.0.0.3 140G 72616d69-6679-4000-8000-000000000001 \
    nqn.2026-12.ramify:worker-0 nqn.2026-12.ramify:worker-1
```

It does not outlive a restart of the server; run it again before Virtax starts. Then the parts of `cluster.toml` that matter:

```toml
[cluster.worker.storage]
local = "/var/lib/virtax/storage"
[cluster.worker.storage.target]
paths = ["10.0.0.3:4420"]
subsystem = "nqn.2026-12.ramify:pool"
[cluster.worker.storage.pools.shared]
nguid = "72616d69-6679-4000-8000-000000000001"

[[control]]
name = "ctl-0"
ssh = "me@10.0.0.3"
at = "10.0.0.33"

[[worker]]
name = "worker-0"
ssh = "me@10.0.0.3"
at = "10.0.0.3"
[worker.storage.target]
host_nqn = "nqn.2026-12.ramify:worker-0"
host_id = "72616d69-6679-4000-8000-0000000000a0"

[[worker]]
name = "worker-1"
ssh = "me@10.0.0.4"
at = "10.0.0.4"
[worker.storage.target]
host_nqn = "nqn.2026-12.ramify:worker-1"
host_id = "72616d69-6679-4000-8000-0000000000a1"
```

What we ran into:

- A control node and a worker on one server need an address each, as they use the same ports. `10.0.0.33` is a second address of the first server.
- The pool needs 64 GiB for each worker.
- Virtax asks for `net.ipv4.conf.all.rp_filter` to be 0 or 2.
- The shared disk is the limit. A fork reads its memory from it, since the other server has nothing cached. Five clusters of PostgreSQL at once took all of its 230 MB/s, and everything took much longer. We explored two at a time.
