# Incremental checkpoints with a sealed virtio-blk upper

This experimental backend targets a single writable Async drive. A restore reads
untouched sectors on demand from an immutable JuiceFS disk. All guest writes
land on XFS. The host resumes the guest before scanning the sealed dirty bank,
compacting the local view, or publishing disk and memory to shared storage.

On boot and restore with a sealed drive, Firecracker requests explicit
local first-touch allocation (`MPOL_LOCAL`) for private guest DRAM when the
launching thread uses the default NUMA policy. This avoids Linux automatic
NUMA hint scans on these mappings. Rebuilding a writable KVM mapping after
a scan can otherwise mark unchanged pages dirty, even on a guest read.
The trade-off is losing automatic page migration on these ranges. The
request never pins a node or migrates resident pages. Shared, hugetlb and
hotplug mappings keep their original policy. Firecracker keeps the default
behavior when the NUMA calls return an error. An outer syscall filter must
allow `get_mempolicy` and `mbind` or return an error instead of killing the
process. Both calls precede Firecracker's VMM filter. Dirty logging, the
set of dirty pages written and the snapshot format follow the same rules.

## How a generation is captured

1. Restore B from G0's vmstate, memory file and read-only disk. Keep a
   generation stamp per 512-byte sector. A completed write stamps that sector
   and marks it in the current dirty bank. A failed or short write, failed
   flush (including a guest flush), or failed snapshot drain sets the sticky
   failure word. The drive then returns `IOERR` for all subsequent reads,
   writes and flushes and rejects future captures. A zero overwrite is a
   modification. Guest filesystem metadata writes preserve hole punching.
   The Async device does not advertise block DISCARD.
2. Before pausing, prepare an empty local upper and clean mark bank. Only one
   outstanding capture is admitted. Pause vCPUs, drain and fsync the device,
   save vmstate and a sparse KVM dirty-memory diff on local storage, advance
   the write generation, then resume. A device error prevents the cut.
   With `deferred_sync: true`, a filtered VMM worker retains the original
   writable vmstate and memory files. After guest handoff, or before stopping
   a VM that will stay paused, sandboxd signals the worker to start both
   fsyncs. The coordinator's `finish` can request the same sync independently
   and always waits for the matching receipt before merge or publication.
   Reopening a file could miss a writeback error recorded for its writer.
   Synchronous requests still fsync both files before reporting success.
3. In the background, clone the previous cumulative local view into the
   inactive cumulative file with XFS FICLONE. Coalesce dirty sectors and apply
   aligned interiors with FICLONERANGE. Copy only the modified bytes at
   unaligned edges. Fsync before advancing the merged-generation word. Reads
   resolve to the live upper, sealed upper, committed cumulative file, or G0.
   Pending reads keep their registered file slot until the next drain.
   Three upper slots plus two cumulative slots bound local disk file count.
   A 2 GiB disk requires 16 MiB of sector stamps and 8 MiB of mark banks.
4. In parallel, build G1 in a temporary directory on a writable JuiceFS mount.
   Use same-filesystem copy_file_range to clone G0's disk and memory. Pack
   frozen dirty sectors and allocated extents of the sparse RAM diff on the
   publication mount, then overlay the ranges from each pack. If the frozen
   file already resides on that filesystem, copy its ranges directly.
   A complete overwrite skips the parent and pack and uses one sequential
   upload or a local range copy. Copy vmstate, sync and rename the directory.
   G2 uses published G1 as its parent. B keeps reading untouched
   sectors from G0. C opens just its chosen complete generation. JuiceFS
   compaction and object traffic depend on the mount and chunk layout.

## Reducing remote memory ranges

KVM may conservatively dirty unchanged pages when a host page migration
invalidates a mapping and the guest subsequently reads that page. The VMM
still captures every dirty page. After resume and writer verification, the
publisher can compare the allocated ranges of the frozen memory diff against
one private local copy of the committed memory file (`memory.ref`). It uses
byte equality, including explicit zero overwrites. Only this local file
receives read-ahead hints, limited to 128 MiB of captured ranges per VM.
The shared parent never needs to be read back for comparison.

For a destination on another filesystem, a complete local capture
can seed this cache via XFS cloning. For a new sealed Full, the paused VMM
checks RAM in 128 KiB chunks and leaves zero chunks sparse. It batches
contiguous occupied chunks into writes of up to 8 MiB. Existing
outputs still get dense writes. For clone-only local publication sandboxd
may set `FC_SEALED_FULL_DIRECT=1` after verifying direct I/O alignment on
the capture filesystem. This opens only a newly created sealed Full memory
file with `O_DIRECT`. The sync receipt remains mandatory. Shared uploads
read the local image, so sandboxd keeps it buffered. Diffs, VM state, and
the guest block device keep their existing I/O policies.

The fresh-boot publisher marks the Full in
the pending record so a hole supplies zeros during upload. A Diff inherits
holes from its parent and still writes explicit zeros over inherited data.
In the worst case, budget one guest RAM image per live workspace in addition
to normal captures. The next candidate shares
unchanged extents with the previous one. The publisher can join runs across
gaps up to 16 KiB using this complete candidate. Extra bytes are capped at
half the changed bytes and 1 MiB per generation. Sparse diff holes never
supply gap data. The published image remains complete and independent.

