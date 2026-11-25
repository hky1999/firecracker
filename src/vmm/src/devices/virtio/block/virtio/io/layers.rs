// SPDX-License-Identifier: Apache-2.0
//! Files and sector ownership for a single sealed checkpoint drive.
use std::collections::HashSet;
use std::fs::{File, OpenOptions};
use std::io::{self, ErrorKind};
use std::num::NonZeroU32;
use std::ops::Range;
use std::os::fd::AsRawFd;
use std::os::unix::fs::MetadataExt;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};

use vm_memory::{FileOffset, MmapRegion};

use super::super::writer_sync::Epochs;

const SECTOR: usize = 512;
const MARK_BANKS: usize = 2;

#[derive(Debug)]
pub(super) struct Layers {
    pub files: Vec<File>,
    pub inodes: HashSet<(u64, u64)>,
    owner: Vec<u32>,
    pub shared: Arc<Epochs>,
}

impl Layers {
    pub fn open(live: &File, dir: &Path) -> io::Result<Self> {
        let size = live.metadata()?.len();
        if size == 0 || !size.is_multiple_of(SECTOR as u64) {
            return Err(io::Error::other(
                "checkpoint disk must contain whole sectors",
            ));
        }
        let sectors = usize::try_from(size / SECTOR as u64).map_err(io::Error::other)?;
        let mut files = vec![File::open(dir.join("lower"))?, live.try_clone()?];
        for name in ["upper.2", "upper.3", "merged.0", "merged.1"] {
            files.push(
                OpenOptions::new()
                    .read(true)
                    .write(true)
                    .open(dir.join(name))?,
            );
        }
        if files
            .iter()
            .any(|f| !matches!(f.metadata(), Ok(m) if m.len() == size))
        {
            return Err(io::Error::other("layer capacity mismatch"));
        }
        let table = OpenOptions::new()
            .read(true)
            .write(true)
            .open(dir.join("epochs"))?;
        let len = sectors
            .checked_mul(MARK_BANKS)
            .and_then(|v| v.checked_add(4096))
            .ok_or_else(|| io::Error::other("checkpoint map too large"))?;
        let mut inodes = HashSet::new();
        let local_dev = live.metadata()?.dev();
        for (i, f) in files.iter().chain(std::iter::once(&table)).enumerate() {
            let m = f.metadata()?;
            if !m.is_file() || (i > 0 && m.dev() != local_dev) || !inodes.insert((m.dev(), m.ino()))
            {
                return Err(io::Error::other(
                    "expected distinct regular files and node-local checkpoint slots on one filesystem",
                ));
            }
        }
        if table.metadata()?.len() != len as u64 {
            return Err(io::Error::other("bad map size"));
        }
        // Reserve both mark banks before mapping. A store into a sparse hole
        // on a full filesystem can deliver SIGBUS on the VMM thread.
        let allocation_len = libc::off_t::try_from(len).map_err(io::Error::other)?;
        loop {
            // SAFETY: table owns the writable fd and len matches its file size.
            let ret = unsafe { libc::posix_fallocate(table.as_raw_fd(), 0, allocation_len) };
            match ret {
                0 => break,
                libc::EINTR => continue,
                error => return Err(io::Error::from_raw_os_error(error)),
            }
        }
        // The mapping retains this file and its lock until VMM exit. A
        // waiting publisher can distinguish a dead writer from a slow one.
        table.try_lock().map_err(io::Error::from)?;
        let shared = MmapRegion::build(
            Some(FileOffset::new(table, 0)),
            len,
            libc::PROT_READ | libc::PROT_WRITE,
            libc::MAP_SHARED,
        )
        .map_err(io::Error::other)?;
        let layers = Self {
            files,
            inodes,
            owner: vec![0; sectors],
            shared: Arc::new(Epochs(shared)),
        };
        if (
            layers.word(0).load(Ordering::Acquire),
            layers.word(4).load(Ordering::Acquire),
            layers.failed(),
        ) != (1, 0, false)
            || layers
                .word(12)
                .compare_exchange(0, 1, Ordering::AcqRel, Ordering::Acquire)
                .is_err()
        {
            return Err(io::Error::other(
                "restore requires a fresh checkpoint workspace",
            ));
        }
        Ok(layers)
    }

    // A single coordinator publishes aligned native-endian u32 words.
    // Cut requires paused vCPUs and drained disk. A background merge changes
    // only the merged generation. Old fixed files survive until the next drain.
    fn word(&self, offset: usize) -> &AtomicU32 {
        self.shared.word(offset)
    }

