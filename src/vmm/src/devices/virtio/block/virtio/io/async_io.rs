// Copyright 2021 Amazon.com, Inc. or its affiliates. All Rights Reserved.
// SPDX-License-Identifier: Apache-2.0

use std::collections::VecDeque;
use std::fmt::Debug;
use std::fs::File;
use std::num::NonZeroU32;
use std::ops::Range;
use std::os::fd::RawFd;
use std::os::unix::io::AsRawFd;

use vm_memory::{Bytes, GuestMemoryBackend, GuestMemoryError};
use vmm_sys_util::eventfd::EventFd;

use super::direct_io::{AlignedBuffer, DirectIo};
use super::layers::Layers;
use crate::devices::virtio::block::virtio::io::RequestError;
use crate::devices::virtio::block::virtio::{IO_URING_NUM_ENTRIES, PendingRequest, RequestType};
use crate::io_uring::operation::{Cqe, OpCode, Operation};
use crate::io_uring::restriction::Restriction;
use crate::io_uring::{IoUring, IoUringError};
use crate::logger::log_dev_preview_warning;
use crate::vstate::memory::{GuestAddress, GuestMemoryExtension, GuestMemoryMmap};

#[derive(Debug, thiserror::Error, displaydoc::Display)]
pub enum AsyncIoError {
    /// Not implemented
    NotImplemented,
    /// IO: {0}
    IO(std::io::Error),
    /// IoUring: {0}
    IoUring(IoUringError),
    /// Submit: {0}
    Submit(std::io::Error),
    /// SyncAll: {0}
    SyncAll(std::io::Error),
    /// EventFd: {0}
    EventFd(std::io::Error),
    /// GuestMemoryBackend: {0}
    GuestMemoryBackend(GuestMemoryError),
}

#[derive(Debug)]
pub struct AsyncFileEngine {
    file: File,
    pub(super) direct: Option<DirectIo>,
    pub(super) ring: IoUring<WrappedRequest>,
    completion_evt: EventFd,
    pub(super) layers: Option<Layers>,
    pending_writes: usize,
    mixed: Option<MixedRead>,
    ready: VecDeque<Cqe<WrappedRequest>>,
}

// Only one run is in flight. Hold subsequent descriptors on the virtqueue
// until the final CQE so the ownership map cannot change under this read.
#[derive(Debug)]
struct MixedRead {
    buf: usize,
    offset: u64,
    count: u32,
    done: u32,
    run: u32,
}

#[derive(Debug)]
pub struct WrappedRequest {
    written: Option<(Range<usize>, NonZeroU32)>,
    is_flush: bool,
    mixed: bool,
    addr: Option<GuestAddress>,
    bounce: Option<AlignedBuffer>,
    req: PendingRequest,
}

impl WrappedRequest {
    fn new(req: PendingRequest) -> Self {
        WrappedRequest {
            written: None,
            is_flush: false,
            mixed: false,
            addr: None,
            bounce: None,
            req,
        }
    }

    fn new_with_dirty_tracking(addr: GuestAddress, req: PendingRequest) -> Self {
        WrappedRequest {
            addr: Some(addr),
            ..Self::new(req)
        }
    }
}

impl AsyncFileEngine {
    fn new_ring(
        files: Vec<&File>,
        completion_fd: RawFd,
    ) -> Result<IoUring<WrappedRequest>, IoUringError> {
        IoUring::new(
            u32::from(IO_URING_NUM_ENTRIES),
            files,
            vec![
                // Make sure we only allow operations on pre-registered fds.
                Restriction::RequireFixedFds,
                Restriction::AllowFixedFdsAndDrain,
                // Allowlist of opcodes.
                Restriction::AllowOpCode(OpCode::Read),
                Restriction::AllowOpCode(OpCode::Write),
                Restriction::AllowOpCode(OpCode::Fsync),
            ],
            Some(completion_fd),
        )
    }

    pub fn from_file(file: File) -> Result<AsyncFileEngine, AsyncIoError> {
        Self::with_layers(file, None)
    }

    pub(super) fn with_layers(file: File, layers: Option<Layers>) -> Result<Self, AsyncIoError> {
        log_dev_preview_warning("Async file IO", Option::None);

        let completion_evt = EventFd::new(libc::EFD_NONBLOCK).map_err(AsyncIoError::EventFd)?;
        let files = layers
            .as_ref()
            .map_or_else(|| vec![&file], |l| l.files.iter().collect());
        let ring =
            Self::new_ring(files, completion_evt.as_raw_fd()).map_err(AsyncIoError::IoUring)?;

        Ok(AsyncFileEngine {
            file,
            layers,
            pending_writes: 0,
            mixed: None,
            ready: VecDeque::new(),
            direct: None,
            ring,
            completion_evt,
        })
    }

