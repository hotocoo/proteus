//! Host name lookups, through the operating system's own resolver.

use std::io;
use std::net::Ipv4Addr;

/// What a name turned out to stand for.
#[derive(Debug, Default)]
pub struct Resolution {
    pub addresses: Vec<Ipv4Addr>,
    /// The other names the lookup was led through (CNAME records), as far as the host tells.
    pub aliases: Vec<String>,
}

/// Turns a host name into addresses. The default asks the host's own resolver.
pub trait Resolver: Send + Sync {
    /// `ErrorKind::NotFound` means the name has no address; any other error, that nobody could say.
    fn resolve(&self, name: &str) -> io::Result<Resolution>;
}

/// Uses the operating system's resolver, so the host's VPN, split DNS and hosts file all apply.
pub struct HostResolver;

#[cfg(not(target_os = "macos"))]
impl Resolver for HostResolver {
    // shortcut: `getaddrinfo` names no aliases and cannot be given up on; ask the DNS server
    // directly once a Linux or Windows release has users.
    fn resolve(&self, name: &str) -> io::Result<Resolution> {
        use std::net::{IpAddr, ToSocketAddrs};
        let found = (name, 0)
            .to_socket_addrs()
            // It does not say why it failed; an unknown name is by far the usual reason.
            .map_err(|err| io::Error::new(io::ErrorKind::NotFound, err))?;
        let addresses = found
            .filter_map(|addr| match addr.ip() {
                IpAddr::V4(v4) => Some(v4),
                IpAddr::V6(_) => None,
            })
            .collect();
        Ok(Resolution {
            addresses,
            aliases: Vec::new(),
        })
    }
}

#[cfg(target_os = "macos")]
impl Resolver for HostResolver {
    fn resolve(&self, name: &str) -> io::Result<Resolution> {
        mac::resolve(name, crate::config::LOOKUP_WAIT)
    }
}

/// The system's resolver daemon asked through `dns_sd.h`, which `getaddrinfo` asks too. Unlike
/// `getaddrinfo` it tells which aliases a name went through, and a question can be dropped.
#[cfg(target_os = "macos")]
mod mac {
    use std::ffi::{CStr, CString, c_char, c_int, c_void};
    use std::io::{self, ErrorKind};
    use std::net::Ipv4Addr;
    use std::time::{Duration, Instant};

    use super::Resolution;
    use crate::copy;
    use crate::dns::{CLASS_IN, TYPE_A};

    // Values and signatures from the macOS SDK's `dns_sd.h`.
    const FLAG_MORE_COMING: u32 = 0x1;
    const FLAG_RETURN_INTERMEDIATES: u32 = 0x1000;
    const ERR_NONE: i32 = 0;
    const ERR_NO_SUCH_RECORD: i32 = -65554;
    const ANY_INTERFACE: u32 = 0;

    type ServiceRef = *mut c_void;
    type RecordReply = unsafe extern "C" fn(
        service: ServiceRef,
        flags: u32,
        interface: u32,
        error: i32,
        name: *const c_char,
        rtype: u16,
        class: u16,
        data_len: u16,
        data: *const c_void,
        ttl: u32,
        context: *mut c_void,
    );

    // libSystem.
    unsafe extern "C" {
        fn DNSServiceQueryRecord(
            service: *mut ServiceRef,
            flags: u32,
            interface: u32,
            name: *const c_char,
            rtype: u16,
            class: u16,
            reply: RecordReply,
            context: *mut c_void,
        ) -> i32;
        fn DNSServiceRefSockFD(service: ServiceRef) -> c_int;
        fn DNSServiceProcessResult(service: ServiceRef) -> i32;
        fn DNSServiceRefDeallocate(service: ServiceRef);
    }

    /// A question put to the daemon; dropping it withdraws the question.
    struct Question(ServiceRef);

    impl Drop for Question {
        fn drop(&mut self) {
            // SAFETY: the reference came from a successful `DNSServiceQueryRecord` and is
            // released only here.
            unsafe { DNSServiceRefDeallocate(self.0) };
        }
    }

    #[derive(Default)]
    struct Heard {
        found: Resolution,
        error: i32,
        done: bool,
    }

    unsafe extern "C" fn on_record(
        _service: ServiceRef,
        flags: u32,
        _interface: u32,
        error: i32,
        name: *const c_char,
        rtype: u16,
        _class: u16,
        data_len: u16,
        data: *const c_void,
        _ttl: u32,
        context: *mut c_void,
    ) {
        // SAFETY: `context` is the `Heard` that `resolve` keeps alive and leaves alone while it
        // is in `DNSServiceProcessResult`, the only caller of this function.
        let heard = unsafe { &mut *context.cast::<Heard>() };
        if !name.is_null() {
            // Every record is told with the name it belongs to, so after an alias this is the
            // name the alias led to.
            // SAFETY: a non-null name is a C string valid for this call.
            let name = unsafe { CStr::from_ptr(name) };
            heard.found.aliases.push(name.to_string_lossy().into());
        }
        let is_address = rtype == TYPE_A && usize::from(data_len) == size_of::<Ipv4Addr>();
        if error != ERR_NONE {
            heard.error = error;
        } else if is_address && !data.is_null() {
            // SAFETY: `data` holds `data_len` bytes, just checked to be an address's four.
            let octets = unsafe { data.cast::<[u8; 4]>().read_unaligned() };
            heard.found.addresses.push(octets.into());
        }
        // An alias alone is not the end: what it leads to is still being looked up.
        heard.done = (error != ERR_NONE || !heard.found.addresses.is_empty())
            && flags & FLAG_MORE_COMING == 0;
    }

