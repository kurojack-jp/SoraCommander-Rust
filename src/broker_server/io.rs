//! Server-side I/O keeps the exact kernel-referenced allocation until completion.
use crate::windows_broker_pipe::{last_error, owned, wait_millis};
use std::{
    cell::UnsafeCell,
    os::windows::io::{AsRawHandle, OwnedHandle},
    ptr::{NonNull, null, null_mut},
    sync::{Arc, atomic::{AtomicBool, Ordering}},
    time::Instant,
};
use windows_sys::Win32::{
    Foundation::{
        ERROR_BROKEN_PIPE, ERROR_IO_INCOMPLETE, ERROR_IO_PENDING, ERROR_NO_DATA,
        ERROR_PIPE_CONNECTED, ERROR_PIPE_NOT_CONNECTED, WAIT_OBJECT_0, WAIT_TIMEOUT,
    },
    Storage::FileSystem::{ReadFile, WriteFile},
    System::{
        IO::{CancelIoEx, GetOverlappedResult, OVERLAPPED},
        Pipes::ConnectNamedPipe,
        Threading::{CreateEventW, WaitForSingleObject},
    },
};

pub(super) const CHUNK: usize = 65_536;
const STOP_POLL_MS: u32 = 100;
const CANCEL_GRACE_MS: u32 = 5_000;

#[derive(Debug, PartialEq, Eq)]
pub(super) enum IoError {
    Closed,
    Deadline,
    Stopped,
    CancellationPending,
    Native(u32),
}

impl IoError {
    fn from_win32(error: u32) -> Self {
        match error {
            ERROR_BROKEN_PIPE | ERROR_NO_DATA | ERROR_PIPE_NOT_CONNECTED => Self::Closed,
            _ => Self::Native(error),
        }
    }
}

