# SPDX-License-Identifier: Apache-2.0
"""Run with python3 -m unittest discover -s tools/sealed-block."""

import errno
import fcntl
import json
import os
import tempfile
import threading
import time
import unittest
from http.server import BaseHTTPRequestHandler
from pathlib import Path
from socketserver import UnixStreamServer
from unittest.mock import patch

import checkpoint as cp


class CaptureTest(unittest.TestCase):
    def setUp(self):
        tmp = tempfile.TemporaryDirectory()
        self.addCleanup(tmp.cleanup)
        self.root = Path(tmp.name)
        self.parent = self.root / "G0"
        self.parent.mkdir()
        self.original = b"a" * 8192
        for name in ("overlay.ext4", "memory"):
            (self.parent / name).write_bytes(self.original)
        (self.parent / "vmstate").write_bytes(b"state-0")
        self.work = self.root / "B"
        self.init_workspace(self.work)

    def init_workspace(self, work):
        # Keep protocol tests runnable on CI filesystems without reflinks.
        # Real FICLONE and FICLONERANGE are exercised by the merge test.
        with patch.object(fcntl, "ioctl") as clone:
            cp.init(work, self.parent / "overlay.ext4", self.parent)
            clone.assert_called_once()

    def test_local_composition_and_complete_overwrite(self):
        parent = self.parent / "memory"
        delta = self.root / "capture"
        delta.write_bytes(b"b" * 4096 + bytes(4096))
        with patch.object(cp, "clone_range", wraps=cp.clone_range) as clone:
            cp.compose(parent, delta, self.root / "full", [(0, 8192)], 8192)
            clone.assert_called_once()
        self.assertEqual((self.root / "full").read_bytes(), delta.read_bytes())
        cp.compose(parent, delta, self.root / "diff", [(4096, 4096)], 8192)
        self.assertEqual((self.root / "diff").read_bytes(), b"a" * 4096 + bytes(4096))
        self.assertEqual(parent.read_bytes(), self.original)

    def test_memory_diff_compares_bytes_and_preserves_zero_writes(self):
        old, new = self.parent / "memory", self.work / "memory"
        old.write_bytes(b"a" * 16384)
        new.write_bytes(b"a" * 4096 + bytes(8192) + b"x" * 4096)
        # Offset 4096 is a hole. Offset 8192 is an explicit zero write.
        ranges = [(0, 4096), (8192, 8192)]
        with patch.object(os, "posix_fadvise", side_effect=OSError) as hint:
            self.assertEqual(cp.changed_pages(old, new, ranges), [[8192, 8192]])
            hint.assert_called_once()
        new.write_bytes(b"short")
        with self.assertRaisesRegex(OSError, "short local"):
            cp.changed_pages(old, new, ranges)

    def test_memory_packing_bounds(self):
        self.assertEqual(cp.packed_ranges([]), [])
        changes = [(0, 4096), (8192, 4096), (16384, 4096)]
        self.assertEqual(cp.packed_ranges(changes), [[0, 12288], [16384, 4096]])
        changes = [(i * 32768, 16384) for i in range(300)]
        packed = cp.packed_ranges(changes)
        self.assertEqual(sum(n for _, n in packed), 300 * 16384 + (1 << 20))

    def test_full_holes_supply_zeros_only_for_a_known_full(self):
        capture = self.work / "capture-1"
        capture.mkdir()
        frozen = capture / "memory"
        published = self.root / "published"
        size = 4 << 20
        with frozen.open("xb") as out:
            out.seek(1 << 20)
            out.write(b"x" * 4096)
            out.truncate(size)
        with frozen.open("rb") as src, published.open("xb") as dst:
            cp.upload_full(src, dst, size)
        self.assertEqual(published.read_bytes(), frozen.read_bytes())
        dev = frozen.stat().st_dev
        ranges = list(cp.data_ranges(frozen))
        self.assertEqual(cp.plan_memory(capture, dev, size, None)[1], ranges)
        full_ranges = cp.plan_memory(capture, dev, size, None, full_memory=True)[1]
        self.assertEqual(full_ranges, [(0, size)])
        parent = self.root / "nonzero"
        parent.write_bytes(b"a" * size)
        cp.compose(parent, frozen, self.root / "full", full_ranges, size)
        cp.compose(parent, frozen, self.root / "diff", ranges, size)
        self.assertEqual((self.root / "full").read_bytes(), frozen.read_bytes())
        expected = bytearray(parent.read_bytes())
        for start, length in ranges:
            expected[start : start + length] = frozen.read_bytes()[
                start : start + length
            ]
        self.assertEqual((self.root / "diff").read_bytes(), expected)
        with (
            frozen.open("rb") as src,
            (self.root / "bad").open("xb") as dst,
            self.assertRaises(OSError),
        ):
            cp.upload_full(src, dst, size - 1)

    def test_memory_mirror_is_optional_and_generation_bound(self):
        capture = self.work / "capture-2"
        capture.mkdir()
        old, frozen = self.work / "memory.ref", capture / "memory"
        old.write_bytes(b"a" * 16384)
        frozen.write_bytes(b"x" * 4096 + bytes(8192) + b"a" * 4096)
        ranges = [(0, 4096), (8192, 8192)]
        original = (frozen, ranges, None)
        stamp = cp.reference_stamp(old)
        # Model a separate destination mount without requiring FUSE in CI.
        with (
            patch.object(cp, "data_ranges", return_value=ranges),
            patch.object(
                cp, "merge", side_effect=OSError(errno.ENOSPC, "full")
            ) as merge,
        ):
            self.assertEqual(cp.plan_memory(capture, stamp[0], 16384, stamp), original)
            self.assertEqual(cp.plan_memory(capture, -1, 16384, None), original)
            self.assertEqual(
                cp.plan_memory(capture, -1, 16384, stamp[:-1] + [0]), original
            )
            merge.assert_not_called()
            self.assertEqual(cp.plan_memory(capture, -1, 16384, stamp), original)
            merge.assert_called_once()
            old.unlink()
            self.assertEqual(cp.plan_memory(capture, -1, 16384, stamp), original)

    def test_memory_mirror_fills_gaps_from_frozen_parent_only(self):
        capture = self.work / "capture-2"
        capture.mkdir()
        old, frozen = self.work / "memory.ref", capture / "memory"
        old.write_bytes(b"a" * 16384)
        frozen.write_bytes(b"x" * 4096 + bytes(8192) + b"a" * 4096)
        ranges = [(0, 4096), (8192, 8192)]
        with old.open("rb") as src, (self.root / "probe").open("xb") as dst:
            try:
                fcntl.ioctl(dst.fileno(), cp.FICLONE, src.fileno())
            except OSError as error:
                if error.errno == errno.EOPNOTSUPP:
                    self.skipTest("FICLONE unsupported on test filesystem")
                raise
        with patch.object(cp, "data_ranges", return_value=ranges):
            src, packed, candidate = cp.plan_memory(
                capture, -1, 16384, cp.reference_stamp(old)
            )
        self.assertIsNotNone(candidate)
        self.assertEqual(src, candidate)
        self.assertEqual(packed, [[0, 12288]])
        self.assertEqual(
            src.read_bytes(), b"x" * 4096 + b"a" * 4096 + bytes(4096) + b"a" * 4096
        )
        self.assertEqual(old.read_bytes(), b"a" * 16384)

    def test_init_failure_does_not_leave_a_claimable_workspace(self):
        path = self.root / "new"
        for module, method in ((cp.ctypes, "CDLL"), (fcntl, "ioctl")):
            with (
                self.subTest(method=method),
                patch.object(module, method, side_effect=OSError("unavailable")),
                self.assertRaisesRegex(OSError, "unavailable"),
            ):
                cp.init(path, self.parent / "overlay.ext4", self.parent)
            self.assertFalse(path.exists())
        self.init_workspace(path)
        with self.assertRaises(FileExistsError):
            cp.init(path, self.parent / "overlay.ext4", self.parent)
        self.assertTrue((path / "state.json").is_file())

    def test_publish_retries_failed_parent_sync(self):
        target = self.root / "G1"
        receipt = {"generation": 1, "id": "pending", "parent": "G0"}
        args = (self.parent, self.work / cp.UPPERS[0], self.parent, target, [], receipt)
        with (
            patch.object(cp, "sync_dir", side_effect=[None, OSError("parent")]),
            self.assertRaisesRegex(OSError, "parent"),
        ):
            cp.publish(*args)
        inode = target.stat().st_ino
        with (
            patch.object(cp, "sync_dir", side_effect=OSError("still pending")),
            self.assertRaisesRegex(OSError, "still pending"),
        ):
            cp.publish(*args)
        with patch.object(cp, "sync_dir", wraps=cp.sync_dir) as sync:
            cp.publish(*args)
            sync.assert_called_once_with(target.parent)
        self.assertEqual(target.stat().st_ino, inode)
        with self.assertRaises(FileExistsError):
            cp.publish(*args[:-1], dict(receipt, id="different"))

    def test_publish_retry_after_local_merge_failure(self):
        words, target = self.pending(False)
        words.set(cp.VERIFIED, 1)
        words.table[4097] = 1  # Mark an explicit zero overwrite.
        capture = self.work / "capture-1"
        cp.resize(capture / "memory", 8192)
        with (capture / "memory").open("r+b") as f:
            f.write(b"x" * 4096)
        with (
            patch.object(cp, "merge", side_effect=OSError("injected")),
            self.assertRaisesRegex(OSError, "injected"),
        ):
            cp.finish(self.work, words, self.state())
        self.assertEqual(words.get(4), 0)
        self.assertTrue(capture.is_dir())
        self.assertEqual(
            (target / "overlay.ext4").read_bytes(),
            self.original[:512] + bytes(512) + self.original[1024:],
        )
        self.assertEqual(
            (target / "memory").read_bytes(), b"x" * 4096 + self.original[4096:]
        )
        self.assertEqual((target / "vmstate").read_bytes(), b"snapshot")
        inode = target.stat().st_ino
        # Retry after a failed merge cannot rely on the old parent name.
        self.parent.rename(self.root / "retired")
        with patch.object(cp, "merge") as merge:
            cp.finish(self.work, words, self.state())
            merge.assert_called_once()
        self.assertEqual(words.get(4), 1)
        self.assertEqual(target.stat().st_ino, inode)
        self.assertFalse(capture.exists())
        self.assert_committed(target)

    def test_retry_after_reference_install_before_state_commit(self):
        words, target = self.pending(False)
        words.set(cp.VERIFIED, 1)
        capture = self.work / "capture-1"
        memory, candidate = capture / "memory", capture / "memory.ref"
        candidate.write_bytes(memory.read_bytes())
        with (
            patch.object(
                cp, "plan_memory", return_value=(memory, [(0, 8192)], candidate)
            ),
            patch.object(cp, "merge"),
            patch.object(cp, "save_state", side_effect=OSError(errno.ENOSPC, "full")),
            self.assertRaises(OSError),
        ):
            cp.finish(self.work, words, self.state())
        self.assertTrue((self.work / "memory.ref").exists())
        self.assertTrue(memory.exists())
        self.assertNotIn("memory_ref", self.state())
        cp.finish(self.work, words, self.state())
        self.assertFalse((self.work / "memory.ref").exists())
        self.assert_committed(target)

    def test_first_publish_rejects_incomplete_capture(self):
        words, target = self.pending(False)
        words.set(cp.VERIFIED, 1)
        pending = self.state()
        capture = self.work / "capture-1"
        for path, length in (
            (capture / "memory", 4096),
            (capture / "memory", 12288),
            (capture / "vmstate", 0),
            (self.work / cp.UPPERS[0], 4096),
        ):
            with self.subTest(path=path, length=length), patch.object(cp, "merge"):
                original = path.read_bytes()
                cp.resize(path, length)
                with self.assertRaisesRegex(RuntimeError, "invalid"):
                    cp.finish(self.work, words, pending)
                self.assertFalse(target.exists())
                self.assertEqual(self.state(), pending)
                self.assertTrue(capture.is_dir())
                path.write_bytes(original)
        with patch.object(cp, "merge"):
            cp.finish(self.work, words, self.state())
        self.assertEqual((target / "memory").read_bytes(), b"x" * 8192)

    def test_second_capture_uses_local_geometry_and_checks_parent_identity(self):
        words = self.words()
        sock, _ = self.serve(words, iter([204] * 6))
        first, second = self.root / "G1", self.root / "G2"
        with patch.object(cp, "merge"):
            cp.checkpoint(self.work, words, self.state(), first, sock)
            cp.finish(self.work, words, self.state())
            # A VMM can still have a valid lower fd when the original name
            # goes away. The coordinator must not resolve that name again.
            self.parent.rename(self.root / "held")
            cp.checkpoint(self.work, words, self.state(), second, sock)
            manifest = first / "manifest.json"
            original = manifest.read_bytes()
            foreign = dict(json.loads(original), id="another-vm")
            manifest.write_text(json.dumps(foreign))
            with self.assertRaisesRegex(RuntimeError, "parent"):
                cp.finish(self.work, words, self.state())
            self.assertFalse(second.exists())
            self.assertIn("pending", self.state())
            manifest.write_bytes(original)
            cp.finish(self.work, words, self.state())
        self.assertEqual((second / "overlay.ext4").read_bytes(), self.original)
        self.assert_committed(second, 2)

    def test_stale_pending_generation_cannot_advance_the_parent(self):
        words, target = self.pending(False)
        words.set(cp.VERIFIED, 1)
        state = self.state()
        state["generation"] = 1
        with self.assertRaisesRegex(RuntimeError, "does not match"):
            cp.finish(self.work, words, state)
        self.assertFalse(target.exists())
        self.assertEqual(words.get(4), 0)

    def test_finish_rejects_incomplete_publication_with_matching_receipt(self):
        words, target = self.pending(False)
        words.set(cp.VERIFIED, 1)
        capture = self.work / "capture-1"
        pending = self.state()
        # The rename completed but the caller never saw a durable commit.
        with (
            patch.object(cp, "merge"),
            patch.object(cp, "sync_dir", side_effect=[None, OSError("parent sync")]),
            self.assertRaisesRegex(OSError, "parent sync"),
        ):
            cp.finish(self.work, words, pending)
        for name in ("memory", "vmstate", "overlay.ext4"):
            member = target / name
            original = self.root / "saved"
            member.rename(original)
            for damage in ("missing", "truncated", "symlink"):
                if damage == "truncated":
                    member.write_bytes(b"x")
                elif damage == "symlink":
                    member.symlink_to(original)
                with self.assertRaisesRegex(
                    RuntimeError, f"published member {name}", msg=damage
                ):
                    cp.finish(self.work, words, self.state())
                self.assertEqual(self.state(), pending)
                self.assertTrue(capture.is_dir())
                member.unlink(missing_ok=True)
            original.rename(member)
        cp.finish(self.work, words, self.state())
        self.assertEqual(self.state()["parent"], str(target))
        self.assertFalse(capture.exists())

    def test_publish_retry_rejects_linked_receipt_or_directory(self):
        target = self.root / "G1"
        receipt = {"generation": 1, "id": "pending", "parent": "G0"}
        args = (self.parent, self.work / cp.UPPERS[0], self.parent, target, [], receipt)
        cp.publish(*args)
        for path in (target / "manifest.json", target):
            saved = self.root / "saved"
            path.rename(saved)
            path.symlink_to(saved)
            with self.assertRaisesRegex(
                RuntimeError, "cannot validate published manifest"
            ):
                cp.publish(*args)
            path.unlink()
            saved.rename(path)

    def state(self):
        return json.loads((self.work / "state.json").read_text())

    def assert_committed(self, target, generation=1):
        manifest = json.loads((target / "manifest.json").read_text())
        self.assertEqual(
            self.state(),
            {
                "generation": generation,
                "parent": str(target),
                "parent_id": manifest["id"],
            },
        )

    def words(self):
        with (self.work / "epochs").open("r+b") as f:
            table = cp.mmap.mmap(f.fileno(), 0)
        self.addCleanup(table.close)
        return cp.Words(table)

    def serve(
        self, words, responses, *, acknowledge=True, verify=True, fail_write=None
    ):
        words.set(12, 1)
        calls = []

        class Handler(BaseHTTPRequestHandler):
            def log_message(self, *args):
                pass

            def handle_api(self):
                body = json.loads(self.rfile.read(int(self.headers["Content-Length"])))
                calls.append((self.command, self.path, body, words.get(0)))
                status = next(responses)
                if status == 204 and acknowledge:
                    words.set(cp.ACK, words.get(0))
                if self.path == "/snapshot/create" and status == 204:
                    for name, data in [
                        ("snapshot_path", b"snapshot"),
                        ("mem_file_path", b"x" * 8192),
                    ]:
                        with Path(body[name]).open("wb") as writer:
                            writer.write(data)
                            writer.flush()
                            # An immediate write error still fails the PUT.
                            if name == fail_write:
                                status = 500
                                break
                    else:
                        words.set(cp.SUBMITTED, words.get(0))
                if verify and body.get("state") == "Resumed":
                    words.set(cp.VERIFIED, words.get(cp.SUBMITTED))
                self.send_response(status)
                self.end_headers()

            do_PATCH = do_PUT = handle_api

        sock = self.root / "api"
        server = UnixStreamServer(str(sock), Handler)
        self.addCleanup(server.server_close)
        thread = threading.Thread(target=server.serve_forever, args=(0.01,))
        thread.start()
        self.addCleanup(thread.join)
        self.addCleanup(server.shutdown)
        return sock, calls

    def test_preallocated_header(self):
        table = (self.work / "epochs").stat()
        self.assertEqual(table.st_size, 4096 + 2 * (8192 // cp.SECTOR))
        self.assertGreaterEqual(table.st_blocks * 512, table.st_size)
        words = self.words()
        self.assertEqual([words.get(i) for i in (0, 4, 8, 12)], [1, 0, 0, 0])
        self.assertEqual([words.get(i) for i in (24, 28, 32, 36)], [0, 0, 0, 1])

    def test_preallocation_required(self):
        for err, exc in [(errno.EOPNOTSUPP, RuntimeError), (errno.ENOSPC, OSError)]:
            path = self.root / str(err)
            with (
                patch.object(
                    os, "posix_fallocate", side_effect=OSError(err, os.strerror(err))
                ),
                self.assertRaises(exc),
            ):
                cp.init(path, self.parent / "overlay.ext4", self.parent)
            self.assertFalse((path / "state.json").exists())

    def test_checkpoint_retries_connection_and_pause_errors(self):
        words = self.words()
        target = self.root / "G1"
        state = self.state()
        sock, calls = self.serve(words, iter([500, 204, 204, 204]))
        for path in [self.root / "missing", sock]:
            with self.assertRaises(OSError):
                cp.checkpoint(self.work, words, state, target, path)
            self.assertNotIn("pending", state)
            self.assertEqual(state, self.state())
            self.assertFalse((self.work / "capture-1").exists())
            self.assertEqual(words.get(0), 1)

        cp.checkpoint(self.work, words, state, target, sock)
        self.assertEqual(state, self.state())
        self.assertEqual(state["pending"]["generation"], 1)
        self.assertEqual(calls[0], ("PATCH", "/vm", {"state": "Paused"}, 1))
        self.assertEqual(calls[1], calls[0])
        self.assertEqual(calls[2][:2], ("PUT", "/snapshot/create"))
        self.assertEqual(calls[2][2]["snapshot_type"], "Diff")
        self.assertIs(calls[2][2]["deferred_sync"], True)
        self.assertEqual(calls[2][3], 1)
        self.assertEqual(calls[3], ("PATCH", "/vm", {"state": "Resumed"}, 2))

    def test_invalid_writer_header_rejected_before_pause(self):
        words = self.words()
        words.set(12, 1)
        for offset, value in [
            (cp.SYNC_PROTOCOL, 0),
            (cp.SUBMITTED, 1),
            (cp.VERIFIED, 1),
        ]:
            with self.subTest(offset=offset), patch.object(cp, "api") as api:
                previous = words.get(offset)
                words.set(offset, value)
                with self.assertRaisesRegex(RuntimeError, "invalid"):
                    cp.checkpoint(
                        self.work, words, self.state(), self.root / "G1", None
                    )
                api.assert_not_called()
                self.assertNotIn("pending", self.state())
                words.set(offset, previous)

    def test_unclaimed_workspace_untouched(self):
        words = self.words()
        upper = self.work / cp.UPPERS[1]
        upper.write_bytes(self.original)
        words.table[4112] = 1
        with (
            patch.object(cp, "api") as api,
            self.assertRaisesRegex(RuntimeError, "unclaimed"),
        ):
            cp.checkpoint(self.work, words, self.state(), self.root / "G1", None)
        api.assert_not_called()
        self.assertEqual(upper.read_bytes(), self.original)
        self.assertEqual(words.table[4112], 1)

    def test_swapped_claimed_workspaces(self):
        other = self.root / "other"
        self.init_workspace(other)
        words = self.words()
        words.set(12, 1)
        with (
            (other / "epochs").open("r+b") as file,
            cp.mmap.mmap(file.fileno(), 0) as table,
        ):
            peer = cp.Words(table)
            sock, calls = self.serve(peer, iter([204]))
            with self.assertRaisesRegex(RuntimeError, "paused VMM"):
                cp.checkpoint(self.work, words, self.state(), self.root / "G1", sock)
            self.assertEqual(len(calls), 1)
            self.assertEqual((words.get(0), peer.get(0)), (1, 1))
            self.assertNotIn("pending", self.state())

    def test_peer_must_map_control_inode(self):
        words = self.words()
        sock, calls = self.serve(words, iter([]))
        with self.assertRaisesRegex(RuntimeError, "API peer"):
            cp.api(
                sock, (self.work / "lower").stat(), "PATCH", "/vm", {"state": "Paused"}
            )
        self.assertEqual(calls, [])

    def test_stale_claim_and_ack(self):
        words = self.words()
        words.set(cp.ACK, 1)
        sock, _ = self.serve(words, iter([204]), acknowledge=False)
        with self.assertRaisesRegex(RuntimeError, "paused VMM"):
            cp.checkpoint(self.work, words, self.state(), self.root / "G1", sock)
        self.assertEqual(words.get(0), 1)

    def test_snapshot_needs_fresh_ack(self):
        words = self.words()
        words.set(12, 1)

        def pause_only(sock, control, method, route, body):
            if route == "/vm":
                words.set(cp.ACK, 1)

        with (
            patch.object(cp, "api", pause_only),
            self.assertRaisesRegex(RuntimeError, "unacknowledged"),
        ):
            cp.checkpoint(self.work, words, self.state(), self.root / "G1", None)
        self.assertEqual(words.get(0), 1)
        with self.assertRaisesRegex(RuntimeError, "does not match"):
            cp.finish(self.work, words, self.state())

    def check_writeback_failure(self, writer):
        words = self.words()
        sock, calls = self.serve(words, iter([204, 204]), fail_write=writer)
        target = self.root / "G1"
        with self.assertRaisesRegex(OSError, "HTTP 500"):
            cp.checkpoint(self.work, words, self.state(), target, sock)
        with self.assertRaisesRegex(RuntimeError, "does not match"):
            cp.finish(self.work, words, self.state())
        with self.assertRaisesRegex(RuntimeError, "busy"):
            cp.checkpoint(self.work, words, self.state(), target, sock)
        self.assertEqual(len(calls), 2)
        self.assertEqual(words.get(0), 1)
        self.assertEqual(self.state()["parent"], str(self.parent))
        self.assertFalse(target.exists())

    def test_vmstate_writeback_error(self):
        self.check_writeback_failure("snapshot_path")

    def test_memory_writeback_error(self):
        self.check_writeback_failure("mem_file_path")

    def pending(self, resume=True):
        words = self.words()
        target = self.root / "G1"
        if resume:
            sock, calls = self.serve(words, iter([204] * 3), verify=False)
            cp.checkpoint(self.work, words, self.state(), target, sock)
            self.assertEqual(calls[-1][2], {"state": "Resumed"})
        else:
            # sandboxd cuts the epoch itself and omits phase and resume.
            capture = self.work / "capture-1"
            capture.mkdir()
            (capture / "vmstate").write_bytes(b"snapshot")
            (capture / "memory").write_bytes(b"x" * 8192)
            state = self.state()
            state["pending"] = {"generation": 1, "id": "cut", "target": str(target)}
            cp.save_state(self.work, state)
            words.set(cp.SUBMITTED, 1)
            words.set(0, 2)
        self.assertEqual(words.get(cp.SYNC_REQUEST), 0)
        return words, target

    def check_wait(self, resume):
        words, target = self.pending(resume)
        with (self.work / "epochs").open("rb") as lease:
            fcntl.flock(lease, fcntl.LOCK_EX)

            def complete(_):
                self.assertEqual(words.get(cp.SYNC_REQUEST), 1)
                self.assertFalse(target.exists())
                self.assertEqual(words.get(4), 0)
                words.set(cp.VERIFIED, 1)

            with (
                patch.object(time, "sleep", side_effect=complete) as sleep,
                patch.object(cp, "merge"),
            ):
                cp.finish(self.work, words, self.state())
                sleep.assert_called_once()
        self.assertEqual(self.state()["parent"], str(target))

    def test_finish_waits_after_resume(self):
        self.check_wait(True)

    def test_finish_waits_while_paused(self):
        self.check_wait(False)

    def test_vmm_crash_before_sync(self):
        words, target = self.pending()
        for _ in range(2):
            with self.assertRaisesRegex(RuntimeError, "VMM exited"):
                cp.finish(self.work, words, self.state())
        self.assertFalse(target.exists())
        self.assertEqual((words.get(4), self.state()["generation"]), (0, 0))

    def test_invalid_writer_receipt(self):
        words, target = self.pending(False)
        for submitted, verified in [(0, 0), (0, 1), (1, 2)]:
            words.set(cp.SUBMITTED, submitted)
            words.set(cp.VERIFIED, verified)
            with self.assertRaisesRegex(RuntimeError, "writer"):
                cp.finish(self.work, words, self.state())
        self.assertFalse(target.exists())

    def test_verified_retry_after_timeout_and_exit(self):
        words, target = self.pending(False)
        with (self.work / "epochs").open("rb") as lease:
            fcntl.flock(lease, fcntl.LOCK_EX)
            with (
                patch.object(time, "monotonic", side_effect=[0, 121]),
                self.assertRaises(TimeoutError),
            ):
                cp.finish(self.work, words, self.state())
            self.assertFalse(target.exists())
            words.set(cp.VERIFIED, 1)
        with patch.object(cp, "merge"):
            cp.finish(self.work, words, self.state())
        self.assertTrue(target.exists())

    def test_writer_failure_prevents_publication_and_retry(self):
        words, target = self.pending()
        words.set(cp.VERIFIED, cp.SYNC_FAILED)
        with patch.object(cp, "publish") as publish, patch.object(cp, "merge") as merge:
            for _ in range(2):
                with self.assertRaises(OSError) as error:
                    cp.finish(self.work, words, self.state())
                self.assertEqual(error.exception.errno, errno.EIO)
            publish.assert_not_called()
            merge.assert_not_called()
        self.assertEqual(words.get(4), 0)
        self.assertEqual(self.state()["parent"], str(self.parent))
        self.assertFalse(target.exists())

    def check_preparation_failure(self, fail_at, error, reject_pause=False):
        words = self.words()
        responses = ([500] if reject_pause else [204] if fail_at > 2 else []) + [
            204
        ] * 3
        sock, calls = self.serve(words, iter(responses))
        target = self.root / "G1"
        sync = os.fsync
        count = 0

        def fail(fd):
            nonlocal count
            count += 1
            if count >= fail_at:
                raise OSError(error, os.strerror(error))
            sync(fd)

        with patch.object(os, "fsync", fail), self.assertRaises(OSError) as caught:
            cp.checkpoint(self.work, words, self.state(), target, sock)
        self.assertEqual(caught.exception.errno, error)
        self.assertTrue(all(call[1] == "/vm" for call in calls))
        self.assertEqual(words.get(0), 1)
        cp.checkpoint(self.work, words, self.state(), target, sock)
        self.assertEqual(words.get(0), 2)

    def test_state_new_enospc(self):
        self.check_preparation_failure(1, errno.ENOSPC)

    def test_directory_sync_eio(self):
        self.check_preparation_failure(2, errno.EIO)

    def test_pause_rollback_enospc(self):
        self.check_preparation_failure(3, errno.ENOSPC, reject_pause=True)

    def test_snapshot_transition_directory_eio(self):
        self.check_preparation_failure(4, errno.EIO)

    def test_preserve_nonempty_orphan(self):
        words = self.words()
        words.set(12, 1)
        capture = self.work / "capture-1"
        capture.mkdir()
        (capture / "memory").write_bytes(b"unknown")
        with self.assertRaises(OSError):
            cp.checkpoint(self.work, words, self.state(), self.root / "G1", None)
        self.assertEqual((capture / "memory").read_bytes(), b"unknown")

    def test_committed_cleanup_failure(self):
        words = self.words()
        sock, _ = self.serve(words, iter([204, 204, 204]))
        target = self.root / "G1"
        cp.checkpoint(self.work, words, self.state(), target, sock)
        with (
            patch.object(cp, "merge"),
            patch.object(
                cp.shutil, "rmtree", side_effect=OSError(errno.EIO, "cleanup")
            ),
            self.assertRaisesRegex(RuntimeError, "committed.*cleanup"),
        ):
            cp.finish(self.work, words, self.state())
        self.assert_committed(target)

    def test_snapshot_error_keeps_pending(self):
        words = self.words()
        sock, _ = self.serve(words, iter([204, 500]))
        with self.assertRaises(OSError):
            cp.checkpoint(self.work, words, self.state(), self.root / "G1", sock)
        self.assertIn("pending", self.state())
        self.assertEqual(words.get(0), 1)
        with self.assertRaisesRegex(RuntimeError, "does not match"):
            cp.finish(self.work, words, self.state())

    def test_finish_after_live_failure(self):
        words = self.words()
        sock, _ = self.serve(words, iter([204, 204, 204]))
        target = self.root / "G1"
        (self.work / cp.UPPERS[0]).write_bytes(b"d" * 8192)
        words.table[4097] = 1
        cp.checkpoint(self.work, words, self.state(), target, sock)
        live = self.work / cp.UPPERS[1]
        live.write_bytes(b"z" * 8192)
        words.set(8, 1)
        cp.finish(self.work, words, self.state())
        self.assertEqual((target / "vmstate").read_bytes(), b"snapshot")
        self.assertEqual((target / "memory").read_bytes(), b"x" * 8192)
        self.assertEqual(
            (target / "overlay.ext4").read_bytes(),
            self.original[:512] + b"d" * 512 + self.original[1024:],
        )
        self.assertEqual(live.read_bytes(), b"z" * 8192)
        self.assertEqual([words.get(i) for i in (0, 4, 8)], [2, 0, 1])
        self.assert_committed(target)
        with self.assertRaisesRegex(RuntimeError, "busy or invalid"):
            cp.checkpoint(self.work, words, self.state(), self.root / "G2", sock)

    def test_finish_after_merge_preserves_live_failure(self):
        words = self.words()
        sock, _ = self.serve(words, iter([204, 204, 204]))
        target = self.root / "G1"
        cp.checkpoint(self.work, words, self.state(), target, sock)
        # No sectors changed, so the existing blank merged view is complete.
        words.set(4, 1)
        words.set(8, 1)
        cp.finish(self.work, words, self.state())
        self.assertEqual((target / "overlay.ext4").read_bytes(), self.original)
        self.assertEqual([words.get(i) for i in (0, 4, 8)], [2, 1, 1])
        with self.assertRaisesRegex(RuntimeError, "busy or invalid"):
            cp.checkpoint(self.work, words, self.state(), self.root / "G2", sock)

    def test_finish_without_pending_capture(self):
        with self.assertRaisesRegex(RuntimeError, "no pending capture"):
            cp.finish(self.work, self.words(), self.state())

    def test_unreadable_manifest(self):
        target = self.root / "G1"
        target.mkdir()
        for content in (None, b"{"):
            if content:
                (target / "manifest.json").write_bytes(content)
            with self.assertRaisesRegex(
                RuntimeError, "cannot validate published manifest"
            ):
                cp.publish(
                    self.parent, self.work / cp.UPPERS[0], self.parent, target, [], {}
                )

    def test_merge_unaligned_edges_and_reflink_interior(self):
        parent, output = (self.work / name for name in cp.MERGED)
        delta = self.work / cp.UPPERS[0]
        align = os.statvfs(self.work).f_frsize
        size = 4 * align
        parent.write_bytes(b"p" * size)
        delta.write_bytes(b"d" * size)
        with parent.open("rb") as src, output.open("r+b") as dst:
            try:
                fcntl.ioctl(dst.fileno(), cp.FICLONE, src.fileno())
            except OSError as e:
                if e.errno == errno.EOPNOTSUPP:
                    self.skipTest("FICLONE unsupported on test filesystem")
                raise
        length = size - 2 * cp.SECTOR
        cp.merge(parent, delta, output, [(cp.SECTOR, length)])
        edge = b"p" * cp.SECTOR
        self.assertEqual(output.read_bytes(), edge + b"d" * length + edge)
        self.assertEqual(parent.read_bytes(), b"p" * size)
        self.assertEqual(delta.read_bytes(), b"d" * size)
