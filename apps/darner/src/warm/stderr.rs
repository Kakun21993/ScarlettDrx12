//! Optional stderr diagnostics for one warm process.

use std::collections::{VecDeque, hash_map::RandomState};
use std::hash::BuildHasher;
use std::io;
use std::os::windows::io::{AsRawHandle, FromRawHandle, OwnedHandle};
use std::ptr::{null, null_mut};
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::thread::{self, JoinHandle};
use std::time::Duration;

use windows_sys::Win32::Foundation::{
    ERROR_BROKEN_PIPE, ERROR_NO_DATA, ERROR_PIPE_NOT_CONNECTED, GENERIC_WRITE, HANDLE, INVALID_HANDLE_VALUE,
};
use windows_sys::Win32::Storage::FileSystem::{
    CreateFileW, FILE_ATTRIBUTE_NORMAL, FILE_FLAG_FIRST_PIPE_INSTANCE, OPEN_EXISTING, PIPE_ACCESS_INBOUND, ReadFile,
};
use windows_sys::Win32::System::Pipes::{CreateNamedPipeW, PIPE_NOWAIT, PIPE_REJECT_REMOTE_CLIENTS};

const RETAIN: usize = 8 * 1024;
const READ: usize = 4 * 1024;
// The direct child has exited. Take what is immediately available, without
// waiting for EOF or trying to keep up with a descendant still writing.
const FINAL_READS: usize = 4;

pub(super) struct Tail {
    pub(super) bytes: VecDeque<u8>,
    pub(super) total: u64,
    pub(super) incomplete: bool,
}

impl Tail {
    fn add(&mut self, bytes: &[u8]) {
        self.total = self.total.saturating_add(bytes.len() as u64);
        let excess = (self.bytes.len() + bytes.len()).saturating_sub(RETAIN);
        self.bytes.drain(..excess);
        self.bytes.extend(bytes);
    }
}

pub(super) struct Capture {
    stopping: Arc<AtomicBool>,
    reader: Option<JoinHandle<Tail>>,
}

impl Capture {
    pub(super) fn start() -> io::Result<(Self, OwnedHandle)> {
        let (read, write) = pipe()?;
        let stopping = Arc::new(AtomicBool::new(false));
        let stop = stopping.clone();
        let reader = thread::Builder::new().name("darner-warm-stderr".into()).spawn(move || drain(read, &stop))?;
        Ok((Self { stopping, reader: Some(reader) }, write))
    }

    pub(super) fn finish(&mut self) -> Option<Tail> {
        let reader = self.reader.take()?;
        self.stopping.store(true, Ordering::Release);
        reader.thread().unpark();
        reader.join().ok()
    }
}

impl Drop for Capture {
    fn drop(&mut self) {
        let _ = self.finish();
    }
}

fn pipe() -> io::Result<(OwnedHandle, OwnedHandle)> {
    static NEXT: AtomicU64 = AtomicU64::new(0);
    let name = format!(
        r"\\.\pipe\darner-warm-{}-{}-{:016x}",
        std::process::id(),
        NEXT.fetch_add(1, Ordering::Relaxed),
        RandomState::new().hash_one(0u8),
    );
    let name: Vec<u16> = name.encode_utf16().chain([0]).collect();
    // The incoming end is nonblocking, local, single-instance, and not
    // inheritable. The default pipe descriptor grants write access to the
    // creator, SYSTEM and administrators. The child only receives the writer.
    // SAFETY: name is NUL-terminated. Null attributes request defaults.
    let read = owned(unsafe {
        CreateNamedPipeW(
            name.as_ptr(), PIPE_ACCESS_INBOUND | FILE_FLAG_FIRST_PIPE_INSTANCE,
            PIPE_NOWAIT | PIPE_REJECT_REMOTE_CLIENTS, 1, 0, READ as u32, 0, null(),
        )
    })?;
    // Default client mode is blocking. Only the reader is in PIPE_NOWAIT.
    // SAFETY: name is valid and no security or template handle is supplied.
    let write = owned(unsafe {
        CreateFileW(name.as_ptr(), GENERIC_WRITE, 0, null(), OPEN_EXISTING, FILE_ATTRIBUTE_NORMAL, null_mut())
    })?;
    Ok((read, write))
}

fn owned(handle: HANDLE) -> io::Result<OwnedHandle> {
    if handle == INVALID_HANDLE_VALUE {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: the creation call returned a new handle which this function owns.
    Ok(unsafe { OwnedHandle::from_raw_handle(handle) })
}

fn drain(read: OwnedHandle, stopping: &AtomicBool) -> Tail {
    let mut tail = Tail { bytes: VecDeque::with_capacity(RETAIN), total: 0, incomplete: false };
    let mut buf = [0; READ];
    let mut idle_ms = 1;
    let mut final_reads = 0;
    loop {
        let stopping = stopping.load(Ordering::Acquire);
        if stopping {
            if final_reads == FINAL_READS {
                tail.incomplete = true;
                break;
            }
            final_reads += 1;
        }

        let mut n = 0;
        // SAFETY: the handle is the live PIPE_NOWAIT read end and the pointers
        // name writable storage for this synchronous, nonwaiting read.
        let ok = unsafe { ReadFile(read.as_raw_handle(), buf.as_mut_ptr(), READ as u32, &raw mut n, null_mut()) };
        if ok != 0 && n != 0 {
            tail.add(&buf[..n as usize]);
            idle_ms = 1;
            continue;
        }
        if ok == 0 {
            match io::Error::last_os_error().raw_os_error().map(|code| code as u32) {
                Some(ERROR_BROKEN_PIPE | ERROR_PIPE_NOT_CONNECTED) => break,
                Some(ERROR_NO_DATA) => {}
                _ => {
                    tail.incomplete = true;
                    break;
                }
            }
        }
        if stopping {
            // An empty, still-connected pipe is not EOF. A retained writer
            // may produce more later, after we have stopped observing it.
            tail.incomplete = true;
            break;
        }
        thread::park_timeout(Duration::from_millis(idle_ms));
        idle_ms = (idle_ms * 2).min(16);
    }
    tail
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs::File;
    use std::io::Write;

    #[test]
    fn finishing_does_not_wait_for_an_open_writer() {
        let (mut capture, write) = Capture::start().unwrap();
        let mut write = File::from(write);
        write.write_all(b"last error").unwrap();
        let worker = thread::spawn(move || capture.finish().unwrap());
        let limit = std::time::Instant::now() + Duration::from_secs(2);
        while !worker.is_finished() && std::time::Instant::now() < limit {
            thread::sleep(Duration::from_millis(10));
        }
        let finished_with_writer_open = worker.is_finished();
        drop(write);
        assert!(finished_with_writer_open, "capture waited for EOF");
        let tail = worker.join().unwrap();
        assert!(tail.incomplete);
        assert_eq!(tail.bytes.into_iter().collect::<Vec<_>>(), b"last error");
    }
}