    // The coordinator clears the acknowledgement before each API call.
    // A stale claim or a different VMM cannot acknowledge this mapping.
    pub fn acknowledge(&self) -> bool {
        let Ok(epoch) = self.epoch() else {
            return false;
        };
        if self.word(12).load(Ordering::Acquire) != 1 {
            return false;
        }
        self.word(16).store(epoch.get(), Ordering::Release);
        true
    }

    pub fn fail(&self) {
        self.word(8).store(1, Ordering::Release);
    }

    fn failed(&self) -> bool {
        self.word(8).load(Ordering::Acquire) != 0
    }

    fn epoch(&self) -> io::Result<NonZeroU32> {
        NonZeroU32::new(self.word(0).load(Ordering::Acquire))
            .filter(|_| !self.failed())
            .ok_or_else(|| io::Error::other("invalidated checkpoint disk"))
    }

    fn write_slot(g: u32) -> u32 {
        1 + g.wrapping_sub(1) % 3
    }

    pub fn active(&self) -> io::Result<u32> {
        Ok(Self::write_slot(self.epoch()?.get()))
    }

    fn resolve(stamp: u32, merged: u32) -> u32 {
        if stamp == 0 {
            0
        } else if stamp <= merged {
            4 + merged % 2
        } else {
            Self::write_slot(stamp)
        }
    }

    pub fn prepare_write(
        &self,
        offset: u64,
        length: u32,
    ) -> io::Result<(Range<usize>, NonZeroU32, u32)> {
        // The fixed file and completion stamp must use the same observation.
        let epoch = self.epoch()?;
        Ok((
            self.sectors(offset, length)?,
            epoch,
            Self::write_slot(epoch.get()),
        ))
    }

    pub fn prepare_read(&self, offset: u64, length: u32) -> io::Result<Range<usize>> {
        self.epoch()?;
        self.sectors(offset, length)
    }

    fn sectors(&self, offset: u64, length: u32) -> io::Result<Range<usize>> {
        let len = length as usize;
        let pos = usize::try_from(offset).map_err(io::Error::other)?;
        let end = pos
            .checked_add(len)
            .ok_or_else(|| io::Error::other("offset overflow"))?;
        if !pos.is_multiple_of(SECTOR)
            || !len.is_multiple_of(SECTOR)
            || end / SECTOR > self.owner.len()
        {
            return Err(io::Error::new(
                ErrorKind::InvalidInput,
                "unaligned or out-of-range sector I/O",
            ));
        }
        Ok(pos / SECTOR..end / SECTOR)
    }

    // Resolve one contiguous run. Keep each mixed read incremental so even
    // alternating sector owners require no synchronous reads on the VMM thread.
    pub fn first_run(&self, range: Range<usize>) -> (u32, u32) {
        let owners = &self.owner[range];
        let merged = self.word(4).load(Ordering::Acquire);
        let slot = Self::resolve(owners.first().copied().unwrap_or(0), merged);
        let sectors = owners
            .iter()
            .take_while(|&&stamp| Self::resolve(stamp, merged) == slot)
            .count();
        // prepare_read checked the request length (u32) and sector alignment.
        (slot, u32::try_from(sectors * SECTOR).unwrap())
    }