    fn failed(code: i32) -> io::Error {
        let kind = if code == ERR_NO_SUCH_RECORD {
            ErrorKind::NotFound
        } else {
            ErrorKind::Other
        };
        io::Error::new(kind, copy::lookup_failed(code))
    }

    pub fn resolve(name: &str, limit: Duration) -> io::Result<Resolution> {
        let deadline = Instant::now() + limit;
        // The daemon reads `\097` as an `a`: unescaped, a guest could spell a blocked name so.
        let name = CString::new(name.replace('\\', "\\\\"))?;
        let mut heard = Heard::default();
        let context: *mut Heard = &mut heard;
        let mut service: ServiceRef = std::ptr::null_mut();
        // SAFETY: the name is a C string, copied by the call; `context` points at `heard`, which
        // outlives `question` (declared later, so dropped first), and with it every callback.
        let code = unsafe {
            DNSServiceQueryRecord(
                &mut service,
                FLAG_RETURN_INTERMEDIATES,
                ANY_INTERFACE,
                name.as_ptr(),
                TYPE_A,
                CLASS_IN,
                on_record,
                context.cast(),
            )
        };
        if code != ERR_NONE {
            return Err(failed(code));
        }
        let question = Question(service);
        loop {
            // SAFETY: only read here, between callbacks, which run in `DNSServiceProcessResult`.
            if unsafe { (*context).done } {
                break;
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return Err(ErrorKind::TimedOut.into());
            }
            let mut socket = libc::pollfd {
                // SAFETY: `question` holds a live reference.
                fd: unsafe { DNSServiceRefSockFD(question.0) },
                events: libc::POLLIN,
                revents: 0,
            };
            // Rounded up, so that the last wait is not a string of empty ones.
            let millis = c_int::try_from(left.as_millis() + 1).unwrap_or(c_int::MAX);
            // SAFETY: one valid `pollfd`.
            match unsafe { libc::poll(&mut socket, 1, millis) } {
                0 => {}
                1.. => {
                    // SAFETY: `question` holds a live reference; the callback's context is alive.
                    let code = unsafe { DNSServiceProcessResult(question.0) };
                    if code != ERR_NONE {
                        return Err(failed(code));
                    }
                }
                _ => {
                    let err = io::Error::last_os_error();
                    if err.kind() != ErrorKind::Interrupted {
                        return Err(err);
                    }
                }
            }
        }
        drop(question);
        if heard.found.addresses.is_empty() {
            return Err(failed(heard.error));
        }
        Ok(heard.found)
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        const LIMIT: Duration = Duration::from_secs(5);

        #[test]
        fn the_daemon_answers_for_this_machine_without_a_network() {
            let found = resolve("localhost", LIMIT).unwrap();
            assert_eq!(found.addresses, [Ipv4Addr::LOCALHOST]);
        }

        #[test]
        fn an_escape_in_a_name_is_not_undone_into_another_name() {
            // `\108` is how the daemon spells an `l`.
            assert!(resolve("\\108ocalhost", Duration::from_millis(200)).is_err());
        }

        #[test]
        fn a_question_is_given_up_at_its_limit() {
            let err = resolve("localhost", Duration::ZERO).unwrap_err();
            assert_eq!(err.kind(), ErrorKind::TimedOut);
        }

        #[test]
        fn records_after_an_alias_carry_the_name_it_led_to() {
            const CNAME: u16 = 5;
            let mut heard = Heard::default();
            let mut hear = |flags, name: &CStr, rtype, data: &[u8]| {
                // SAFETY: every pointer outlives the call and `context` is a `Heard`.
                unsafe {
                    on_record(
                        std::ptr::null_mut(),
                        flags,
                        0,
                        ERR_NONE,
                        name.as_ptr(),
                        rtype,
                        CLASS_IN,
                        data.len() as u16,
                        data.as_ptr().cast(),
                        0,
                        (&raw mut heard).cast(),
                    );
                }
                heard.done
            };
            assert!(!hear(0, c"shop.example.", CNAME, b"\x01x\0"));
            assert!(!hear(
                FLAG_MORE_COMING,
                c"x.tracker.example.",
                TYPE_A,
                &[192, 0, 2, 1]
            ));
            assert!(hear(0, c"x.tracker.example.", TYPE_A, &[192, 0, 2, 2]));
            assert_eq!(heard.found.addresses.len(), 2);
            assert!(
                heard
                    .found
                    .aliases
                    .contains(&"x.tracker.example.".to_owned())
            );
        }
    }
}