pub(super) enum Transfer<'a> {
    Connect,
    Read(&'a mut [u8]),
    Write(&'a [u8]),
}

struct NativeOperation {
    pipe: Arc<OwnedHandle>,
    event: OwnedHandle,
    overlapped: UnsafeCell<OVERLAPPED>,
    buffer: Box<[UnsafeCell<u8>]>,
}

struct InFlight {
    allocation: NonNull<NativeOperation>,
    pending: bool,
}

impl InFlight {
    fn data(&self) -> &NativeOperation {
        // SAFETY: the guard owns this allocation and Windows mutates only UnsafeCell fields.
        unsafe { self.allocation.as_ref() }
    }

    fn result(&mut self) -> Result<usize, IoError> {
        let op = self.data();
        let mut count = 0;
        // SAFETY: this is the same live pipe and OVERLAPPED used to issue the operation.
        let success = unsafe {
            GetOverlappedResult(op.pipe.as_raw_handle(), op.overlapped.get(), &mut count, 0)
        };
        if success != 0 {
            self.pending = false;
            return Ok(count as usize);
        }
        let error = last_error();
        self.pending = matches!(error, ERROR_IO_INCOMPLETE | ERROR_IO_PENDING);
        if self.pending { Err(IoError::CancellationPending) } else { Err(IoError::from_win32(error)) }
    }

    fn cancel(&mut self) -> Result<(), IoError> {
        let op = self.data();
        // SAFETY: the exact pipe and OVERLAPPED remain allocated while cancel and wait run.
        let signaled = unsafe {
            CancelIoEx(op.pipe.as_raw_handle(), op.overlapped.get());
            WaitForSingleObject(op.event.as_raw_handle(), CANCEL_GRACE_MS) == WAIT_OBJECT_0
        };
        if signaled {
            let _ = self.result();
        }
        if self.pending { Err(IoError::CancellationPending) } else { Ok(()) }
    }
}

impl Drop for InFlight {
    fn drop(&mut self) {
        if !self.pending {
            // SAFETY: Box owns the exact original allocation again after confirmed completion.
            drop(unsafe { Box::from_raw(self.allocation.as_ptr()) });
        }
        // Otherwise retain the buffer, OVERLAPPED, event and pipe for the kernel.
    }
}

fn wait_budget(stop: &AtomicBool, deadline: Option<Instant>) -> Result<u32, IoError> {
    if stop.load(Ordering::Acquire) {
        return Err(IoError::Stopped);
    }
    let millis = match deadline {
        Some(deadline) => wait_millis(deadline).ok_or(IoError::Deadline)?,
        None => STOP_POLL_MS,
    };
    Ok(millis.min(STOP_POLL_MS))
}

pub(super) fn transfer(
    pipe: &Arc<OwnedHandle>, stop: &AtomicBool, deadline: Option<Instant>, mut transfer: Transfer<'_>,
    // The calling test's own counter. A shared static let a parallel test's
    // pending read satisfy another test's wait.
    #[cfg(test)] pending_body_reads: Option<&std::sync::atomic::AtomicUsize>,
) -> Result<usize, IoError> {
    let buffer = match &transfer {
        Transfer::Connect => Box::default(),
        Transfer::Read(bytes) => (0..bytes.len()).map(|_| UnsafeCell::new(0)).collect(),
        Transfer::Write(bytes) => bytes.iter().copied().map(UnsafeCell::new).collect(),
    };
    // SAFETY: create a private, nonsignaled manual-reset event with no inherited handle.
    let event = owned(unsafe { CreateEventW(null(), 1, 0, null()) }).map_err(IoError::Native)?;
    let overlapped = OVERLAPPED { hEvent: event.as_raw_handle(), ..OVERLAPPED::default() };
    let allocation = NonNull::from(Box::leak(Box::new(NativeOperation {
        pipe: Arc::clone(pipe), event, overlapped: UnsafeCell::new(overlapped), buffer,
    })));
    let mut flight = InFlight { allocation, pending: false };
    wait_budget(stop, deadline)?;
    let connected = matches!(transfer, Transfer::Connect);
    flight.pending = true;
    let op = flight.data();
    let handle = op.pipe.as_raw_handle();
    let size = op.buffer.len() as u32;
    // SAFETY: the stable guard holds the pipe, OVERLAPPED and bounded buffers until completion.
    let started = unsafe {
        match &transfer {
            Transfer::Connect => ConnectNamedPipe(handle, op.overlapped.get()),
            Transfer::Read(_) => ReadFile(handle, UnsafeCell::raw_get(op.buffer.as_ptr()), size, null_mut(), op.overlapped.get()),
            Transfer::Write(_) => WriteFile(handle, op.buffer.as_ptr().cast(), size, null_mut(), op.overlapped.get()),
        }
    };
    let count = if started != 0 {
        flight.result()?
    } else {
        let error = last_error();
        if error != ERROR_IO_PENDING {
            flight.pending = false;
            if connected && error == ERROR_PIPE_CONNECTED { return Ok(0) }
            return Err(IoError::from_win32(error));
        }
        #[cfg(test)]
        if let Some(counter) = pending_body_reads.filter(|_| matches!(&transfer, Transfer::Read(bytes) if bytes.len() > 4)) {
            counter.fetch_add(1, Ordering::Release);
        }
        wait_for_completion(&mut flight, stop, deadline)?
    };
    wait_budget(stop, deadline)?;
    if !connected && !(1..=size as usize).contains(&count) {
        return Err(IoError::Closed);
    }
    if let Transfer::Read(bytes) = &mut transfer {
        for (out, cell) in bytes[..count].iter_mut().zip(&flight.data().buffer[..count]) {
            // SAFETY: the successful result confirmed that Windows finished writing these bytes.
            *out = unsafe { *cell.get() };
        }
    }
    Ok(count)
}

fn wait_for_completion(
    flight: &mut InFlight, stop: &AtomicBool, deadline: Option<Instant>,
) -> Result<usize, IoError> {
    let interrupted = loop {
        let millis = match wait_budget(stop, deadline) {
            Ok(millis) => millis,
            Err(error) => break error,
        };
        // SAFETY: the manual-reset event belongs to this pending operation.
        match unsafe { WaitForSingleObject(flight.data().event.as_raw_handle(), millis) } {
            WAIT_OBJECT_0 => return flight.result(),
            WAIT_TIMEOUT => continue,
            _ => break IoError::Native(last_error()),
        }
    };
    flight.cancel()?;
    Err(interrupted)
}