The workspace commits the file identity, size and change time together with
the parent receipt. A missing or stale cache, a clone or comparison error,
or a restored VM without a complete local capture uses the original sparse
ranges. A publication replay can discard the cache. Same-filesystem
publication keeps its direct copy path. No cache file is needed to restore
a published snapshot.

## Mixed reads and pause latency

The device waits for earlier write completions before resolving sector owners.
A mixed read uses one fixed-file io_uring read per contiguous run and one guest
completion. Each completion event submits at most one continuation and yields.
Later requests on that device wait on the virtqueue until the last run retires.
Other devices and API requests can proceed. A short or failed run reports
IOERR and marks the transferred prefix dirty. A 1 MiB alternating read can
still take 2,048 runs. Reset and paused snapshot drains wait for every
outstanding operation, so a slow lower file can extend the pause. There is
no wall-clock bound on these drains.

## Workspace control file

`epochs` has a 4096-byte header followed by two mark banks, each with one byte
per 512-byte sector. The coordinator and VMM preallocate the entire file
before mapping it so a mark update never has to fill a sparse hole on a full
filesystem. Keep the file private and never truncate or replace it while in use.

| Byte offset | Atomic u32 | Initial value | Meaning |
| --- | --- | --- | --- |
| 0 | epoch | 1 | Active write generation, advanced only after a successful paused cut |
| 4 | merged | 0 | Latest local cumulative view installed after fsync |
| 8 | failed | 0 | Permanent drive failure when set to 1 |
| 12 | claimed | 0 | Set to 1 atomically by the first VMM open and never cleared |
| 16 | acknowledged | 0 | VMM stores the current epoch after pause and again after device save |
| 20 | requested | 0 | Last epoch for which the CLI may have sent a snapshot request |
| 24 | submitted | 0 | Epoch whose snapshot writers were handed off or synced inline |
| 28 | sync request | 0 | Epoch released for deferred sync by the publisher |
| 32 | verified | 0 | Last epoch synced successfully, or UINT32_MAX on permanent writer failure |
| 36 | sync protocol | 1 | Set by the matching helper at workspace initialization |

Deploy the VMM and helper together. The sealed worker starts before VMM
seccomp installation and applies the same VMM filter before accepting work.
The VMM holds an exclusive flock on `epochs` for the mapping lifetime.
Each VMM needs a fresh workspace, even after an exit before the first cut.
Both boot and restore require dirty page tracking and Writeback caching for
the sealed drive. Snapshot creation requires a paused VM. A request that
fails these checks does not consume a dirty window.
The coordinator uses bank `(epoch - 1) % 2` for the active generation and
leaves the claim untouched. Only boot and restore can construct layers.
Other drives cannot use any layer or control inode, including through a
hotplug or PATCH alias. PCI unplug of the sealed drive is rejected.

## Running the reference coordinator

Use a trusted private workspace on reflink-enabled XFS, an immutable generation
visible on both a read-only JuiceFS mount and a writable publisher mount, and
Linux Python 3.10+ with libatomic. Use the same G0 on both mounts. Configure
the snapshot's drive path as `overlay.ext4`, io_engine Async, cache Writeback,
and enable KVM dirty tracking on restore. Initialization checks the local
clone operation and the atomic control words before committing a workspace.
It removes its own new workspace on setup failure and leaves existing
workspaces alone. Start the VMM with the workspace
as its working directory. `FC_SEALED_BLOCK_PATH` must resolve to the same device
and inode as exactly one writable Async drive. Keep the workspace files next
to that drive's configured path. When using a jail, expose all paths inside
the VMM's filesystem namespace. The CLI requires read access to the API
peer's `/proc/PID/maps`. It checks the control mapping on every connection and
clears the acknowledgement before each pause and snapshot. Both calls must
return success with a fresh acknowledgement in the claimed workspace.

Example host commands

```sh
python3 tools/sealed-block/checkpoint.py init /xfs/B /ro/G0/overlay.ext4 /pub/G0
(cd /xfs/B && FC_SEALED_BLOCK_PATH=overlay.ext4 firecracker --api-sock /xfs/B/api)
# From another shell, load /ro/G0/vmstate and /ro/G0/memory via /snapshot/load.
python3 tools/sealed-block/checkpoint.py capture /xfs/B /xfs/B/api /pub/G1
python3 tools/sealed-block/checkpoint.py capture /xfs/B /xfs/B/api /pub/G2
python3 tools/sealed-block/checkpoint.py init /xfs/C /ro/G2/overlay.ext4 /pub/G2
```

Keep the lower disk readable for the lifetime of the VM and the current
publication parent immutable until the next publication commits. The helper
gets disk geometry from the local mark banks. It does not reopen the original
lower path to size subsequent generations. The VMM still needs the original
backing data for untouched sectors. A storage backend that invalidates open
files on unlink requires a separate retention mechanism.