    pub fn complete(&mut self, range: Range<usize>, epoch: NonZeroU32) {
        assert!(range.start <= range.end && range.end <= self.owner.len());
        let bank = (epoch.get() as usize - 1) % MARK_BANKS;
        let base = 4096 + bank * self.owner.len() + range.start;
        // SAFETY: open checked the mapping covers MARK_BANKS banks of owner.len()
        // bytes after the header. The range is within one bank and neither bound
        // depends on mutable shared memory. Only this VMM writes the active bank.
        unsafe {
            self.shared.0.as_ptr().add(base).write_bytes(1, range.len());
        }
        self.owner[range].fill(epoch.get());
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use std::os::unix::fs::FileExt;

    use vm_memory::{Bytes, GuestMemoryBackend, GuestMemoryRegion, bitmap::Bitmap};
    use vmm_sys_util::tempdir::TempDir;

    use super::super::tests::create_mem_with_size;
    use super::super::{
        AsyncFileEngine, AsyncIoError, BlockIoError, FileEngine, FileEngineOk, PendingRequest,
    };
    use super::*;
    use crate::devices::virtio::block::virtio::VirtioBlock;
    use crate::vstate::memory::GuestAddress;

    const SECTORS: u64 = 4096;

    pub(crate) fn sealed_block(fail_sync: bool) -> (TempDir, VirtioBlock) {
        use crate::devices::virtio::block::virtio::{
            device::FileEngineType, test_utils::default_block_with_path,
        };
        let (root, live) = fixture();
        let mut block = default_block_with_path(
            root.as_path().join("live").to_str().unwrap().to_owned(),
            FileEngineType::Async,
        );
        block.disk.file_engine = FileEngine::checkpoint_disk(live, root.as_path()).unwrap();
        if fail_sync {
            // Preserve the original fixed file for writes but make snapshot
            // sync_all fail, even if reset already drained all SQEs.
            let engine = asynchronous(&mut block.disk.file_engine);
            engine.layers.as_mut().unwrap().files[1] = File::open("/dev/null").unwrap();
        }
        (root, block)
    }

    fn fixture() -> (TempDir, File) {
        let root = TempDir::new().unwrap();
        for name in [
            "lower", "live", "upper.2", "upper.3", "merged.0", "merged.1", "epochs",
        ] {
            let f = File::create(root.as_path().join(name)).unwrap();
            if name == "epochs" {
                f.set_len(4096 + 2 * SECTORS).unwrap();
                f.write_all_at(&1u32.to_ne_bytes(), 0).unwrap();
            } else {
                f.set_len(SECTORS * 512).unwrap();
            }
        }
        let live = OpenOptions::new()
            .read(true)
            .write(true)
            .open(root.as_path().join("live"))
            .unwrap();
        (root, live)
    }

    #[test]
    fn handover_preserves_new_writes_and_inherited_sectors() {
        let (root, live) = fixture();
        let mut disk = Layers::open(&live, root.as_path()).unwrap();
        let mut expected = [0u8; 4096];
        for g in 1..=100 {
            disk.word(0).store(g, Ordering::Release);
            let sector = g as usize % 7;
            let (range, epoch, slot) = disk.prepare_write((sector * 512) as u64, 512).unwrap();
            let bytes = [u8::try_from(g).unwrap(); 512];
            disk.files[slot as usize]
                .write_all_at(&bytes, (sector * 512) as u64)
                .unwrap();
            disk.complete(range, epoch);
            expected[sector * 512..(sector + 1) * 512].copy_from_slice(&bytes);
            if g > 1 {
                // Install a cumulative view of the preceding generation while
                // the current upper already contains a newer write.
                let mut previous = expected;
                previous[sector * 512..(sector + 1) * 512]
                    .fill(u8::try_from(g.saturating_sub(7)).unwrap());
                disk.files[4 + (g as usize - 1) % 2]
                    .write_all_at(&previous, 0)
                    .unwrap();
                disk.word(4).store(g - 1, Ordering::Release);
            }
            let mut actual = [0; 4096];
            let mut start = 0;
            while start < actual.len() {
                let (slot, len) = disk.first_run(start / SECTOR..8);
                let end = start + len as usize;
                disk.files[slot as usize]
                    .read_exact_at(&mut actual[start..end], start as u64)
                    .unwrap();
                start = end;
            }
            assert_eq!(actual, expected);
            assert_eq!(disk.first_run(sector..sector + 1), (slot, 512));
            assert_eq!(disk.first_run(7..8), (0, 512));
        }
        disk.fail();
        disk.prepare_read(0, 512).unwrap_err();
    }

    #[test]
    fn preallocates_and_permanently_claims_epoch_one() {
        let (root, live) = fixture();
        let disk = Layers::open(&live, root.as_path()).unwrap();
        let table = root.as_path().join("epochs").metadata().unwrap();
        assert!(table.blocks() * 512 >= table.len());
        assert_eq!(disk.word(12).load(Ordering::Acquire), 1);
        Layers::open(&live, root.as_path()).unwrap_err();
        drop(disk);
        Layers::open(&live, root.as_path()).unwrap_err();
    }

    #[test]
    fn completion_uses_the_prepared_epoch() {
        let (root, live) = fixture();
        let mut disk = Layers::open(&live, root.as_path()).unwrap();
        disk.word(0).store(2, Ordering::Release);
        let (range, epoch, slot) = disk.prepare_write(512, 512).unwrap();
        assert_eq!((epoch.get(), slot), (2, 2));
        disk.word(0).store(0, Ordering::Release);
        disk.prepare_write(0, 512).unwrap_err();
        disk.complete(range, epoch);
        assert_eq!(disk.first_run(1..2), (slot, 512));
        let table = std::fs::read(root.as_path().join("epochs")).unwrap();
        assert_eq!(table[4097], 0);
        assert_eq!(table[4097 + disk.owner.len()], 1);
    }

    fn asynchronous(engine: &mut FileEngine) -> &mut AsyncFileEngine {
        let FileEngine::Async(engine) = engine else {
            unreachable!()
        };
        engine
    }

    #[test]
    fn read_after_write_drains_and_delivers_both_completions() {
        let (root, live) = fixture();
        let mem = create_mem_with_size(8192);
        let mut engine = FileEngine::checkpoint_disk(live, root.as_path()).unwrap();
        mem.write_slice(&[7; 512], GuestAddress(0)).unwrap();
        engine
            .write(0, &mem, GuestAddress(0), 512, PendingRequest::default())
            .unwrap();
        asynchronous(&mut engine)
            .ring
            .script_submissions([Ok((0, 0)), Err(io::ErrorKind::Interrupted.into())]);
        assert!(matches!(
            engine.update_file_path(engine.file().try_clone().unwrap()),
            Err(BlockIoError::Async(AsyncIoError::NotImplemented))
        ));
        assert!(matches!(
            engine
                .read(0, &mem, GuestAddress(4096), 512, PendingRequest::default())
                .unwrap(),
            FileEngineOk::Submitted
        ));
        // Only the write has been submitted. Its CQE must still be delivered.
        let io = asynchronous(&mut engine);
        assert_eq!(io.pop(&mem).unwrap().unwrap().result().unwrap(), 512);
        assert!(io.pop(&mem).unwrap().is_none());
        io.push_flush(PendingRequest::default()).unwrap();
        io.drain_and_flush(false).unwrap();
        for count in [512, 0] {
            assert_eq!(io.pop(&mem).unwrap().unwrap().result().unwrap(), count);
        }
        assert!(io.pop(&mem).unwrap().is_none());
        let mut bytes = [0; 512];
        mem.read_slice(&mut bytes, GuestAddress(4096)).unwrap();
        assert_eq!(bytes, [7; 512]);
    }

    #[test]
    fn interrupted_and_short_waits_retire_every_request_before_cut() {
        let (root, live) = fixture();
        let mem = create_mem_with_size(8192);
        mem.write_slice(&[7; 512], GuestAddress(0)).unwrap();
        let mut engine = FileEngine::checkpoint_disk(live, root.as_path()).unwrap();
        let io = asynchronous(&mut engine);
        io.push_read(0, &mem, GuestAddress(4096), 1024, PendingRequest::default())
            .unwrap();
        io.push_write(1024, &mem, GuestAddress(0), 512, PendingRequest::default())
            .unwrap();
        io.push_flush(PendingRequest::default()).unwrap();
        // Limit real enters to one SQE/CQE each, with an interrupt and a
        // successful early return with no new submissions in between.
        io.ring.script_submissions([
            Err(io::ErrorKind::Interrupted.into()),
            Ok((1, 1)),
            Ok((0, 0)),
            Ok((1, 1)),
            Ok((1, 1)),
        ]);
        io.drain_and_flush(false).unwrap();
        assert!(io.ring.is_empty());
        for count in [1024, 512, 0] {
            assert_eq!(io.pop(&mem).unwrap().unwrap().result().unwrap(), count);
        }
        let disk = io.layers.as_ref().unwrap();
        assert_eq!(disk.first_run(2..3), (1, 512));
        disk.word(0).store(2, Ordering::Release);
        let epochs = root.as_path().join("epochs");
        let sealed = std::fs::read(&epochs).unwrap();
        assert_eq!(sealed[4098], 1);
        mem.write_slice(&[9; 1024], GuestAddress(4096)).unwrap();
        io.drain(false).unwrap();
        assert!(io.pop(&mem).unwrap().is_none());
        let mut bytes = [0; 1024];
        mem.read_slice(&mut bytes, GuestAddress(4096)).unwrap();
        assert_eq!(bytes, [9; 1024]);
        assert_eq!(std::fs::read(epochs).unwrap(), sealed);
    }

    #[test]
    fn short_kick_and_failed_wait() {
        let (root, live) = fixture();
        let mut engine = FileEngine::checkpoint_disk(live, root.as_path()).unwrap();
        let io = asynchronous(&mut engine);
        for _ in 0..3 {
            io.push_flush(PendingRequest::default()).unwrap();
        }
        io.ring
            .script_submissions([Ok((1, 0)), Err(io::ErrorKind::Interrupted.into())]);
        io.kick_submission_queue().unwrap();
        assert_eq!(io.ring.pending_sqes().unwrap(), 0);
        io.ring
            .script_submissions([Err(io::Error::from_raw_os_error(libc::EIO))]);
        io.drain_and_flush(false).unwrap_err();
        assert!(io.layers.as_ref().unwrap().failed());
        io.drain(true).unwrap();
    }

    #[test]
    fn alternating_owners_yield_and_report_only_transferred_prefix() {
        use crate::devices::virtio::block::virtio::{
            VIRTIO_BLK_S_IOERR, test_utils::RequestDescriptorChain,
        };
        use crate::devices::virtio::device::VirtioDevice;
        use crate::devices::virtio::test_utils::{VirtQueue, default_interrupt};

        let (root, mut block) = sealed_block(false);
        let len = 1024 * 1024;
        let mem = create_mem_with_size(len + 0x4000);
        let vq = VirtQueue::new(GuestAddress(0), &mem, 16);
        block.queues[0] = vq.create_queue();
        block.activate(mem.clone(), default_interrupt()).unwrap();
        let chain = RequestDescriptorChain::new(&vq);
        chain.data_desc.addr.set(0x4000);
        chain.data_desc.len.set(u32::try_from(len).unwrap());
        let lower = File::options()
            .write(true)
            .open(root.as_path().join("lower"))
            .unwrap();
        lower.write_all_at(&[2; 4096], 0).unwrap();
        let layers = asynchronous(&mut block.disk.file_engine)
            .layers
            .as_mut()
            .unwrap();
        layers.files[1].write_all_at(&[1; 8192], 0).unwrap();
        for sector in (0..len / SECTOR).step_by(2) {
            layers.complete(sector..sector + 1, NonZeroU32::MIN);
        }
        block.process_queue(0).unwrap();
        let io = asynchronous(&mut block.disk.file_engine);
        assert_eq!(io.ring.num_ops(), 1);
        io.ring.submit_and_wait_all().unwrap();
        block.process_async_completion_event();
        assert_eq!(vq.used.idx.get(), 0);
        assert_eq!(asynchronous(&mut block.disk.file_engine).ring.num_ops(), 1);
        // Simulate EOF on a later lower run after the first page.
        lower.set_len(4096).unwrap();
        block.prepare_save();
        assert_eq!(vq.used.idx.get(), 1);
        assert_eq!(vq.used.ring[0].get().len, 4096 + 512 + 1);
        assert_eq!(
            mem.read_obj::<u8>(GuestAddress(0x3000)).unwrap(),
            u8::try_from(VIRTIO_BLK_S_IOERR).unwrap()
        );
        let mut bytes = [0; 4608];
        mem.read_slice(&mut bytes, GuestAddress(0x4000)).unwrap();
        for (i, chunk) in bytes.chunks(SECTOR).enumerate() {
            assert_eq!(chunk, [if i % 2 == 0 { 1 } else { 2 }; SECTOR]);
        }
        let bitmap = mem.find_region(GuestAddress(0)).unwrap().bitmap();
        assert!(bitmap.dirty_at(0x4000) && bitmap.dirty_at(0x5000));
        assert!(!bitmap.dirty_at(0x6000));
    }

    #[test]
    fn mixed_read_marks_guest_pages_across_three_epochs() {
        let (root, live) = fixture();
        let mem = create_mem_with_size(4096);
        let mut expected = vec![0x7a; 128 * 1024];
        let lower = File::options()
            .write(true)
            .open(root.as_path().join("lower"))
            .unwrap();
        lower.write_all_at(&expected, 0).unwrap();
        let mut engine = FileEngine::checkpoint_disk(live, root.as_path()).unwrap();
        // Put writes on both sides of the 64 KiB chunk boundary.
        for (g, offset) in [(1u8, 512), (2, 65536), (3, 65536 + 512)] {
            let layers = asynchronous(&mut engine).layers.as_ref().unwrap();
            layers.word(0).store(u32::from(g), Ordering::Release);
            mem.write_slice(&[g; 512], GuestAddress(0)).unwrap();
            engine
                .write(
                    offset as u64,
                    &mem,
                    GuestAddress(0),
                    512,
                    PendingRequest::default(),
                )
                .unwrap();
            engine.drain_and_flush(true).unwrap();
            // Model the coordinator committing the previous cumulative view.
            if g > 1 {
                let layers = asynchronous(&mut engine).layers.as_ref().unwrap();
                layers.files[4 + usize::from(g - 1) % 2]
                    .write_all_at(&expected, 0)
                    .unwrap();
                layers.word(4).store(u32::from(g - 1), Ordering::Release);
            }
            expected[offset..offset + 512].fill(g);
        }
        let dest = create_mem_with_size(192 * 1024);
        let bitmap = dest.find_region(GuestAddress(0)).unwrap().bitmap();
        assert!(!bitmap.dirty_at(0));
        let len = u32::try_from(expected.len()).unwrap();
        assert!(matches!(
            engine
                .read(0, &dest, GuestAddress(0), len, PendingRequest::default())
                .unwrap(),
            FileEngineOk::Submitted
        ));
        let io = asynchronous(&mut engine);
        io.drain(false).unwrap();
        assert_eq!(io.pop(&dest).unwrap().unwrap().result().unwrap(), len);
        assert!(io.pop(&dest).unwrap().is_none());
        let mut actual = vec![0; expected.len()];
        dest.read_slice(&mut actual, GuestAddress(0)).unwrap();
        assert!(actual == expected);
        assert!(
            (0..expected.len())
                .step_by(4096)
                .all(|i| bitmap.dirty_at(i))
        );
        assert!(!bitmap.dirty_at(expected.len()));
    }

    fn assert_stopped(engine: &mut FileEngine) {
        let mem = create_mem_with_size(4096);
        engine
            .read(0, &mem, GuestAddress(0), 512, PendingRequest::default())
            .unwrap_err();
        engine
            .write(0, &mem, GuestAddress(0), 512, PendingRequest::default())
            .unwrap_err();
        engine.flush(PendingRequest::default()).unwrap_err();
    }

    #[test]
    fn write_errors_including_zero_length_latch_failure() {
        for count in [0, 512] {
            let (root, _live) = fixture();
            let mem = create_mem_with_size(4096);
            // Register a read-only upper to force a negative write CQE.
            let ro = File::open(root.as_path().join("live")).unwrap();
            let mut engine = FileEngine::checkpoint_disk(ro, root.as_path()).unwrap();
            engine
                .write(0, &mem, GuestAddress(0), count, PendingRequest::default())
                .unwrap();
            engine.drain(false).unwrap();
            let io = asynchronous(&mut engine);
            io.pop(&mem).unwrap().unwrap().result().unwrap_err();
            assert!(io.layers.as_ref().unwrap().failed());
            assert_stopped(&mut engine);
        }
    }

    #[test]
    fn guest_fsync_error_latches_failure_on_active_slot() {
        let (root, live) = fixture();
        let mem = create_mem_with_size(4096);
        let mut layers = Layers::open(&live, root.as_path()).unwrap();
        // /dev/null rejects fsync. Other slots remain valid regular files.
        layers.files[2] = File::open("/dev/null").unwrap();
        layers.word(0).store(0, Ordering::Release);
        let mut engine =
            FileEngine::Async(AsyncFileEngine::with_layers(live, Some(layers)).unwrap());
        assert_stopped(&mut engine);
        let io = asynchronous(&mut engine);
        io.layers
            .as_ref()
            .unwrap()
            .word(0)
            .store(2, Ordering::Release);
        io.push_flush(PendingRequest::default()).unwrap();
        io.drain(false).unwrap();
        io.pop(&mem).unwrap().unwrap().result().unwrap_err();
        assert!(io.layers.as_ref().unwrap().failed());
        assert_stopped(&mut engine);
    }

    #[test]
    fn rejects_alias_and_stale_workspace() {
        let (root, live) = fixture();
        let epochs = OpenOptions::new()
            .write(true)
            .open(root.as_path().join("epochs"))
            .unwrap();
        epochs.write_all_at(&2u32.to_ne_bytes(), 0).unwrap();
        Layers::open(&live, root.as_path()).unwrap_err();
        epochs.write_all_at(&1u32.to_ne_bytes(), 0).unwrap();
        std::fs::remove_file(root.as_path().join("upper.2")).unwrap();
        std::fs::hard_link(root.as_path().join("live"), root.as_path().join("upper.2")).unwrap();
        Layers::open(&live, root.as_path()).unwrap_err();
    }
}
