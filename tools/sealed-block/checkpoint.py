#!/usr/bin/env python3
# SPDX-License-Identifier: Apache-2.0
"""Reference single-writer coordinator for FC_SEALED_BLOCK_PATH on Linux."""

import ctypes
import errno
import fcntl
import json
import mmap
import os
import re
import shutil
import socket
import stat
import struct
import time
from contextlib import suppress
from pathlib import Path

UPPERS = ("overlay.ext4", "upper.2", "upper.3")
MERGED = ("merged.0", "merged.1")
FICLONE = 0x40049409
FICLONERANGE = 0x4020940D
SECTOR = 512
HEADER = 4096
ACK = 16
REQUESTED = 20
SUBMITTED = 24
SYNC_REQUEST = 28
VERIFIED = 32
SYNC_PROTOCOL = 36
SYNC_FAILED = 2**32 - 1


def resize(path, size):
    with path.open("wb") as f:
        f.truncate(size)


def member_size(path):
    member = path.lstat()
    if not stat.S_ISREG(member.st_mode) or not member.st_size:
        raise RuntimeError(f"invalid checkpoint member {path}")
    return member.st_size


def init(work, lower, parent):
    size = lower.stat().st_size
    if not size or size % SECTOR or member_size(parent / "overlay.ext4") != size:
        raise ValueError("expected a complete, sector-aligned disk of matching size")
    for name in ("vmstate", "memory"):
        member_size(parent / name)
    work.mkdir(mode=0o700)
    try:
        init_workspace(work, lower, parent, size)
    except Exception:
        # Only this invocation's new workspace can be removed.
        shutil.rmtree(work)
        raise