The capture command waits for publication and local merge while the resumed
guest runs. A concurrent capture receives a busy error before pause. If a
post-resume job fails, retain the workspace and run `finish /xfs/B` using
the same script. Each new publication checks that its disk and sparse RAM
files match the parent's logical sizes and that vmstate is nonempty.
After the initial caller-supplied G0, the workspace records the parent's
capture ID. The next publication checks that ID and generation before
copying any ranges. After a rename, a retry checks the receipt and all
three file types and lengths against the sealed inputs without requiring
the old parent. These checks cannot detect same-size content changes.
An error in the next live generation still allows publication of the
sealed generation. In that case `finish` skips any outstanding local
merge and leaves the merged word unchanged.

Under the workspace lock, the CLI journals preparation and then persists the
snapshot phase before setting the requested epoch and sending the request.
Retry `capture` after a preparation or pause failure. It can discard an empty
staging directory and roll back a pending phase only before the requested
epoch is set. Check VM state after a lost pause response. A cleanup error
after commit leaves the new parent installed. Remove only the named obsolete
staging directory after verifying the commit.

A capture failure after VMM preflight permanently blocks new snapshots
because KVM may already have cleared dirty bits. A deferred writer error
also blocks publication of that cut even if the disk epoch has already
rotated. Neither advances the published parent. If the
VMM exits before recording success, `finish` fails closed. A verified cut
can still be published after VMM exit. A 120-second wait timeout leaves the
request pending for retry. A pre-cut failure can consume dirty bits. For an
unverified lost VMM, writer failure, ambiguous resume or failed snapshot,
restart from a committed remote generation in a fresh workspace.
Recovery after host power loss,
sandboxd lifecycle integration, a versioned control API, multi-drive
coordination and adaptive merge scheduling are follow-up work.

## Performance and choice of backend

The following are two separate three-round experiments on one Hong Kong
bare-metal host. Each VM had 2 vCPUs, 1 GiB RAM and a 2 GiB ext4 drive. A, B
and C were independent VMMs in an isolated Pod. JuiceFS 1.4.1, Redis and the
S3 service shared that host. The results exercise the storage protocol;
deployment across physical hosts needs further testing. Durations are
medians in ms. Total pause runs from issuing pause through resume returning.
Stage medians are computed independently.

Under a running writer (at least 128 MiB dirtied), the preliminary prototypes
gave the following breakdown.

| Backend | Device fsync | vmstate | RAM diff | Disk freeze | Total pause |
| --- | ---: | ---: | ---: | ---: | ---: |
| Host FUSE | 58.5 | 0.42 | 53.5 | 18.67 | 132.6 |
| Native full XFS clone | 58.0 | 0.39 | 63.3 | 12.51 | 135.2 |
| Native seal and rotate (fixed number of generations) | 58.3 | 0.38 | 62.8 | 0.16 | 122.9 |

For a long-lived B, option 1 clones the entire cumulative upper while paused,
then rotates between two slots. Option 2 seals immediately, then merges in
the background into bounded storage. In the comparison below G1 wrote 32 MiB
sequentially after random writes; G2 scattered 32 MiB across about 8,194
ranges. Both also dirtied 32 MiB of application RAM per capture.

| Option | G1 pause | G2 pause | G2 device fsync | G2 RAM diff | G2 disk cut | Async local merge | Async G2 publish |
| --- | ---: | ---: | ---: | ---: | ---: | ---: | ---: |
| 1. Clone then rotate | 70.89 | 482.14 | 287.56 | 30.95 | 161.823 | — | 2,283 |
| 2. Rotate then merge | 47.06 | 262.83 | 228.77 | 30.60 | 0.018 | 207.08 | 2,330 |

Option 2 reduced G2 pause by 45.5%. The device fsync difference also
contributes. In a 100-generation light-write run the median/P99 pauses were
17.26/29.40 ms (option 1) and 3.85/4.43 ms (option 2). Fresh C VMMs restored
G1, G2, G25, G50, G75 and G100 and checked the application RAM, full file,
process identity and hole transitions. Both variants measured zero disk-mount
GET bytes on restore, zero allocated local data blocks after the first 1 GiB
read and zero shared PUT bytes during guest random writes.

The same 32 MiB cost 0.318 ms with one range call, 249.405 ms split into
8,192 contiguous calls and 332.002 ms with 8,192 dispersed calls. The table
shows the impact of sustained background work on prewarmed 4 KiB QD1 writes.
P99 includes the guest fsync in the last column.

| Option 2 background work | Write IOPS | P99 ms | Write + fsync IOPS | P99 ms |
| --- | ---: | ---: | ---: | ---: |
| Idle | 42,346 | 0.033 | 3,134 | 1.234 |
| Local merge | 41,938 | 0.033 | 1,667 | 2.009 |
| Publication | 39,149 | 0.048 | 2,833 | 1.508 |
| Merge + publication | 38,555 | 0.050 | 1,159 | 3.997 |

Prioritize option 2 for pause-sensitive workloads. Option 1 remains a candidate
for infrequent checkpoints with strict synchronous-write latency targets.
Range coalescing, scheduling merge separately from upload, and testing against
the workload's fsync SLO matter. These measurements isolate the cost of range
replay and writeback; attribution to a specific XFS lock would need tracing.
