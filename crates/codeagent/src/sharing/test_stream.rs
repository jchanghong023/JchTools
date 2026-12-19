//! 内存双端流：替代环回 TCP 完成离线单元测试，不打开任何端口。
use std::collections::VecDeque;
use std::io::{self, Read, Write};
use std::sync::{Arc, Condvar, Mutex};
use std::time::Duration;

use super::wire::websocket::ConnStream;

#[derive(Default)]
struct Shared {
    queues: [VecDeque<u8>; 2],
    write_closed: [bool; 2],
    shutdown_write: [bool; 2],
    holders: [usize; 2],
    nonblocking: [bool; 2],
    read_timeout: [Option<Duration>; 2],
}

type Inner = Arc<(Mutex<Shared>, Condvar)>;

/// 一端。克隆共享同一端点（对应 TcpStream::try_clone 的句柄语义）。
pub(super) struct MemStream {
    inner: Inner,
    idx: usize,
}

impl Clone for MemStream {
    fn clone(&self) -> Self {
        let clone = Self {
            inner: Arc::clone(&self.inner),
            idx: self.idx,
        };
        clone.lock().holders[clone.idx] += 1;
        clone
    }
}

impl MemStream {
    pub(super) fn pair() -> (Self, Self) {
        let inner: Inner = Arc::new((
            Mutex::new(Shared {
                holders: [1, 1],
                ..Shared::default()
            }),
            Condvar::new(),
        ));
        (
            Self {
                inner: Arc::clone(&inner),
                idx: 0,
            },
            Self { inner, idx: 1 },
        )
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, Shared> {
        self.inner.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub(super) fn set_nonblocking(&self, nonblocking: bool) -> io::Result<()> {
        self.lock().nonblocking[self.idx] = nonblocking;
        Ok(())
    }

    pub(super) fn set_read_timeout(&self, timeout: Option<Duration>) -> io::Result<()> {
        self.lock().read_timeout[self.idx] = timeout;
        Ok(())
    }

    pub(super) fn set_write_timeout(&self, _timeout: Option<Duration>) -> io::Result<()> {
        Ok(())
    }

    pub(super) fn shutdown_write(&self) -> io::Result<()> {
        let mut state = self.lock();
        state.shutdown_write[self.idx] = true;
        self.inner.1.notify_all();
        Ok(())
    }


    fn peer_closed(state: &Shared, idx: usize) -> bool {
        let peer = 1 - idx;
        state.write_closed[peer] || state.shutdown_write[peer] || state.holders[peer] == 0
    }

    fn peek_locked(state: &Shared, idx: usize, buf: &mut [u8]) -> io::Result<usize> {
        let queue = &state.queues[idx];
        if !queue.is_empty() {
            let count = queue.len().min(buf.len());
            for (slot, byte) in buf[..count].iter_mut().zip(queue.iter()) {
                *slot = *byte;
            }
            return Ok(count);
        }
        if Self::peer_closed(state, idx) {
            return Ok(0);
        }
        Err(io::ErrorKind::TimedOut.into())
    }
}

impl Drop for MemStream {
    fn drop(&mut self) {
        let mut state = self.lock();
        state.holders[self.idx] = state.holders[self.idx].saturating_sub(1);
        self.inner.1.notify_all();
    }
}

impl Read for MemStream {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        if buf.is_empty() {
            return Ok(0);
        }
        let (mutex, wake) = &*self.inner;
        let mut state = mutex.lock().unwrap_or_else(|e| e.into_inner());
        loop {
            if !state.queues[self.idx].is_empty() {
                let queue = &mut state.queues[self.idx];
                let count = queue.len().min(buf.len());
                for slot in &mut buf[..count] {
                    *slot = queue.pop_front().unwrap_or_default();
                }
                return Ok(count);
            }
            if Self::peer_closed(&state, self.idx) {
                return Ok(0);
            }
            if state.nonblocking[self.idx] {
                return Err(io::ErrorKind::WouldBlock.into());
            }
            match state.read_timeout[self.idx] {
                Some(timeout) => {
                    let (guard, result) = wake
                        .wait_timeout(state, timeout)
                        .unwrap_or_else(|e| e.into_inner());
                    state = guard;
                    if result.timed_out() && state.queues[self.idx].is_empty() {
                        return Err(io::ErrorKind::TimedOut.into());
                    }
                }
                None => {
                    state = wake.wait(state).unwrap_or_else(|e| e.into_inner());
                }
            }
        }
    }
}

impl Write for MemStream {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let mut state = self.lock();
        if state.shutdown_write[self.idx] || state.write_closed[self.idx] {
            return Err(io::ErrorKind::BrokenPipe.into());
        }
        state.queues[1 - self.idx].extend(buf.iter().copied());
        self.inner.1.notify_all();
        Ok(buf.len())
    }

    fn flush(&mut self) -> io::Result<()> {
        Ok(())
    }
}

impl ConnStream for MemStream {
    fn prepare(&mut self) -> Result<(), super::Fault> {
        self.set_nonblocking(true)
            .map_err(|_| super::Fault::Offline)
    }

    fn shutdown_both(&mut self) {
        let _ = self.shutdown_write();
    }

    fn set_read_timeout(&mut self, timeout: Option<Duration>) -> io::Result<()> {
        // trait 对象方法优先于同名 inherent 方法时显式走 inherent。
        MemStream::set_read_timeout(self, timeout)
    }

    fn set_write_timeout(&mut self, timeout: Option<Duration>) -> io::Result<()> {
        MemStream::set_write_timeout(self, timeout)
    }

    fn shutdown_write(&mut self) -> io::Result<()> {
        MemStream::shutdown_write(self)
    }

    fn clone_stream(&self) -> io::Result<Self> {
        Ok(self.clone())
    }

    fn peek(&self, buf: &mut [u8]) -> io::Result<usize> {
        let state = self.lock();
        Self::peek_locked(&state, self.idx, buf)
    }
}

