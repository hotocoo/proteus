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

#[cfg(all(unix, not(target_os = "macos")))]
impl Resolver for HostResolver {
    // shortcut: `getaddrinfo` tells only the last name of an alias chain, so a blocked name in the
    // middle of one passes, and a lookup cannot be given up on (the C library's own DNS timeouts end
    // it). Ask a resolver service of the system for both once one can be counted on.
    fn resolve(&self, name: &str) -> io::Result<Resolution> {
        unix::resolve(name)
    }
}

#[cfg(target_os = "macos")]
impl Resolver for HostResolver {
    fn resolve(&self, name: &str) -> io::Result<Resolution> {
        mac::resolve(name, crate::config::LOOKUP_WAIT)
    }
}

#[cfg(windows)]
impl Resolver for HostResolver {
    fn resolve(&self, name: &str) -> io::Result<Resolution> {
        win::resolve(name, crate::config::LOOKUP_WAIT)
    }
}

/// `getaddrinfo`, which follows the host's hosts file and every name service set up on it.
#[cfg(all(unix, not(target_os = "macos")))]
mod unix {
    use std::ffi::{CStr, CString};
    use std::io::{self, ErrorKind};
    use std::net::Ipv4Addr;

    use super::Resolution;

    pub fn resolve(name: &str) -> io::Result<Resolution> {
        let name = CString::new(name)?;
        // SAFETY: all zeroes is a valid `addrinfo`: no flags, any family, null pointers.
        let mut hints: libc::addrinfo = unsafe { std::mem::zeroed() };
        hints.ai_flags = libc::AI_CANONNAME;
        // One entry for each address, not one for each kind of socket.
        hints.ai_socktype = libc::SOCK_STREAM;
        let mut list = std::ptr::null_mut();
        // SAFETY: the name is a C string; `hints` and `list` are valid for the call.
        let code = unsafe { libc::getaddrinfo(name.as_ptr(), std::ptr::null(), &hints, &mut list) };
        if code != 0 {
            // SAFETY: `gai_strerror` returns a static C string.
            let why = unsafe { CStr::from_ptr(libc::gai_strerror(code)) };
            #[cfg(target_os = "linux")]
            let unknown = [libc::EAI_NONAME, libc::EAI_NODATA];
            #[cfg(not(target_os = "linux"))]
            let unknown = [libc::EAI_NONAME];
            // Anything else is not "no such name": the guest would take that as final.
            let kind = if unknown.contains(&code) {
                ErrorKind::NotFound
            } else {
                ErrorKind::Other
            };
            return Err(io::Error::new(kind, why.to_string_lossy()));
        }
        let mut found = Resolution::default();
        let mut next = list;
        // SAFETY: `list` is the chain `getaddrinfo` made, alive until `freeaddrinfo`.
        while let Some(entry) = unsafe { next.as_ref() } {
            // Told on the first entry only.
            if !entry.ai_canonname.is_null() {
                // SAFETY: a non-null canonical name is a C string.
                let last = unsafe { CStr::from_ptr(entry.ai_canonname) };
                found.aliases.push(last.to_string_lossy().into());
            }
            if entry.ai_family == libc::AF_INET {
                // SAFETY: an `AF_INET` entry's address is a `sockaddr_in`.
                let addr = unsafe { &*entry.ai_addr.cast::<libc::sockaddr_in>() };
                let octets = addr.sin_addr.s_addr.to_ne_bytes();
                found.addresses.push(Ipv4Addr::from(octets));
            }
            next = entry.ai_next;
        }
        // SAFETY: `list` came from a successful `getaddrinfo` and is not used again.
        unsafe { libc::freeaddrinfo(list) };
        Ok(found)
    }

    #[cfg(all(test, target_os = "linux"))]
    mod tests {
        use super::*;

        #[test]
        fn the_hosts_file_answers_for_this_machine_without_a_network() {
            let found = resolve("localhost").unwrap();
            assert!(found.addresses.contains(&Ipv4Addr::LOCALHOST));
            assert!(!found.aliases.is_empty());
        }
    }
}

/// The Windows DNS client asked through `DnsQueryEx`. It asks the servers Windows is set to use, as
/// `getaddrinfo` does, but also tells the aliases, and a question can be dropped.
#[cfg(windows)]
mod win {
    use std::cell::UnsafeCell;
    use std::ffi::c_void;
    use std::io::{self, ErrorKind};
    use std::net::Ipv4Addr;
    use std::sync::Arc;
    use std::sync::mpsc::{self, Sender};
    use std::time::Duration;

