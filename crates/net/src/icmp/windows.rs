//! Pings through the IP Helper API, the one way Windows gives a process without administrator
//! rights. Its plain call blocks until the reply is there, so each ping waits on its own thread.

use std::io;
use std::net::Ipv4Addr;
use std::ops::Range;
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;
use std::time::{Duration, Instant};

use mio::{Registry, Token, Waker};
use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
use windows_sys::Win32::NetworkManagement::IpHelper::{
    ICMP_ECHO_REPLY, IP_SUCCESS, IcmpCloseHandle, IcmpCreateFile, IcmpSendEcho,
};

/// What the reply buffer must hold besides the reply and its data: an ICMP error's 8 bytes and an
/// `IO_STATUS_BLOCK`.
const REPLY_EXTRA_LEN: usize = 8 + 16;

/// A ping that is over, answered or not.
struct Done {
    answered: bool,
    dst: Ipv4Addr,
    ident: u16,
    seq: u16,
    payload: Vec<u8>,
}

pub struct Pinger {
    done: Sender<Done>,
    finished: Receiver<Done>,
    waker: Arc<Waker>,
    waiting: usize,
    max: usize,
    timeout: Duration,
}

impl Pinger {
    /// Replies are announced through `waker`; there is no socket to register.
    pub fn open(
        max: usize,
        timeout: Duration,
        _registry: &Registry,
        _token: Token,
        waker: &Arc<Waker>,
    ) -> io::Result<Option<Self>> {
        let (done, finished) = mpsc::channel();
        Ok(Some(Self {
            done,
            finished,
            waker: Arc::clone(waker),
            waiting: 0,
            max,
            timeout,
        }))
    }

    /// A request past the limit is lost, as a ping may be.
    pub fn send(&mut self, _now: Instant, dst: Ipv4Addr, ident: u16, seq: u16, payload: &[u8]) {
        if self.waiting >= self.max {
            return;
        }
        let (done, waker, timeout) = (self.done.clone(), Arc::clone(&self.waker), self.timeout);
        let payload = payload.to_vec();
        let ping = move || {
            let answered = echo(dst, &payload, timeout);
            // Either fails only once the network has stopped.
            let _ = done.send(Done {
                answered,
                dst,
                ident,
                seq,
                payload,
            });
            let _ = waker.wake();
        };
        if thread::Builder::new()
            .name(crate::copy::PING_THREAD.into())
            .spawn(ping)
            .is_ok()
        {
            self.waiting += 1;
        }
    }

    /// The next reply to one of the guest's requests: its source, the guest's identifier, the
    /// sequence number and where in `buffer` the payload is. `None` when there is none yet.
    pub fn receive(
        &mut self,
        _now: Instant,
        buffer: &mut [u8],
    ) -> Option<(Ipv4Addr, u16, u16, Range<usize>)> {
        loop {
            let done = self.finished.try_recv().ok()?;
            self.waiting -= 1;
            let len = done.payload.len();
            if done.answered && len <= buffer.len() {
                buffer[..len].copy_from_slice(&done.payload);
                return Some((done.dst, done.ident, done.seq, 0..len));
            }
        }
    }
}

/// Whether `dst` itself sent `payload` back in time.
fn echo(dst: Ipv4Addr, payload: &[u8], timeout: Duration) -> bool {
    let Ok(request_len) = u16::try_from(payload.len()) else {
        return false;
    };
    let reply_len = size_of::<ICMP_ECHO_REPLY>() + payload.len() + REPLY_EXTRA_LEN;
    // Of `u64`, for the alignment the reply needs.
    let mut buffer = vec![0u64; reply_len.div_ceil(size_of::<u64>())];
    // SAFETY: takes nothing; the handle is closed below.
    let handle = unsafe { IcmpCreateFile() };
    if handle == INVALID_HANDLE_VALUE {
        return false;
    }
    // SAFETY: the handle is open; `payload` and `buffer` are live and at least as long as said.
    let replies = unsafe {
        IcmpSendEcho(
            handle,
            u32::from_ne_bytes(dst.octets()),
            payload.as_ptr().cast(),
            request_len,
            std::ptr::null(),
            buffer.as_mut_ptr().cast(),
            reply_len as u32,
            timeout.as_millis() as u32,
        )
    };
    // SAFETY: the handle is open and not used after this.
    unsafe { IcmpCloseHandle(handle) };
    if replies == 0 {
        return false;
    }
    // SAFETY: the call said it wrote at least one reply at the start of `buffer`, which is aligned
    // for it.
    let reply = unsafe { &*buffer.as_ptr().cast::<ICMP_ECHO_REPLY>() };
    if reply.Status != IP_SUCCESS
        || reply.Address.to_ne_bytes() != dst.octets()
        || usize::from(reply.DataSize) != payload.len()
    {
        return false;
    }
    // SAFETY: a successful reply's `Data` points at `DataSize` bytes inside `buffer`, still alive;
    // it is not read when there are none.
    payload.is_empty()
        || unsafe { std::slice::from_raw_parts(reply.Data.cast::<u8>(), payload.len()) } == payload
}
