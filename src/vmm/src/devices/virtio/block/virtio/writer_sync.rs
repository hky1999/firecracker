// SPDX-License-Identifier: Apache-2.0
//! Verification of the original snapshot writers, independent of guest I/O.
use std::fs::File;
use std::io;
use std::sync::Arc;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::mpsc::{RecvTimeoutError, SyncSender, sync_channel};
use std::thread;
use std::time::{Duration, Instant};

use vm_memory::MmapRegion;

use crate::seccomp::{BpfProgram, apply_filter};

const SUBMITTED: usize = 24;
const SYNC_REQUEST: usize = 28;
const VERIFIED: usize = 32;
const PROTOCOL: usize = 36;
const FAILED: u32 = u32::MAX;

#[derive(Debug)]
pub(crate) struct Epochs(pub(super) MmapRegion<()>);

impl Epochs {
    pub(super) fn word(&self, offset: usize) -> &AtomicU32 {
        assert!(self.0.size() >= 4096 && offset < 4096 && offset.is_multiple_of(4));
        // SAFETY: the shared mapping includes the checked 4 KiB header.
        // Both sides use aligned native-endian atomics for all header words.
        unsafe { AtomicU32::from_ptr(self.0.as_ptr().add(offset).cast()) }
    }

    fn load(&self, offset: usize) -> u32 {
        self.word(offset).load(Ordering::Acquire)
    }

    fn verify(&self, generation: u32, state: File, memory: Option<File>) {
        // Attempt both even if the first failed. Never retry a consumed errseq
        // error or confuse it with a later failure of the live block device.
        let mut result = generation;
        for (name, file) in [("vmstate", Some(&state)), ("memory", memory.as_ref())] {
            if let Some(file) = file
                && let Err(error) = file.sync_all()
            {
                crate::logger::error!("Sealed snapshot {generation} {name} sync failed: {error}");
                result = FAILED;
            }
        }
        drop((state, memory));
        self.word(VERIFIED).store(result, Ordering::Release);
    }
}

#[derive(Debug)]
pub(crate) struct WriterSync {
    epochs: Arc<Epochs>,
    sender: SyncSender<(u32, File, Option<File>)>,
}

impl WriterSync {
    // Construct during boot/restore, before the VMM thread installs seccomp.
    pub(crate) fn start(epochs: Arc<Epochs>, filter: Arc<BpfProgram>) -> io::Result<Self> {
        let (sender, receiver) = sync_channel(1);
        let (ready, installed) = sync_channel(1);
        let control = epochs.clone();
        thread::Builder::new()
            .name("fc_snapshot".into())
            .spawn(move || {
                let result = apply_filter(&filter);
                let failed = result.is_err();
                if ready.send(result).is_err() || failed {
                    return;
                }
                while let Ok((generation, state, memory)) = receiver.recv() {
                    // Only finish knows when resume has returned, or that no
                    // resume is planned. Sleep only while a capture is pending.
                    let start = Instant::now();
                    while control.load(SYNC_REQUEST) != generation
                        || control.load(0) != generation + 1
                    {
                        // Back off if the coordinator was interrupted.
                        let millis = if start.elapsed().as_secs() == 0 {
                            2
                        } else {
                            100
                        };
                        match receiver.recv_timeout(Duration::from_millis(millis)) {
                            Err(RecvTimeoutError::Timeout) => {}
                            Err(RecvTimeoutError::Disconnected) => return,
                            Ok(_) => unreachable!("only one outstanding sealed capture"),
                        }
                    }
                    control.verify(generation, state, memory);
                }
            })?;
        installed
            .recv()
            .map_err(io::Error::other)?
            .map_err(io::Error::other)?;
        Ok(Self { epochs, sender })
    }