    use windows_sys::Win32::Foundation::{
        DNS_ERROR_RCODE_NAME_ERROR, DNS_INFO_NO_RECORDS, DNS_REQUEST_PENDING, ERROR_INVALID_NAME,
    };
    use windows_sys::Win32::NetworkManagement::Dns::{
        DNS_QUERY_CANCEL, DNS_QUERY_REQUEST, DNS_QUERY_REQUEST_VERSION1, DNS_QUERY_RESULT,
        DNS_QUERY_RESULTS_VERSION1, DNS_QUERY_STANDARD, DNS_RECORDW, DNS_TYPE_A, DNS_TYPE_CNAME,
        DnsCancelQuery, DnsFree, DnsFreeRecordList, DnsQueryEx,
    };

    use super::Resolution;
    use crate::copy;

    /// The bits of a record's flags that say which part of the answer it came in, and the first
    /// part (authority, then additional) that does not answer the question.
    const SECTION_BITS: u32 = 0x3;
    const SECTION_AUTHORITY: u32 = 2;

    /// Everything Windows may touch until it calls `on_done`, which holds a count of its own, so
    /// that a lookup given up on frees nothing still in use.
    struct Question {
        name: Vec<u16>,
        result: UnsafeCell<DNS_QUERY_RESULT>,
        cancel: UnsafeCell<DNS_QUERY_CANCEL>,
        request: UnsafeCell<DNS_QUERY_REQUEST>,
        reply: Sender<io::Result<Resolution>>,
    }

    /// The name a record or an alias carries, if it has one.
    ///
    /// # Safety
    /// `name` is null or a NUL-terminated UTF-16 string.
    unsafe fn text(name: *const u16) -> Option<String> {
        if name.is_null() {
            return None;
        }
        // SAFETY: every unit up to the NUL is readable.
        let len = (0..)
            .take_while(|&at| unsafe { *name.add(at) } != 0)
            .count();
        // SAFETY: just measured.
        let units = unsafe { std::slice::from_raw_parts(name, len) };
        Some(String::from_utf16_lossy(units))
    }

    /// # Safety
    /// `record` is null or a record list as `DnsQueryEx` makes them.
    unsafe fn read(mut record: *const DNS_RECORDW) -> Resolution {
        let mut found = Resolution::default();
        // SAFETY: each record of the list is valid until the list is freed.
        while let Some(entry) = unsafe { record.as_ref() } {
            record = entry.pNext;
            // SAFETY: both views of the flags are a `u32`.
            if unsafe { entry.Flags.DW } & SECTION_BITS >= SECTION_AUTHORITY {
                continue;
            }
            // SAFETY: a record's name is null or a UTF-16 string.
            found.aliases.extend(unsafe { text(entry.pName) });
            if entry.wType == DNS_TYPE_CNAME {
                // SAFETY: a CNAME record's data is the name it leads to.
                found
                    .aliases
                    .extend(unsafe { text(entry.Data.CNAME.pNameHost) });
            } else if entry.wType == DNS_TYPE_A {
                // SAFETY: an A record's data is an address, in network order in memory.
                let octets = unsafe { entry.Data.A.IpAddress }.to_ne_bytes();
                found.addresses.push(Ipv4Addr::from(octets));
            }
        }
        found
    }

    /// Reads a finished query and frees its records.
    ///
    /// # Safety
    /// `result` is one `DnsQueryEx` has finished with, and is read this once.
    unsafe fn finish(status: i32, result: *mut DNS_QUERY_RESULT) -> io::Result<Resolution> {
        // SAFETY: `DnsQueryEx` is Unicode only, whatever type the list is declared as.
        let records = unsafe { (*result).pQueryRecords }.cast::<DNS_RECORDW>();
        // SAFETY: the list of a finished query.
        let found = unsafe { read(records) };
        if !records.is_null() {
            // SAFETY: freed once, and `found` holds copies.
            unsafe { DnsFree(records.cast(), DnsFreeRecordList) };
        }
        if status == 0 || status == DNS_INFO_NO_RECORDS {
            return Ok(found);
        }
        let unknown = [DNS_ERROR_RCODE_NAME_ERROR, ERROR_INVALID_NAME];
        let kind = if unknown.contains(&status.cast_unsigned()) {
            ErrorKind::NotFound
        } else {
            ErrorKind::Other
        };
        Err(io::Error::new(kind, copy::lookup_failed(status)))
    }

    unsafe extern "system" fn on_done(context: *const c_void, result: *mut DNS_QUERY_RESULT) {
        // SAFETY: `context` is the count `resolve` left for this one call.
        let question = unsafe { Arc::from_raw(context.cast::<Question>()) };
        // SAFETY: the query is finished and this is its only reader.
        let answer = unsafe { finish((*result).QueryStatus, result) };
        // Fails when the lookup was given up on.
        let _ = question.reply.send(answer);
    }

