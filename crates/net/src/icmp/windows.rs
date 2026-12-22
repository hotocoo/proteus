//! Pings through the IP Helper API, the one way Windows gives a process without administrator
//! rights. Its plain call blocks until the reply is there, so each ping waits on its own thread.

use std::io;
use std::net::{Ipv4Addr, SocketAddrV4};
use std::sync::Arc;
use std::sync::mpsc::{self, Receiver, Sender};
use std::thread;
use std::time::{Duration, Instant};

use mio::net::UdpSocket;
use mio::{Registry, Token, Waker};
use windows_sys::Win32::Foundation::INVALID_HANDLE_VALUE;
use windows_sys::Win32::NetworkManagement::IpHelper::{
    ICMP_ECHO_REPLY, IP_DEST_HOST_UNREACHABLE, IP_DEST_NET_UNREACHABLE, IP_OPTION_INFORMATION,
    IP_SUCCESS, IP_TTL_EXPIRED_TRANSIT, IcmpCloseHandle, IcmpCreateFile, IcmpSendEcho,
};

use super::{IN_TRANSIT, Incoming, Outgoing, Quote, Report, TIME_EXCEEDED, UNREACHABLE};

/// The unreachable codes for a network and a host.
const NET_CODE: u8 = 0;
const HOST_CODE: u8 = 1;

/// What the reply buffer must hold besides the reply and its data: an ICMP error's 8 bytes and an
/// `IO_STATUS_BLOCK`.
const REPLY_EXTRA_LEN: usize = 8 + 16;

/// How a ping ended, if anything came back.
enum Outcome {
    Echoed,
    Failed(Ipv4Addr, Report),
}

/// A ping that is over, answered or not.
struct Done {
    outcome: Option<Outcome>,
    dst: Ipv4Addr,
    ident: u16,
    seq: u16,
    payload: Vec<u8>,
    quote: Quote,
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
    pub fn send(&mut self, _now: Instant, echo: &Outgoing<'_>, quote: Quote) {
        if self.waiting >= self.max {
            return;
        }
        let (done, waker, timeout) = (self.done.clone(), Arc::clone(&self.waker), self.timeout);
        let &Outgoing {
            dst,
            ttl,
            ident,
            seq,
            ..
        } = echo;
        let payload = echo.payload.to_vec();
        let ping = move || {
            let outcome = ping(dst, ttl, &payload, timeout);
            // Either fails only once the network has stopped.
            let _ = done.send(Done {
                outcome,
                dst,
                ident,
                seq,
                payload,
                quote,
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

    /// The next reply or error for the guest. `None` when there is none yet.
    pub fn receive(&mut self, _now: Instant, buffer: &mut [u8]) -> Option<Incoming> {
        loop {
            let done = self.finished.try_recv().ok()?;
            self.waiting -= 1;
            let len = done.payload.len();
            match done.outcome {
                Some(Outcome::Echoed) if len <= buffer.len() => {
                    buffer[..len].copy_from_slice(&done.payload);
                    return Some(Incoming::Reply {
                        from: done.dst,
                        ident: done.ident,
                        seq: done.seq,
                        payload: 0..len,
                    });
                }
                Some(Outcome::Failed(router, report)) => {
                    return Some(Incoming::Echo {
                        router,
                        report,
                        quote: done.quote,
                    });
                }
                _ => {}
            }
        }
    }
}

/// Windows tells an unprivileged program of no ICMP errors about its datagrams.
pub fn report_udp_errors(_socket: &UdpSocket) {}

/// Never one, for the same reason.
pub fn udp_error(_socket: &UdpSocket) -> Option<(Ipv4Addr, Report, SocketAddrV4)> {
    None
}

/// Sends `payload` to `dst` with the hop limit `ttl` and waits for what comes back.
fn ping(dst: Ipv4Addr, ttl: u8, payload: &[u8], timeout: Duration) -> Option<Outcome> {
    let Ok(request_len) = u16::try_from(payload.len()) else {
        return None;
    };
    let reply_len = size_of::<ICMP_ECHO_REPLY>() + payload.len() + REPLY_EXTRA_LEN;
    // Of `u64`, for the alignment the reply needs.
    let mut buffer = vec![0u64; reply_len.div_ceil(size_of::<u64>())];
    let options = IP_OPTION_INFORMATION {
        Ttl: ttl,
        Tos: 0,
        Flags: 0,
        OptionsSize: 0,
        OptionsData: std::ptr::null_mut(),
    };
    // SAFETY: takes nothing; the handle is closed below.
    let handle = unsafe { IcmpCreateFile() };
    if handle == INVALID_HANDLE_VALUE {
        return None;
    }
    // SAFETY: the handle is open; `payload`, `options` and `buffer` are live, the data and reply
    // at least as long as said.
    unsafe {
        IcmpSendEcho(
            handle,
            u32::from_ne_bytes(dst.octets()),
            payload.as_ptr().cast(),
            request_len,
            &options,
            buffer.as_mut_ptr().cast(),
            reply_len as u32,
            timeout.as_millis() as u32,
        )
    };
    // SAFETY: the handle is open and not used after this.
    unsafe { IcmpCloseHandle(handle) };
    // SAFETY: `buffer` is aligned and long enough for the reply, and zeroed where the call wrote
    // none, which reads as success from no address: no match below.
    let reply = unsafe { &*buffer.as_ptr().cast::<ICMP_ECHO_REPLY>() };
    let from = Ipv4Addr::from(reply.Address.to_ne_bytes());
    let failed =
        |kind, code| Report::new(kind, code, 0).map(|report| Outcome::Failed(from, report));
    match reply.Status {
        _ if from.is_unspecified() => None,
        IP_TTL_EXPIRED_TRANSIT => failed(TIME_EXCEEDED, IN_TRANSIT),
        IP_DEST_NET_UNREACHABLE => failed(UNREACHABLE, NET_CODE),
        IP_DEST_HOST_UNREACHABLE => failed(UNREACHABLE, HOST_CODE),
        IP_SUCCESS
            if from == dst
                && usize::from(reply.DataSize) == payload.len()
                // SAFETY: a successful reply's `Data` points at `DataSize` bytes inside
                // `buffer`, still alive; it is not read when there are none.
                && (payload.is_empty()
                    || unsafe {
                        std::slice::from_raw_parts(reply.Data.cast::<u8>(), payload.len())
                    } == payload) =>
        {
            Some(Outcome::Echoed)
        }
        _ => None,
    }
}