    pub fn from_direct_file(file: File) -> Result<Self, AsyncIoError> {
        let direct = DirectIo::new(&file).map_err(AsyncIoError::IO)?;
        let mut engine = Self::from_file(file)?;
        engine.direct = Some(direct);
        Ok(engine)
    }

    pub(super) fn transfer_serialized(
        &mut self,
        offset: u64,
        mem: &GuestMemoryMmap,
        addr: GuestAddress,
        count: u32,
        write: bool,
    ) -> Result<u32, AsyncIoError> {
        // Complete every earlier write before a partial-block read-modify-write.
        // Keep CQEs for the normal completion path (including bounced reads).
        self.drain(false)?;
        self.direct
            .unwrap()
            .transfer(&self.file, offset, mem, addr, count, write)
            .map_err(AsyncIoError::IO)
    }

    fn prepare_buffer(
        &self,
        offset: u64,
        mem: &GuestMemoryMmap,
        addr: GuestAddress,
        count: u32,
        ptr: *mut u8,
        read: bool,
    ) -> Result<Option<AlignedBuffer>, AsyncIoError> {
        let Some(direct) = self.direct else {
            return Ok(None);
        };
        direct.validate(offset, count).map_err(AsyncIoError::IO)?;
        if !direct.range_aligned(offset, count) {
            return Err(AsyncIoError::IO(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                "partial host block must use serialized direct I/O",
            )));
        }
        if count == 0 || direct.buffer_aligned(ptr) {
            return Ok(None);
        }
        let mut bounce = AlignedBuffer::new(count as usize, direct.memory_alignment)
            .map_err(AsyncIoError::IO)?;
        if !read {
            mem.read_slice(bounce.as_mut_slice(), addr)
                .map_err(AsyncIoError::GuestMemoryBackend)?;
        }
        Ok(Some(bounce))
    }

    pub fn update_file(&mut self, file: File) -> Result<(), AsyncIoError> {
        if self.layers.is_some() {
            return Err(AsyncIoError::NotImplemented);
        }
        if !self.ready.is_empty() || !self.ring.is_empty() {
            return Err(AsyncIoError::IO(std::io::Error::new(
                std::io::ErrorKind::WouldBlock,
                "drain and consume requests before replacing the backing file",
            )));
        }
        let direct = self
            .direct
            .map(|_| DirectIo::new(&file))
            .transpose()
            .map_err(AsyncIoError::IO)?;
        let ring = Self::new_ring(vec![&file], self.completion_evt.as_raw_fd())
            .map_err(AsyncIoError::IoUring)?;

        self.file = file;
        self.direct = direct;
        self.ring = ring;
        Ok(())
    }

    pub fn file(&self) -> &File {
        &self.file
    }

    pub fn completion_evt(&self) -> &EventFd {
        &self.completion_evt
    }

    // Use the existing completion-driven retry before consuming rate
    // limiter tokens. A read needs the stamps from all prior writes.
    pub fn wait_for_completion(&self, request: RequestType) -> bool {
        self.mixed.is_some() || (request == RequestType::In && self.pending_writes != 0)
    }

    fn read_layer(&mut self, offset: u64, count: u32) -> Result<(u32, u32), AsyncIoError> {
        // Callers outside process_queue do not have its completion-driven retry.
        if self.wait_for_completion(RequestType::In) {
            self.drain(false)?;
        }
        let Some(layer) = &self.layers else {
            return Ok((0, count));
        };
        // A single aggregate CQE must represent the complete byte count.
        if count > i32::MAX as u32 {
            return Err(AsyncIoError::IO(std::io::Error::from_raw_os_error(
                libc::EINVAL,
            )));
        }
        let range = layer
            .prepare_read(offset, count)
            .map_err(AsyncIoError::IO)?;
        Ok(layer.first_run(range))
    }

    pub(super) fn push_read(
        &mut self,
        offset: u64,
        mem: &GuestMemoryMmap,
        addr: GuestAddress,
        count: u32,
        req: PendingRequest,
    ) -> Result<(), RequestError<AsyncIoError>> {
        let buf = match mem.get_slice(addr, count as usize) {
            Ok(slice) => slice.ptr_guard_mut().as_ptr(),
            Err(err) => {
                return Err(RequestError {
                    req,
                    error: AsyncIoError::GuestMemoryBackend(err),
                });
            }
        };

        let bounce = match self.prepare_buffer(offset, mem, addr, count, buf, true) {
            Ok(bounce) => bounce,
            Err(error) => return Err(RequestError { req, error }),
        };
        let (slot, run) = match self.read_layer(offset, count) {
            Ok(run) => run,
            Err(error) => return Err(RequestError { req, error }),
        };
        let buf = bounce.as_ref().map_or(buf, AlignedBuffer::as_ptr);
        let mut wrapped_user_data = WrappedRequest::new_with_dirty_tracking(addr, req);
        wrapped_user_data.bounce = bounce;
        wrapped_user_data.mixed = run != count;
        self.ring
            .push(Operation::read(
                slot,
                buf as usize,
                run,
                offset,
                wrapped_user_data,
            ))
            .map_err(|(error, data)| RequestError {
                req: data.req,
                error: AsyncIoError::IoUring(error),
            })?;
        if run != count {
            self.mixed = Some(MixedRead {
                buf: buf as usize,
                offset,
                count,
                done: 0,
                run,
            });
        }
        Ok(())
    }

    pub fn push_write(
        &mut self,
        offset: u64,
        mem: &GuestMemoryMmap,
        addr: GuestAddress,
        count: u32,
        req: PendingRequest,
    ) -> Result<(), RequestError<AsyncIoError>> {
        let buf = match mem.get_slice(addr, count as usize) {
            Ok(slice) => slice.ptr_guard_mut().as_ptr(),
            Err(err) => {
                return Err(RequestError {
                    req,
                    error: AsyncIoError::GuestMemoryBackend(err),
                });
            }
        };

        let bounce = match self.prepare_buffer(offset, mem, addr, count, buf, false) {
            Ok(bounce) => bounce,
            Err(error) => return Err(RequestError { req, error }),
        };
        let buf = bounce.as_ref().map_or(buf, AlignedBuffer::as_ptr);
        let mut slot = 0;
        let mut written = None;
        if let Some(layer) = &self.layers {
            let (range, epoch, active) = match layer.prepare_write(offset, count) {
                Ok(write) => write,
                Err(e) => {
                    return Err(RequestError {
                        req,
                        error: AsyncIoError::IO(e),
                    });
                }
            };
            slot = active;
            written = Some((range, epoch));
        }
        let mut wrapped_user_data = WrappedRequest::new(req);
        wrapped_user_data.written = written;
        wrapped_user_data.bounce = bounce;

        self.ring
            .push(Operation::write(
                slot,
                buf as usize,
                count,
                offset,
                wrapped_user_data,
            ))
            .map_err(|(io_uring_error, data)| RequestError {
                req: data.req,
                error: AsyncIoError::IoUring(io_uring_error),
            })?;
        if self.layers.is_some() {
            self.pending_writes += 1;
        }
        Ok(())
    }

    pub fn push_flush(&mut self, req: PendingRequest) -> Result<(), RequestError<AsyncIoError>> {
        let slot = match self.layers.as_ref().map_or(Ok(0), Layers::active) {
            Ok(slot) => slot,
            Err(e) => {
                return Err(RequestError {
                    req,
                    error: AsyncIoError::IO(e),
                });
            }
        };
        let mut wrapped_user_data = WrappedRequest::new(req);
        wrapped_user_data.is_flush = true;

        self.ring
            .push(Operation::fsync(slot, wrapped_user_data).drained())
            .map_err(|(io_uring_error, data)| RequestError {
                req: data.req,
                error: AsyncIoError::IoUring(io_uring_error),
            })
    }

    pub fn discard(&mut self, _range: (u64, u32)) -> Result<u32, AsyncIoError> {
        Err(AsyncIoError::NotImplemented)
    }

    pub fn fail_sealed(&self) {
        if let Some(layer) = &self.layers {
            layer.fail();
        }
    }

    pub fn kick_submission_queue(&mut self) -> Result<(), AsyncIoError> {
        self.ring
            .submit()
            .map(|_| ())
            .map_err(AsyncIoError::IoUring)
            .inspect_err(|_| self.fail_sealed())
    }

    pub fn drain(&mut self, discard_cqes: bool) -> Result<(), AsyncIoError> {
        // enter() returns submissions, even on a partial wait interrupted by
        // a signal. Recompute min_complete from the remaining CQE count.
        while !self.ring.is_empty() {
            self.ring
                .submit_and_wait_all()
                .map_err(AsyncIoError::IoUring)
                .inspect_err(|_| self.fail_sealed())?;
            while let Some(cqe) = self.reap()? {
                self.ready.push_back(cqe);
            }
        }
        if self.pending_writes != 0 || self.mixed.is_some() {
            self.fail_sealed();
            return Err(AsyncIoError::IO(std::io::Error::other(
                "incomplete block I/O",
            )));
        }
        if discard_cqes {
            self.ready.clear();
        }
        Ok(())
    }

    pub fn drain_and_flush(&mut self, discard_cqes: bool) -> Result<(), AsyncIoError> {
        let result = self.drain(discard_cqes).and_then(|()| {
            let file = match &self.layers {
                Some(layers) => &layers.files[layers.active().map_err(AsyncIoError::IO)? as usize],
                None => &self.file,
            };
            file.sync_all().map_err(AsyncIoError::SyncAll)
        });
        result.inspect_err(|_| self.fail_sealed())
    }

    fn do_pop(&mut self) -> Result<Option<Cqe<WrappedRequest>>, AsyncIoError> {
        if let Some(cqe) = self.ready.pop_front() {
            return Ok(Some(cqe));
        }
        self.reap()
    }

    fn reap(&mut self) -> Result<Option<Cqe<WrappedRequest>>, AsyncIoError> {
        let Some(cqe) = self
            .ring
            .pop()
            .map_err(AsyncIoError::IoUring)
            .inspect_err(|_| self.fail_sealed())?
        else {
            return Ok(None);
        };
        if cqe.data().mixed {
            return self.continue_mixed_read(cqe);
        }
        let result = cqe.result();
        let cqe = cqe.map_user_data(|mut data| {
            if let Some((range, epoch)) = data.written.take() {
                self.pending_writes -= 1;
                let layers = self.layers.as_mut().unwrap();
                if matches!(result, Ok(n) if n as usize == range.len() * 512) {
                    layers.complete(range, epoch);
                } else {
                    layers.fail();
                }
            } else if data.is_flush
                && result.is_err()
                && let Some(layers) = &self.layers
            {
                // Guest fsync may have consumed the only writeback error
                // visible to the snapshot drain on this same open file.
                layers.fail();
            }
            data
        });
        Ok(Some(cqe))
    }

    fn continue_mixed_read(
        &mut self,
        cqe: Cqe<WrappedRequest>,
    ) -> Result<Option<Cqe<WrappedRequest>>, AsyncIoError> {
        let result = cqe.result();
        let mut read = self.mixed.take().unwrap();
        read.done += cqe.count();
        // A short aggregate count reports IOERR and dirties exactly the
        // transferred prefix, including on a later run's negative CQE.
        if read.done == 0 && result.is_err() {
            return Ok(Some(cqe));
        }
        let data = cqe.user_data();
        let done = i32::try_from(read.done).unwrap();
        if !matches!(result, Ok(n) if n == read.run) || read.done == read.count {
            return Ok(Some(Cqe::new(done, data)));
        }
        let offset = read.offset + u64::from(read.done);
        let layer = self.layers.as_ref().unwrap();
        let Ok(range) = layer.prepare_read(offset, read.count - read.done) else {
            return Ok(Some(Cqe::new(done, data)));
        };
        let (slot, run) = layer.first_run(range);
        read.run = run;
        if let Err((_, data)) = self.ring.push(Operation::read(
            slot,
            read.buf + read.done as usize,
            run,
            offset,
            data,
        )) {
            self.fail_sealed();
            return Ok(Some(Cqe::new(done, data)));
        }
        self.mixed = Some(read);
        // Yield until the next eventfd notification. An explicit drain
        // instead loops until the aggregate request is complete.
        self.kick_submission_queue()?;
        Ok(None)
    }

    pub fn pop(
        &mut self,
        mem: &GuestMemoryMmap,
    ) -> Result<Option<Cqe<PendingRequest>>, AsyncIoError> {
        let cqe = self.do_pop()?.map(|cqe| {
            let count = cqe.count();
            let mut copy_failed = false;
            let mapped = cqe.map_user_data(|wrapped| {
                if let Some(addr) = wrapped.addr {
                    if let Some(bounce) = wrapped.bounce.as_ref() {
                        copy_failed = count as usize > bounce.as_slice().len()
                            || mem
                                .write_slice(
                                    &bounce.as_slice()
                                        [..(count as usize).min(bounce.as_slice().len())],
                                    addr,
                                )
                                .is_err();
                    }
                    mem.mark_dirty(addr, count as usize);
                }
                wrapped.req
            });
            if copy_failed {
                Cqe::new(-libc::EFAULT, mapped.user_data())
            } else {
                mapped
            }
        });

        Ok(cqe)
    }
}

impl Drop for AsyncFileEngine {
    fn drop(&mut self) {
        // The kernel must finish using owned bounce buffers before they are freed.
        // Block::drop normally already drains the device.
        if self.drain(true).is_err() {
            self.ring.abandon_user_data();
        }
    }
}