    pub fn resolve(name: &str, limit: Duration) -> io::Result<Resolution> {
        if name.contains('\0') {
            return Err(ErrorKind::NotFound.into());
        }
        let (reply, answer) = mpsc::channel();
        // SAFETY: all zeroes is a valid value of both.
        let (mut result, cancel): (DNS_QUERY_RESULT, DNS_QUERY_CANCEL) = Default::default();
        result.Version = DNS_QUERY_RESULTS_VERSION1;
        #[expect(
            clippy::arc_with_non_send_sync,
            reason = "only Windows writes the cells, and they are read once it is done"
        )]
        let question = Arc::new(Question {
            name: name.encode_utf16().chain([0]).collect(),
            result: UnsafeCell::new(result),
            cancel: UnsafeCell::new(cancel),
            request: UnsafeCell::default(),
            reply,
        });
        let context = Arc::into_raw(Arc::clone(&question));
        // A null server list: the servers Windows is set to use.
        let filled = DNS_QUERY_REQUEST {
            Version: DNS_QUERY_REQUEST_VERSION1,
            QueryName: question.name.as_ptr(),
            QueryType: DNS_TYPE_A,
            QueryOptions: u64::from(DNS_QUERY_STANDARD),
            pQueryCompletionCallback: Some(on_done),
            pQueryContext: context.cast_mut().cast(),
            ..Default::default()
        };
        // SAFETY: nothing else reads the request yet.
        unsafe { question.request.get().write(filled) };
        // SAFETY: the request, name, result and cancel handle live in `question`, of which
        // `on_done` holds a count.
        let status = unsafe {
            DnsQueryEx(
                question.request.get(),
                question.result.get(),
                question.cancel.get(),
            )
        };
        if status != DNS_REQUEST_PENDING {
            // Done already, and `on_done` will not be called.
            // SAFETY: takes back the count left for it.
            drop(unsafe { Arc::from_raw(context) });
            // SAFETY: the query is finished and this is its only reader.
            return unsafe { finish(status, question.result.get()) };
        }
        answer.recv_timeout(limit).unwrap_or_else(|_| {
            // SAFETY: the handle is the one this query filled in, still alive.
            unsafe { DnsCancelQuery(question.cancel.get()) };
            Err(ErrorKind::TimedOut.into())
        })
    }

    #[cfg(test)]
    mod tests {
        use super::*;
        use windows_sys::Win32::NetworkManagement::Dns::{DNS_A_DATA, DNS_PTR_DATAW};

        #[test]
        fn windows_answers_for_this_machine_without_a_network() {
            let found = resolve("localhost", Duration::from_secs(5)).unwrap();
            assert!(found.addresses.contains(&Ipv4Addr::LOCALHOST));
            assert!(
                found
                    .aliases
                    .iter()
                    .any(|name| name.eq_ignore_ascii_case("localhost"))
            );
        }

        #[test]
        fn a_lookup_given_up_at_once_fails_and_its_late_end_is_harmless() {
            assert!(resolve("given-up.invalid", Duration::ZERO).is_err());
            // Lets the completion land while the test still runs.
            std::thread::sleep(Duration::from_secs(1));
        }

        #[test]
        fn the_names_an_alias_leads_through_are_told() {
            let wide = |name: &str| name.encode_utf16().chain([0]).collect::<Vec<u16>>();
            let (mut shop, mut tracker) = (wide("shop.example"), wide("x.tracker.example"));
            let mut address = DNS_RECORDW {
                pName: tracker.as_mut_ptr(),
                wType: DNS_TYPE_A,
                ..Default::default()
            };
            address.Data.A = DNS_A_DATA {
                IpAddress: u32::from_ne_bytes([192, 0, 2, 1]),
            };
            let mut alias = DNS_RECORDW {
                pNext: &mut address,
                pName: shop.as_mut_ptr(),
                wType: DNS_TYPE_CNAME,
                ..Default::default()
            };
            alias.Data.CNAME = DNS_PTR_DATAW {
                pNameHost: tracker.as_mut_ptr(),
            };
            // SAFETY: a list of two records that outlive the call.
            let found = unsafe { read(&alias) };
            assert_eq!(found.addresses, [Ipv4Addr::new(192, 0, 2, 1)]);
            assert_eq!(
                found.aliases,
                ["shop.example", "x.tracker.example", "x.tracker.example"]
            );
        }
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