    // Check before truncating either output or consuming any dirty bits.
    pub(crate) fn generation(&self, deferred: bool) -> Result<u32, &'static str> {
        let g = self.epochs.load(0);
        if deferred && self.epochs.load(PROTOCOL) != 1 {
            return Err("deferred sealed snapshots require a matching checkpoint helper");
        }
        if g == 0
            || g == FAILED
            || self.epochs.load(8) != 0
            || self.epochs.load(SYNC_REQUEST) >= g
            || self.epochs.load(SUBMITTED) != g - 1
            || self.epochs.load(VERIFIED) != g - 1
            || self.epochs.load(4) != g - 1
        {
            return Err("sealed snapshot outstanding or failed");
        }
        Ok(g)
    }

    pub(crate) fn fail(&self) {
        self.epochs.word(VERIFIED).store(FAILED, Ordering::Release);
    }

    pub(crate) fn submit(
        &self,
        g: u32,
        state: File,
        memory: Option<File>,
        deferred: bool,
    ) -> Result<(), &'static str> {
        if deferred {
            self.sender.try_send((g, state, memory)).map_err(|_| {
                self.fail();
                "sealed writer handoff failed"
            })?;
        } else {
            self.epochs.word(VERIFIED).store(g, Ordering::Release);
        }
        self.epochs.word(SUBMITTED).store(g, Ordering::Release);
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::os::fd::AsRawFd;

    use vmm_sys_util::tempfile::TempFile;

    use super::*;
    use crate::seccomp::InstallationError;

    fn worker() -> WriterSync {
        let epochs = Arc::new(Epochs(MmapRegion::new(4096).unwrap()));
        epochs.word(0).store(1, Ordering::Release);
        let worker = WriterSync::start(epochs.clone(), Arc::default()).unwrap();
        worker.generation(true).unwrap_err();
        epochs.word(PROTOCOL).store(1, Ordering::Release);
        worker
    }

    fn wait(epochs: &Epochs, expected: u32) {
        let deadline = Instant::now() + Duration::from_secs(5);
        while epochs.load(VERIFIED) != expected {
            assert!(Instant::now() < deadline);
            thread::sleep(Duration::from_millis(1));
        }
    }

    #[test]
    fn start_propagates_invalid_filter_error() {
        let epochs = Arc::new(Epochs(MmapRegion::new(4096).unwrap()));
        let err = WriterSync::start(epochs, Arc::new(vec![0xFF; 1])).unwrap_err();
        assert!(matches!(
            err.get_ref().unwrap().downcast_ref::<InstallationError>(),
            Some(InstallationError::Prctl(_))
        ));
    }

    #[test]
    fn failed_snapshot_cannot_recapture_the_same_dirty_window() {
        use crate::persist::{CreateSnapshotError, VmInfo, create_snapshot};
        use crate::vmm_config::instance_info::VmState;

        let mut vmm = crate::builder::tests::default_vmm();
        let info = VmInfo::from(&vmm);
        let params = serde_json::from_str(
            r#"{"snapshot_type":"Diff","snapshot_path":"unused","mem_file_path":"unused-mem","deferred_sync":true}"#,
        )
        .unwrap();
        vmm.writer_sync = Some(worker());
        // Preflight does not touch the drive or poison the next attempt.
        vmm.instance_info.state = VmState::Running;
        assert!(matches!(
            create_snapshot(&mut vmm, &info, &params),
            Err(CreateSnapshotError::InvalidParams(_))
        ));
        vmm.writer_sync.as_ref().unwrap().generation(true).unwrap();
        vmm.instance_info.state = VmState::Paused;
        // Device save cannot acknowledge a missing sealed drive.
        assert!(matches!(
            create_snapshot(&mut vmm, &info, &params),
            Err(CreateSnapshotError::MicrovmState(_))
        ));
        let worker = vmm.writer_sync.as_ref().unwrap();
        assert_eq!(worker.epochs.load(VERIFIED), FAILED);
        assert_eq!(worker.epochs.load(8), 0);
        worker.generation(true).unwrap_err();
        worker.generation(false).unwrap_err();
    }

    #[test]
    fn synchronous_snapshot_is_already_verified() {
        let worker = worker();
        let g = worker.generation(false).unwrap();
        let state = TempFile::new().unwrap().into_file();
        state.sync_all().unwrap();
        worker.submit(g, state, None, false).unwrap();
        assert_eq!(worker.epochs.load(SUBMITTED), g);
        assert_eq!(worker.epochs.load(VERIFIED), g);
        assert_eq!(worker.epochs.load(SYNC_REQUEST), 0);
    }

    #[test]
    fn deferred_writers_survive_cut_until_finish() {
        let worker = worker();
        let control = &worker.epochs;
        for g in 1..=2 {
            assert_eq!(worker.generation(true), Ok(g));
            let state = TempFile::new().unwrap();
            let memory = TempFile::new().unwrap();
            let state = File::create(state.as_path()).unwrap();
            let memory = File::create(memory.as_path()).unwrap();
            let writers = [state.as_raw_fd(), memory.as_raw_fd()];
            worker.submit(g, state, Some(memory), true).unwrap();
            worker.generation(true).unwrap_err();
            control.word(0).store(g + 1, Ordering::Release);
            thread::sleep(Duration::from_millis(10));
            assert_eq!(control.load(VERIFIED), g - 1);
            for fd in writers {
                std::fs::read_link(format!("/proc/self/fd/{fd}")).unwrap();
            }
            control.word(SYNC_REQUEST).store(g, Ordering::Release);
            wait(control, g);
            control.word(4).store(g, Ordering::Release);
        }
    }

    #[test]
    fn either_writer_failure_is_permanent_and_independent_of_live_io() {
        for fail_state in [true, false] {
            let worker = worker();
            let control = &worker.epochs;
            let valid = TempFile::new().unwrap();
            let good = File::create(valid.as_path()).unwrap();
            let bad = File::open("/dev/null").unwrap();
            let (state, memory) = if fail_state { (bad, good) } else { (good, bad) };
            worker.submit(1, state, Some(memory), true).unwrap();
            control.word(0).store(2, Ordering::Release);
            control.word(SYNC_REQUEST).store(1, Ordering::Release);
            wait(control, FAILED);
            assert_eq!(control.load(8), 0);
            control.word(4).store(1, Ordering::Release);
            worker.generation(true).unwrap_err();
            worker.generation(false).unwrap_err();
        }
    }
}