def init_workspace(work, lower, parent, size):
    (work / "lower").symlink_to(lower.resolve())
    for name in UPPERS + MERGED:
        resize(work / name, size)
    with (work / "epochs").open("x+b") as f:
        # A sparse mark bank can fault with SIGBUS when the disk fills.
        try:
            os.posix_fallocate(f.fileno(), 0, HEADER + 2 * (size // SECTOR))
        except OSError as e:
            if e.errno == errno.EOPNOTSUPP:
                raise RuntimeError("epochs requires filesystem preallocation") from e
            raise
        # Exercise libatomic before a VMM can claim the workspace.
        with mmap.mmap(f.fileno(), 0) as table:
            words = Words(table)
            words.set(0, 1)
            words.set(SYNC_PROTOCOL, 1)
    # Discover an unsupported local merge before consuming any dirty bits.
    with (work / MERGED[0]).open("rb") as src, (work / MERGED[1]).open("r+b") as dst:
        fcntl.ioctl(dst.fileno(), FICLONE, src.fileno())
    save_state(work, {"parent": str(parent.resolve()), "generation": 0})


def save_state(work, state):
    path = work / "state.new"
    with path.open("w") as out:
        json.dump(state, out)
        out.flush()
        os.fsync(out.fileno())
    path.replace(work / "state.json")
    sync_dir(work)


class Words:
    def __init__(self, table):
        self.table = table
        atomics = ctypes.CDLL("libatomic.so.1")
        self.load = getattr(atomics, "__atomic_load_4")
        self.load.argtypes = [ctypes.c_void_p, ctypes.c_int]
        self.load.restype = ctypes.c_uint32
        self.store = getattr(atomics, "__atomic_store_4")
        self.store.argtypes = [ctypes.c_void_p, ctypes.c_uint32, ctypes.c_int]
        self.store.restype = None

    def address(self, offset):
        return ctypes.addressof(ctypes.c_char.from_buffer(self.table, offset))

    def get(self, offset):
        return self.load(self.address(offset), 2)

    def set(self, offset, value):
        self.store(self.address(offset), value, 3)

    def sectors(self):
        # The VMM checked both mark banks against the opened disk on restore.
        # The original lower name may no longer resolve to that file.
        sectors, extra = divmod(len(self.table) - HEADER, 2)
        if extra or sectors <= 0:
            raise RuntimeError("invalid checkpoint mark banks")
        return sectors


def verify_peer(peer, control):
    # Bind every connection (including resume) to the mapped inode. Even two
    # simultaneous captures with swapped sockets must fail before pause.
    pid, _, _ = struct.unpack(
        "3i", peer.getsockopt(socket.SOL_SOCKET, socket.SO_PEERCRED, 12)
    )
    with Path(f"/proc/{pid}/maps").open("rb") as maps:
        for line in maps:
            _, perms, offset, dev, inode, *_ = line.split()
            if (
                perms == b"rw-s"
                and int(offset, 16) == 0
                and int(inode) == control.st_ino
            ):
                major, minor = dev.split(b":")
                if os.makedev(int(major, 16), int(minor, 16)) == control.st_dev:
                    return
    raise RuntimeError("API peer has not mapped this workspace")


def api(sock, control, method, route, body):
    # Restore only needs workspace initialization. Avoid loading the CLI's
    # HTTP stack in every process on the restore path.
    import http.client

    class Connection(http.client.HTTPConnection):
        def connect(self):
            self.sock = socket.socket(socket.AF_UNIX)
            self.sock.settimeout(self.timeout)
            self.sock.connect(str(sock))
            verify_peer(self.sock, control)

    conn = Connection("localhost", timeout=120)
    try:
        conn.connect()
        conn.request(
            method, route, json.dumps(body), {"Content-Type": "application/json"}
        )
        resp = conn.getresponse()
        data = resp.read()
        if resp.status != 204:
            raise OSError(f"{route}: HTTP {resp.status}: {data!r}")
    finally:
        conn.close()


def merge(parent, delta, output, ranges):
    resize(output, parent.stat().st_size)
    with parent.open("rb") as old, delta.open("rb") as src, output.open("r+b") as dst:
        fcntl.ioctl(dst.fileno(), FICLONE, old.fileno())
        align = os.fstatvfs(dst.fileno()).f_frsize
        for offset, length in ranges:
            end = offset + length
            first = min(end, (offset + align - 1) // align * align)
            last = max(first, end // align * align)
            for begin, stop in [(offset, first), (last, end)]:
                if begin == stop:
                    continue
                buf = os.pread(src.fileno(), stop - begin, begin)
                if len(buf) != stop - begin or os.pwrite(
                    dst.fileno(), buf, begin
                ) != len(buf):
                    raise OSError("short sector edge copy")
            if last > first:
                fcntl.ioctl(
                    dst.fileno(),
                    FICLONERANGE,
                    struct.pack("=qQQQ", src.fileno(), first, last - first, first),
                )
        os.fsync(dst.fileno())


def data_ranges(path):
    with path.open("rb") as src:
        off = 0
        size = path.stat().st_size
        while off < size:
            try:
                start = os.lseek(src.fileno(), off, os.SEEK_DATA)
            except OSError as e:
                if e.errno == errno.ENXIO:
                    break
                raise
            off = min(size, os.lseek(src.fileno(), start, os.SEEK_HOLE))
            yield start, off - start


def changed_pages(previous, frozen, ranges):
    """Compare only allocated capture ranges, including explicit zero writes."""
    changes = []
    with previous.open("rb") as old, frozen.open("rb") as new:
        # Issue scattered local reads together. Limit the amount queued per
        # VM and leave the shared parent and untouched ranges alone.
        budget = 128 << 20
        with suppress(OSError):
            for start, length in ranges:
                size = min(budget, length)
                os.posix_fadvise(old.fileno(), start, size, os.POSIX_FADV_WILLNEED)
                budget -= size
                if not budget:
                    break
        for start, length in ranges:
            end = start + length
            for pos in range(start, end, 1 << 20):
                size = min(end - pos, 1 << 20)
                a = os.pread(old.fileno(), size, pos)
                b = os.pread(new.fileno(), size, pos)
                if min(len(a), len(b)) != size:
                    raise OSError("short local memory comparison")
                if a == b:
                    continue
                for i in range(0, size, 4096):
                    if a[i : i + 4096] == b[i : i + 4096]:
                        continue
                    count = min(size - i, 4096)
                    if changes and sum(changes[-1]) == pos + i:
                        changes[-1][1] += count
                    else:
                        changes.append([pos + i, count])
    return changes


def packed_ranges(changes):
    """Bridge small gaps only when reading from the complete frozen image."""
    budget = min(1 << 20, sum(length for _, length in changes) // 2)
    packed = []
    for start, length in changes:
        if packed:
            gap = start - sum(packed[-1])
            if 0 <= gap <= min(budget, 16384):
                packed[-1][1] += length + gap
                budget -= gap
                continue
        packed.append([start, length])
    return packed


def reference_stamp(path):
    info = path.lstat()
    if not stat.S_ISREG(info.st_mode) or info.st_nlink != 1:
        raise OSError("invalid local memory reference")
    return [info.st_dev, info.st_ino, info.st_size, info.st_ctime_ns]


def plan_memory(capture, target_dev, size, stamp, full_memory=False):
    """Best-effort local mirror. Never compare against a remote parent."""
    frozen = capture / "memory"
    # Only a known Full can supply zeros from holes. A Diff inherits them.
    ranges = [(0, size)] if full_memory else list(data_ranges(frozen))
    if frozen.stat().st_dev == target_dev:
        return frozen, ranges, None
    previous = capture.parent / "memory.ref"
    candidate = capture / "memory.ref"
    try:
        if ranges == [(0, size)]:
            # Seed the mirror by cloning the already synced local Full.
            base, changes = frozen, []
        elif (
            stamp is not None
            and reference_stamp(previous) == stamp
            and stamp[0] == frozen.stat().st_dev
            and stamp[2] == size
        ):
            base = previous
            changes = changed_pages(previous, frozen, ranges)
        else:
            return frozen, ranges, None
        candidate.unlink(missing_ok=True)
        # The same local XFS operation as the disk merge. Only this complete
        # image may supply bytes between dirty ranges, never sparse diff holes.
        merge(base, frozen, candidate, changes)
        if base == previous:
            return candidate, packed_ranges(changes), candidate
        return frozen, ranges, candidate
    except OSError:
        # A cache miss or allocation failure must not consume the capture.
        with suppress(OSError):
            candidate.unlink(missing_ok=True)
        return frozen, ranges, None


def clone_range(src, dst, start, target, length):
    while length:
        n = os.copy_file_range(
            src.fileno(), dst.fileno(), min(length, 256 << 20), start, target
        )
        if not n:
            raise OSError("short parent or delta pack")
        start += n
        target += n
        length -= n


def upload_full(src, dst, size):
    """Preserve holes in a complete local capture on a new destination."""
    if os.fstat(src.fileno()).st_size != size:
        raise OSError("incorrect frozen file size")
    for start, length in data_ranges(Path(src.name)):
        src.seek(start)
        dst.seek(start)
        while length:
            data = src.read(min(length, 1 << 20))
            if not data or dst.write(data) != len(data):
                raise OSError("short full copy")
            length -= len(data)
    dst.truncate(size)


def compose(parent, delta, path, ranges, size):
    if member_size(parent) != size:
        raise RuntimeError(f"invalid {path.name} size relative to parent")
    ranges = list(ranges)
    # A local frozen file is already a suitable copy source. In particular
    # the first Full must not be packed, synced and copied again on XFS.
    full = len(ranges) == 1 and tuple(ranges[0]) == (0, size)
    local = delta.stat().st_dev == path.parent.stat().st_dev
    if full or local:
        with delta.open("rb") as src, path.open("xb") as dst:
            if not full:
                with parent.open("rb") as old:
                    clone_range(old, dst, 0, 0, size)
            if local:
                for off, length in ranges:
                    if off + length > size:
                        raise ValueError("range outside parent")
                    clone_range(src, dst, off, off, length)
            else:
                # A complete overwrite needs only one sequential upload.
                upload_full(src, dst, size)
                dst.flush()
                if os.fstat(dst.fileno()).st_size != size:
                    raise OSError("short frozen range")
            os.fsync(dst.fileno())
        return
    pack_path = path.with_suffix(".pack")
    with pack_path.open("x+b") as pack, delta.open("rb") as src:
        for off, length in ranges:
            if off + length > size:
                raise ValueError("range outside parent")
            src.seek(off)
            remaining = length
            while remaining:
                data = src.read(min(remaining, 1 << 20))
                if not data:
                    raise OSError("short frozen range")
                pack.write(data)
                remaining -= len(data)
        pack.flush()
        os.fsync(pack.fileno())
        with parent.open("rb") as old, path.open("xb") as dst:
            clone_range(old, dst, 0, 0, size)
            pos = 0
            for off, length in ranges:
                clone_range(pack, dst, pos, off, length)
                pos += length
            os.fsync(dst.fileno())
    pack_path.unlink()


def sync_dir(path):
    fd = os.open(path, os.O_DIRECTORY)
    try:
        os.fsync(fd)
    finally:
        os.close(fd)


def read_receipt(target):
    manifest = target / "manifest.json"
    try:
        if not stat.S_ISDIR(target.lstat().st_mode) or not stat.S_ISREG(
            manifest.lstat().st_mode
        ):
            raise ValueError("expected a directory with a regular manifest")
        published = json.loads(manifest.read_text())
        if not isinstance(published, dict):
            raise TypeError("expected a receipt object")
        return published
    except (OSError, TypeError, ValueError) as e:
        raise RuntimeError(f"cannot validate published manifest {manifest}: {e}") from e


def verify_publication(target, receipt, sizes):
    # A retry after rename no longer requires the old parent.
    if read_receipt(target) != receipt:
        raise FileExistsError("published generation conflicts with pending capture")
    for name, expected in sizes.items():
        try:
            actual = member_size(target / name)
        except (OSError, RuntimeError) as e:
            raise RuntimeError(f"cannot validate published member {name}: {e}") from e
        if actual != expected:
            raise RuntimeError(f"invalid published member {name}")


def publish(
    parent,
    delta,
    capture,
    target,
    ranges,
    receipt,
    parent_id=None,
    stamp=None,
    full_memory=False,
):
    import tempfile

    sizes = {
        "overlay.ext4": member_size(delta),
        "memory": member_size(capture / "memory"),
        "vmstate": member_size(capture / "vmstate"),
    }
    if target.exists():
        verify_publication(target, receipt, sizes)
        # A previous attempt may have renamed the complete generation but
        # failed to persist its directory entry. Retry before advancing state.
        sync_dir(target.parent)
        return
    # G0 is supplied and retained by the caller. Later parents are our own
    # publications. A reused directory name must not splice two VMs together.
    if receipt["generation"] > 1:
        previous = read_receipt(parent)
        if (
            not parent_id
            or previous.get("id") != parent_id
            or previous.get("generation") != receipt["generation"] - 1
        ):
            raise RuntimeError("checkpoint parent identity changed")
    # Both source files for copy_file_range must be on the publisher mount.
    tmp = Path(tempfile.mkdtemp(prefix=".sealed-", dir=target.parent))
    try:
        disk = "overlay.ext4"
        compose(parent / disk, delta, tmp / disk, ranges, sizes[disk])
        source, memory_ranges, candidate = plan_memory(
            capture, tmp.stat().st_dev, sizes["memory"], stamp, full_memory
        )
        compose(
            parent / "memory",
            source,
            tmp / "memory",
            memory_ranges,
            sizes["memory"],
        )
        with (
            (capture / "vmstate").open("rb") as src,
            (tmp / "vmstate").open("xb") as out,
        ):
            shutil.copyfileobj(src, out)
            out.flush()
            os.fsync(out.fileno())
        with (tmp / "manifest.json").open("x") as f:
            json.dump(receipt, f)
            f.flush()
            os.fsync(f.fileno())
        sync_dir(tmp)
        tmp.rename(target)
        sync_dir(target.parent)
        return candidate
    finally:
        if tmp.exists():
            shutil.rmtree(tmp)


def rollback_preparation(work, state):
    # Never remove unexpected files, follow a staging symlink or roll back
    # a request that might have consumed RAM dirty bits.
    capture = work / f"capture-{state['pending']['generation']}"
    try:
        capture.rmdir()
    except FileNotFoundError:
        pass
    del state["pending"]
    save_state(work, state)


def recover_preparation(work, words, state):
    pending = state.get("pending")
    if not pending or pending.get("phase") not in ("preparing", "snapshot"):
        return False
    g = pending["generation"]
    # The shared mapping survives coordinator exit. Even if the state rename
    # succeeded but its directory sync failed, PUT cannot precede this store.
    if g != state["generation"] + 1 or words.get(0) != g or words.get(REQUESTED) == g:
        return False
    rollback_preparation(work, state)
    return True


def checkpoint(work, words, state, target, sock):
    import http.client
    import uuid

    recover_preparation(work, words, state)
    g = state["generation"] + 1
    if (
        "pending" in state
        or g >= 2**32 - 1
        or (words.get(0), words.get(4), words.get(8), words.get(12)) != (g, g - 1, 0, 1)
        or words.get(SYNC_PROTOCOL) != 1
        or (words.get(SUBMITTED), words.get(VERIFIED)) != (g - 1, g - 1)
    ):
        raise RuntimeError(
            "checkpoint generation is busy or invalid, or drive unclaimed"
        )
    if target.exists():
        raise FileExistsError(target)
    capture = work / f"capture-{g}"
    # Reconcile only an empty orphan left before the journal rename.
    if capture.exists():
        capture.rmdir()
    capture.mkdir()
    state["pending"] = {
        "generation": g,
        "target": str(target),
        "id": str(uuid.uuid4()),
        "phase": "preparing",
    }
    save_state(work, state)
    sectors = words.sectors()
    resize(work / UPPERS[g % 3], sectors * SECTOR)
    bank = HEADER + (g % 2) * sectors
    words.table[bank : bank + sectors] = bytes(sectors)
    control = (work / "epochs").stat()
    words.set(ACK, 0)
    try:
        api(sock, control, "PATCH", "/vm", {"state": "Paused"})
        if words.get(ACK) != g:
            raise RuntimeError("paused VMM did not acknowledge this workspace")
        state["pending"]["phase"] = "snapshot"
        save_state(work, state)
    except (OSError, http.client.HTTPException, RuntimeError):
        rollback_preparation(work, state)
        raise

    words.set(ACK, 0)
    words.set(REQUESTED, g)
    api(
        sock,
        control,
        "PUT",
        "/snapshot/create",
        {
            "snapshot_type": "Diff",
            "deferred_sync": True,
            "snapshot_path": str(capture / "vmstate"),
            "mem_file_path": str(capture / "memory"),
        },
    )
    if words.get(8) or words.get(ACK) != g or words.get(SUBMITTED) != g:
        raise RuntimeError(
            "sealed snapshot failed or unacknowledged; VM remains paused"
        )
    words.set(0, g + 1)
    api(sock, control, "PATCH", "/vm", {"state": "Resumed"})


def verify_writers(work, words, g):
    # Both callers enter finish after resume, or while deliberately paused.
    # A matching receipt survives VMM exit. Never infer success from the cut,
    # the merged watermark, or a fresh fd opened after a writeback error.
    if not 0 < g < SYNC_FAILED or words.get(SUBMITTED) != g:
        raise RuntimeError("missing sealed snapshot writer handoff")
    if words.get(VERIFIED) == g:
        return
    words.set(SYNC_REQUEST, g)
    deadline = time.monotonic() + 120
    with (work / "epochs").open("rb") as control:
        while True:
            result = words.get(VERIFIED)
            if result == g:
                return
            if result == SYNC_FAILED:
                raise OSError(errno.EIO, "sealed snapshot writer sync failed")
            if result != g - 1:
                raise RuntimeError("invalid sealed snapshot writer generation")
            if time.monotonic() >= deadline:
                raise TimeoutError("sealed snapshot writer sync still pending")
            try:
                fcntl.flock(control, fcntl.LOCK_SH | fcntl.LOCK_NB)
            except BlockingIOError:
                time.sleep(0.001)
            else:
                # The VMM released its exclusive lock. Recheck in case it
                # recorded a result between our first read and flock.
                if words.get(VERIFIED) == result:
                    raise RuntimeError("VMM exited before snapshot writer sync")


def finish(work, words, state):
    import concurrent.futures

    if recover_preparation(work, words, state):
        raise RuntimeError("no snapshot requested; retry capture")
    if "pending" not in state:
        raise RuntimeError("no pending capture to finish")
    pending = state["pending"]
    g = pending["generation"]
    if (
        g != state["generation"] + 1
        or words.get(0) != g + 1
        or words.get(4) not in (g - 1, g)
    ):
        raise RuntimeError("pending generation does not match the live drive")
    verify_writers(work, words, g)
    sectors = words.sectors()
    delta = work / UPPERS[(g - 1) % 3]
    if member_size(delta) != sectors * SECTOR:
        raise RuntimeError("invalid sealed disk size")
    start = HEADER + ((g - 1) % 2) * sectors
    marks = words.table[start : start + sectors]
    ranges = [
        (m.start() * SECTOR, (m.end() - m.start()) * SECTOR)
        for m in re.finditer(b"\x01+", marks)
    ]
    target = Path(pending["target"])
    capture = work / f"capture-{g}"
    with concurrent.futures.ThreadPoolExecutor(1) as worker:
        sent = worker.submit(
            publish,
            Path(state["parent"]),
            delta,
            capture,
            target,
            ranges,
            {
                "generation": g,
                "id": pending["id"],
                "parent": Path(state["parent"]).name,
            },
            state.get("parent_id"),
            state.get("memory_ref"),
            pending.get("full_memory", False),
        )
        # The cut sealed g before any error in g + 1. A failed live drive
        # no longer needs a new local view. Never advance its merge watermark
        # unless we actually installed that view.
        if words.get(4) != g and not words.get(8):
            merge(work / MERGED[(g - 1) % 2], delta, work / MERGED[g % 2], ranges)
            words.set(4, g)
        candidate = sent.result()
    committed = {"generation": g, "parent": str(target), "parent_id": pending["id"]}
    # The stamp and the published parent advance in the same state rename.
    # After a crash a mismatched or missing cache is always a safe miss.
    reference = work / "memory.ref"
    if candidate is not None:
        with suppress(OSError):
            candidate.replace(reference)
            committed["memory_ref"] = reference_stamp(reference)
    if "memory_ref" not in committed:
        # Also remove an orphan installed before an interrupted state rename.
        with suppress(OSError):
            reference.unlink(missing_ok=True)
    try:
        save_state(work, committed)
    except OSError as error:
        if json.loads((work / "state.json").read_text()) == committed:
            raise RuntimeError(
                f"generation {g} installed but workspace directory sync failed"
            ) from error
        raise
    try:
        shutil.rmtree(capture)
    except OSError as error:
        raise RuntimeError(
            f"generation {g} committed; cleanup failed for {capture}"
        ) from error


def main():
    import argparse

    parser = argparse.ArgumentParser(description=__doc__)
    subs = parser.add_subparsers(dest="action", required=True)
    create = subs.add_parser("init")
    create.add_argument("workspace", type=Path)
    create.add_argument("readonly_disk", type=Path)
    create.add_argument("published_parent", type=Path)
    cut = subs.add_parser("capture")
    cut.add_argument("workspace", type=Path)
    cut.add_argument("socket", type=Path)
    cut.add_argument("target", type=Path)
    retry = subs.add_parser("finish")
    retry.add_argument("workspace", type=Path)
    args = parser.parse_args()
    work = args.workspace.resolve()
    if args.action == "init":
        init(work, args.readonly_disk, args.published_parent)
        return
    with (work / "lock").open("a+b") as lock, (work / "epochs").open("r+b") as fd:
        fcntl.flock(lock, fcntl.LOCK_EX | fcntl.LOCK_NB)
        with mmap.mmap(fd.fileno(), 0) as table:
            words = Words(table)
            state = json.loads((work / "state.json").read_text())
            if args.action == "capture":
                checkpoint(work, words, state, args.target.resolve(), args.socket)
            finish(work, words, state)


if __name__ == "__main__":
    main()
