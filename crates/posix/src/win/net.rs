//! Name lookup and the machine's interfaces.

use std::ffi::{CStr, CString};

use windows_sys::Win32::NetworkManagement::IpHelper::{
    GAA_FLAG_SKIP_ANYCAST, GAA_FLAG_SKIP_DNS_SERVER, GAA_FLAG_SKIP_MULTICAST, GetAdaptersAddresses,
    IF_TYPE_PPP, IF_TYPE_SOFTWARE_LOOPBACK, IP_ADAPTER_ADDRESSES_LH, IP_ADAPTER_NO_MULTICAST,
};
use windows_sys::Win32::NetworkManagement::Ndis::IfOperStatusUp;
use windows_sys::Win32::Networking::WinSock as ws;

use super::errno::{Res, status};
use super::socket::raw;
use super::*;

/// A flag of Linux's and the same of Winsock's.
type Pairs = &'static [(c_int, u32)];

const LOOKUP: Pairs = &[
    (AI_PASSIVE, ws::AI_PASSIVE),
    (AI_CANONNAME, ws::AI_CANONNAME),
    (AI_NUMERICHOST, ws::AI_NUMERICHOST),
    (AI_NUMERICSERV, ws::AI_NUMERICSERV),
    (AI_V4MAPPED, ws::AI_V4MAPPED),
    (AI_ALL, ws::AI_ALL),
    (AI_ADDRCONFIG, ws::AI_ADDRCONFIG),
];

const NAMING: Pairs = &[
    (NI_NUMERICHOST, ws::NI_NUMERICHOST),
    (NI_NUMERICSERV, ws::NI_NUMERICSERV),
    (NI_NOFQDN, ws::NI_NOFQDN),
    (NI_NAMEREQD, ws::NI_NAMEREQD),
    (NI_DGRAM, ws::NI_DGRAM),
];

/// `flags` in Winsock's bits, or `None` for one it does not have.
fn translate(flags: c_int, pairs: Pairs) -> Option<u32> {
    let known = pairs.iter().fold(0, |known, (ours, _)| known | ours);
    (flags & !known == 0).then(|| {
        pairs
            .iter()
            .filter(|(ours, _)| flags & ours != 0)
            .fold(0, |out, (_, theirs)| out | theirs)
    })
}

fn lookup_error(code: i32) -> c_int {
    match code {
        0 => 0,
        ws::WSATRY_AGAIN => EAI_AGAIN,
        ws::WSAEINVAL => EAI_BADFLAGS,
        ws::WSANO_RECOVERY => EAI_FAIL,
        ws::WSAEAFNOSUPPORT => EAI_FAMILY,
        ws::WSA_NOT_ENOUGH_MEMORY => EAI_MEMORY,
        ws::WSANO_DATA => EAI_NODATA,
        ws::WSAHOST_NOT_FOUND => EAI_NONAME,
        ws::WSATYPE_NOT_FOUND => EAI_SERVICE,
        ws::WSAESOCKTNOSUPPORT => EAI_SOCKTYPE,
        _ => EAI_FAIL,
    }
}

/// A result, and what its pointers point to.
#[repr(C)]
struct Answer {
    info: addrinfo,
    address: Vec<u64>,
    name: Option<CString>,
}

pub unsafe extern "C" fn getaddrinfo(
    node: *const c_char,
    service: *const c_char,
    hints: *const addrinfo,
    out: *mut *mut addrinfo,
) -> c_int {
    super::socket::start();
    let mut wanted = ws::ADDRINFOA::default();
    // SAFETY: the caller's hints, or null.
    if let Some(hints) = unsafe { hints.as_ref() } {
        let Some(flags) = translate(hints.ai_flags, LOOKUP) else {
            return EAI_BADFLAGS;
        };
        wanted.ai_flags = flags as i32;
        wanted.ai_family = match super::socket::family_to_windows(hints.ai_family) {
            Ok(family) => family,
            Err(_) => return EAI_FAMILY,
        };
        wanted.ai_socktype = hints.ai_socktype;
        wanted.ai_protocol = hints.ai_protocol;
    }
    let mut found = std::ptr::null_mut();
    // SAFETY: the caller's strings, and structures of Winsock's own.
    let code = unsafe { ws::getaddrinfo(node.cast(), service.cast(), &wanted, &mut found) };
    if code != 0 {
        return lookup_error(code);
    }
    let mut first = std::ptr::null_mut();
    let mut last: *mut *mut addrinfo = &mut first;
    let mut at = found;
    // SAFETY: the list Winsock made, copied and then given back to it.
    unsafe {
        while let Some(info) = at.as_ref() {
            at = info.ai_next;
            let address = super::socket::from_windows(info.ai_addr, info.ai_addrlen);
            let (family, len) = (super::socket::family_of(&address), address.len());
            // An address with the alignment of a `sockaddr`.
            let mut words = vec![0u64; len.div_ceil(size_of::<u64>())];
            std::ptr::copy_nonoverlapping(address.as_ptr(), words.as_mut_ptr().cast(), len);
            let name = (!info.ai_canonname.is_null())
                .then(|| CStr::from_ptr(info.ai_canonname.cast()).to_owned());
            // Linux gives one answer for each kind of socket where Winsock leaves it
            // open.
            let kinds: &[(c_int, c_int)] = match (info.ai_socktype, info.ai_protocol) {
                (0, 0) => &[(SOCK_STREAM, IPPROTO_TCP), (SOCK_DGRAM, IPPROTO_UDP)],
                (SOCK_STREAM, 0) => &[(SOCK_STREAM, IPPROTO_TCP)],
                (SOCK_DGRAM, 0) => &[(SOCK_DGRAM, IPPROTO_UDP)],
                (kind, protocol) => &[(kind, protocol)],
            };
            for &(kind, protocol) in kinds {
                let mut answer = Box::new(Answer {
                    info: addrinfo {
                        ai_flags: 0,
                        ai_family: family.unwrap_or(AF_UNSPEC),
                        ai_socktype: kind,
                        ai_protocol: protocol,
                        ai_addrlen: len as socklen_t,
                        ai_addr: std::ptr::null_mut(),
                        ai_canonname: std::ptr::null_mut(),
                        ai_next: std::ptr::null_mut(),
                    },
                    address: words.clone(),
                    name: name.clone(),
                });
                answer.info.ai_addr = answer.address.as_mut_ptr().cast();
                answer.info.ai_canonname = answer
                    .name
                    .as_ref()
                    .map_or(std::ptr::null_mut(), |name| name.as_ptr().cast_mut());
                let answer = Box::into_raw(answer).cast::<addrinfo>();
                *last = answer;
                last = &raw mut (*answer).ai_next;
            }
        }
        ws::freeaddrinfo(found);
        *out = first;
    }
    0
}

pub unsafe extern "C" fn freeaddrinfo(mut list: *mut addrinfo) {
    while !list.is_null() {
        // SAFETY: a list `getaddrinfo` made, whose entries head an `Answer`.
        unsafe {
            let answer = Box::from_raw(list.cast::<Answer>());
            list = answer.info.ai_next;
        }
    }
}

pub unsafe extern "C" fn gai_strerror(code: c_int) -> *const c_char {
    match code {
        0 => c"Success",
        EAI_AGAIN => c"Temporary failure in name resolution",
        EAI_BADFLAGS => c"Bad value for ai_flags",
        EAI_FAIL => c"Non-recoverable failure in name resolution",
        EAI_FAMILY => c"ai_family not supported",
        EAI_MEMORY => c"Memory allocation failure",
        EAI_NODATA => c"No address associated with hostname",
        EAI_NONAME => c"Name or service not known",
        EAI_OVERFLOW => c"Argument buffer overflow",
        EAI_SERVICE => c"Servname not supported for ai_socktype",
        EAI_SOCKTYPE => c"ai_socktype not supported",
        EAI_SYSTEM => c"System error",
        _ => c"Unknown error",
    }
    .as_ptr()
}

/// Reads `text` as an address of `family`'s, in network order.
fn parse(family: c_int, text: &str) -> Res<Option<Vec<u8>>> {
    Ok(match family {
        AF_INET => text
            .parse::<std::net::Ipv4Addr>()
            .ok()
            .map(|address| address.octets().to_vec()),
        AF_INET6 => text
            .parse::<std::net::Ipv6Addr>()
            .ok()
            .map(|address| address.octets().to_vec()),
        _ => return Err(EAFNOSUPPORT),
    })
}

/// Writes the address of `family`'s at `bytes` as text.
///
/// # Safety
/// `bytes` must have as many bytes as the family's addresses.
unsafe fn show(family: c_int, bytes: *const c_void) -> Res<String> {
    // SAFETY: the caller's promise.
    unsafe {
        Ok(match family {
            AF_INET => std::net::Ipv4Addr::from(bytes.cast::<[u8; 4]>().read()).to_string(),
            AF_INET6 => std::net::Ipv6Addr::from(bytes.cast::<[u8; 16]>().read()).to_string(),
            _ => return Err(EAFNOSUPPORT),
        })
    }
}

pub unsafe extern "C" fn inet_pton(family: c_int, text: *const c_char, out: *mut c_void) -> c_int {
    // SAFETY: the caller's string.
    let text = unsafe { CStr::from_ptr(text) }.to_string_lossy();
    let parsed = parse(family, &text).map(|bytes| match bytes {
        Some(bytes) => {
            // SAFETY: the caller's object, large enough for the family's address.
            unsafe { std::ptr::copy_nonoverlapping(bytes.as_ptr(), out.cast(), bytes.len()) };
            1
        }
        None => 0,
    });
    super::errno::returning(parsed, -1)
}

pub unsafe extern "C" fn inet_ntop(
    family: c_int,
    address: *const c_void,
    out: *mut c_char,
    size: socklen_t,
) -> *const c_char {
    // SAFETY: the caller's address and buffer.
    let shown = unsafe { show(family, address) }.and_then(|text| {
        if text.len() >= size as usize {
            return Err(ENOSPC);
        }
        // SAFETY: measured above, and a terminator after it.
        unsafe {
            std::ptr::copy_nonoverlapping(text.as_ptr().cast(), out, text.len());
            out.add(text.len()).write(0);
        }
        Ok(out.cast_const())
    });
    super::errno::returning(shown, std::ptr::null())
}

/// A `hostent`, and what its pointers point to.
struct Host {
    entry: hostent,
    _name: CString,
    _addresses: Vec<Vec<u8>>,
    _list: Vec<*mut c_char>,
}

/// Keeps the answer until this thread asks again, as the C library's static one is.
fn answer(name: CString, family: c_int, addresses: Vec<Vec<u8>>) -> *mut hostent {
    thread_local! {
        static LAST: std::cell::RefCell<Option<Box<Host>>> = const { std::cell::RefCell::new(None) };
    }
    /// A list with nothing in it but its end.
    static NO_ALIASES: std::sync::atomic::AtomicPtr<c_char> =
        std::sync::atomic::AtomicPtr::new(std::ptr::null_mut());
    let mut list: Vec<*mut c_char> = addresses
        .iter()
        .map(|address| address.as_ptr().cast_mut().cast())
        .collect();
    list.push(std::ptr::null_mut());
    let mut host = Box::new(Host {
        entry: hostent {
            h_name: name.as_ptr().cast_mut(),
            h_aliases: NO_ALIASES.as_ptr(),
            h_addrtype: family,
            h_length: addresses.first().map_or(0, Vec::len) as c_int,
            h_addr_list: list.as_mut_ptr(),
        },
        _name: name,
        _addresses: addresses,
        _list: list,
    });
    let entry: *mut hostent = &mut host.entry;
    LAST.set(Some(host));
    entry
}

pub unsafe extern "C" fn gethostbyname2(name: *const c_char, family: c_int) -> *mut hostent {
    // SAFETY: zero is a valid `addrinfo`, which asks for nothing.
    let mut hints: addrinfo = unsafe { std::mem::zeroed() };
    hints.ai_family = family;
    hints.ai_socktype = SOCK_STREAM;
    hints.ai_flags = AI_CANONNAME;
    let mut found = std::ptr::null_mut();
    // SAFETY: the caller's string, and structures of this function's own.
    unsafe {
        if getaddrinfo(name, std::ptr::null(), &hints, &mut found) != 0 {
            return std::ptr::null_mut();
        }
        let mut canonical = CStr::from_ptr(name).to_owned();
        let mut addresses = Vec::new();
        let mut at = found;
        while let Some(info) = at.as_ref() {
            at = info.ai_next;
            if !info.ai_canonname.is_null() {
                canonical = CStr::from_ptr(info.ai_canonname).to_owned();
            }
            addresses.push(match info.ai_family {
                AF_INET => {
                    let address = &(*info.ai_addr.cast::<sockaddr_in>()).sin_addr;
                    address.s_addr.to_ne_bytes().to_vec()
                }
                _ => (*info.ai_addr.cast::<sockaddr_in6>())
                    .sin6_addr
                    .s6_addr
                    .to_vec(),
            });
        }
        freeaddrinfo(found);
        answer(canonical, family, addresses)
    }
}

pub unsafe extern "C" fn gethostbyname(name: *const c_char) -> *mut hostent {
    // SAFETY: the caller's string.
    unsafe { gethostbyname2(name, AF_INET) }
}

/// `NI_MAXHOST`: the longest name in the DNS, and a terminator.
const NAME_MAX_DNS: usize = 1025;

pub unsafe extern "C" fn gethostbyaddr(
    address: *const c_void,
    len: socklen_t,
    family: c_int,
) -> *mut hostent {
    // SAFETY: the caller's address, whose length says it is what its family has, and
    // structures of this function's own.
    unsafe {
        let mut name = [0 as c_char; NAME_MAX_DNS];
        let mut ask = |at: *const sockaddr, size: usize| {
            getnameinfo(
                at,
                size as socklen_t,
                name.as_mut_ptr(),
                name.len() as socklen_t,
                std::ptr::null_mut(),
                0,
                NI_NAMEREQD,
            )
        };
        let code = match (family, len) {
            (AF_INET, 4) => {
                let mut at: sockaddr_in = std::mem::zeroed();
                at.sin_family = AF_INET as sa_family_t;
                at.sin_addr.s_addr = address.cast::<u32>().read_unaligned();
                ask((&raw const at).cast(), size_of::<sockaddr_in>())
            }
            (AF_INET6, 16) => {
                let mut at: sockaddr_in6 = std::mem::zeroed();
                at.sin6_family = AF_INET6 as sa_family_t;
                at.sin6_addr.s6_addr = address.cast::<[u8; 16]>().read();
                ask((&raw const at).cast(), size_of::<sockaddr_in6>())
            }
            _ => return std::ptr::null_mut(),
        };
        if code != 0 {
            return std::ptr::null_mut();
        }
        let bytes = std::slice::from_raw_parts(address.cast::<u8>(), len as usize);
        answer(
            CStr::from_ptr(name.as_ptr()).to_owned(),
            family,
            vec![bytes.to_vec()],
        )
    }
}

pub unsafe extern "C" fn getnameinfo(
    address: *const sockaddr,
    len: socklen_t,
    host: *mut c_char,
    host_len: socklen_t,
    service: *mut c_char,
    service_len: socklen_t,
    flags: c_int,
) -> c_int {
    super::socket::start();
    let Some(flags) = translate(flags, NAMING) else {
        return EAI_BADFLAGS;
    };
    // SAFETY: the caller's address and buffers, with their lengths.
    unsafe {
        let Ok(address) =
            super::fd::bytes(address.cast(), len as usize).and_then(super::socket::to_windows)
        else {
            return EAI_FAMILY;
        };
        lookup_error(ws::getnameinfo(
            address.as_ptr().cast(),
            address.len() as i32,
            host.cast(),
            host_len,
            service.cast(),
            service_len,
            flags as i32,
        ))
    }
}

/// One of the machine's interfaces.
#[derive(Clone, Debug)]
pub struct Interface {
    pub index: u32,
    pub name: String,
    pub flags: c_int,
    pub hardware: Vec<u8>,
    pub mtu: u32,
    /// Addresses as Linux's `sockaddr`s, each with the length of its prefix.
    pub addresses: Vec<(Vec<u8>, u8)>,
}

/// The interfaces, named as Linux would: `lo`, and the rest by kind and number.
pub fn interfaces() -> Vec<Interface> {
    const SKIP: u32 = GAA_FLAG_SKIP_ANYCAST | GAA_FLAG_SKIP_MULTICAST | GAA_FLAG_SKIP_DNS_SERVER;
    let mut buffer: Vec<u64> = vec![0; 4096];
    let found = loop {
        let mut size = size_of_val(&buffer[..]) as u32;
        let list = buffer.as_mut_ptr().cast::<IP_ADAPTER_ADDRESSES_LH>();
        // SAFETY: an aligned buffer with its size.
        let code = unsafe {
            GetAdaptersAddresses(
                u32::from(ws::AF_UNSPEC),
                SKIP,
                std::ptr::null(),
                list,
                &mut size,
            )
        };
        match code {
            0 => break list,
            windows_sys::Win32::Foundation::ERROR_BUFFER_OVERFLOW => {
                buffer = vec![0; (size as usize).div_ceil(size_of::<u64>())];
            }
            _ => return Vec::new(),
        }
    };
    let mut out = Vec::new();
    let (mut ethernet, mut loopback) = (0, 0);
    let mut at = found;
    // SAFETY: the list just written, all of it within `buffer`.
    unsafe {
        while let Some(adapter) = at.as_ref() {
            at = adapter.Next;
            let mut flags = 0;
            if adapter.OperStatus == IfOperStatusUp {
                flags |= IFF_UP | IFF_RUNNING | IFF_LOWER_UP;
            }
            let numbered = |stem: &str, next: &mut u32| {
                let name = format!("{stem}{next}");
                *next += 1;
                name
            };
            let name = match adapter.IfType {
                IF_TYPE_SOFTWARE_LOOPBACK => {
                    flags |= IFF_LOOPBACK;
                    loopback += 1;
                    match loopback {
                        1 => "lo".into(),
                        n => format!("lo{}", n - 1),
                    }
                }
                IF_TYPE_PPP => {
                    flags |= IFF_POINTOPOINT;
                    numbered("ppp", &mut ethernet)
                }
                _ => {
                    flags |= IFF_BROADCAST;
                    numbered("eth", &mut ethernet)
                }
            };
            if adapter.Anonymous2.Flags & IP_ADAPTER_NO_MULTICAST == 0 && flags & IFF_LOOPBACK == 0
            {
                flags |= IFF_MULTICAST;
            }
            let mut addresses = Vec::new();
            let mut unicast = adapter.FirstUnicastAddress;
            while let Some(address) = unicast.as_ref() {
                unicast = address.Next;
                let socket = &address.Address;
                let bytes = super::socket::from_windows(
                    socket.lpSockaddr,
                    socket.iSockaddrLength.max(0) as usize,
                );
                addresses.push((bytes, address.OnLinkPrefixLength));
            }
            let len = (adapter.PhysicalAddressLength as usize).min(adapter.PhysicalAddress.len());
            out.push(Interface {
                index: match adapter.Anonymous1.Anonymous.IfIndex {
                    0 => adapter.Ipv6IfIndex,
                    index => index,
                },
                name,
                flags,
                hardware: adapter.PhysicalAddress[..len].to_vec(),
                mtu: adapter.Mtu,
                addresses,
            });
        }
    }
    out
}

/// The netmask with `prefix` bits set, in `address`'s family.
fn netmask(address: &[u8], prefix: u8) -> Vec<u8> {
    let mut mask = vec![0; address.len()];
    let Some(family) = address.first_chunk::<2>() else {
        return mask;
    };
    mask[..2].copy_from_slice(family);
    let range = match super::socket::family_of(address) {
        Ok(AF_INET) => 4..8,
        Ok(AF_INET6) => 8..24,
        _ => return mask,
    };
    for (i, byte) in mask[range].iter_mut().enumerate() {
        let bits = usize::from(prefix).saturating_sub(i * 8).min(8);
        *byte = !(0xffu16 >> bits) as u8;
    }
    mask
}

/// The address every host of `address`'s network listens to.
fn broadcast(address: &[u8], mask: &[u8]) -> Vec<u8> {
    let mut out = address.to_vec();
    for (byte, mask) in out.iter_mut().zip(mask).skip(4).take(4) {
        *byte |= !mask;
    }
    out
}

#[repr(C)]
struct Listed {
    info: ifaddrs,
    name: CString,
    addresses: [Vec<u64>; 3],
}

pub unsafe extern "C" fn getifaddrs(out: *mut *mut ifaddrs) -> c_int {
    let mut first = std::ptr::null_mut();
    let mut last: *mut *mut ifaddrs = &mut first;
    let mut push = |interface: &Interface, addresses: [Vec<u8>; 3]| {
        let mut listed = Box::new(Listed {
            // SAFETY: integers and pointers, for which zero is a value.
            info: unsafe { std::mem::zeroed() },
            name: CString::new(interface.name.as_str()).unwrap_or_default(),
            addresses: addresses.map(|bytes| {
                bytes
                    .chunks(size_of::<u64>())
                    .map(|chunk| {
                        let mut word = [0; size_of::<u64>()];
                        word[..chunk.len()].copy_from_slice(chunk);
                        u64::from_ne_bytes(word)
                    })
                    .collect()
            }),
        });
        listed.info.ifa_name = listed.name.as_ptr().cast_mut();
        listed.info.ifa_flags = interface.flags as c_uint;
        let [address, mask, other] =
            listed
                .addresses
                .each_mut()
                .map(|words| match words.is_empty() {
                    true => std::ptr::null_mut(),
                    false => words.as_mut_ptr().cast(),
                });
        listed.info.ifa_addr = address;
        listed.info.ifa_netmask = mask;
        listed.info.ifa_ifu = other;
        let listed = Box::into_raw(listed).cast::<ifaddrs>();
        // SAFETY: the end of the list so far.
        unsafe {
            *last = listed;
            last = &raw mut (*listed).ifa_next;
        }
    };
    let interfaces = interfaces();
    /// The type of hardware an interface is, from `<net/if_arp.h>`.
    const ARPHRD_ETHER: u16 = 1;
    const ARPHRD_LOOPBACK: u16 = 772;
    for interface in &interfaces {
        let mut link = sockaddr_ll {
            sll_family: AF_PACKET as c_ushort,
            sll_protocol: 0,
            sll_ifindex: interface.index as c_int,
            sll_hatype: match interface.flags & IFF_LOOPBACK {
                0 => ARPHRD_ETHER,
                _ => ARPHRD_LOOPBACK,
            },
            sll_pkttype: 0,
            sll_halen: interface.hardware.len() as c_uchar,
            sll_addr: [0; 8],
        };
        for (to, from) in link.sll_addr.iter_mut().zip(&interface.hardware) {
            *to = *from;
        }
        push(interface, [raw(&link), Vec::new(), Vec::new()]);
    }
    for interface in &interfaces {
        for (address, prefix) in &interface.addresses {
            let mask = netmask(address, *prefix);
            let ipv4 = super::socket::family_of(address) == Ok(AF_INET);
            let other = match ipv4 && interface.flags & IFF_BROADCAST != 0 {
                true => broadcast(address, &mask),
                false => Vec::new(),
            };
            push(interface, [address.clone(), mask, other]);
        }
    }
    // SAFETY: the caller's object.
    unsafe { *out = first };
    0
}

pub unsafe extern "C" fn freeifaddrs(mut list: *mut ifaddrs) {
    while !list.is_null() {
        // SAFETY: a list `getifaddrs` made, whose entries head a `Listed`.
        unsafe {
            let listed = Box::from_raw(list.cast::<Listed>());
            list = listed.info.ifa_next;
        }
    }
}

pub unsafe extern "C" fn if_nametoindex(name: *const c_char) -> c_uint {
    // SAFETY: the caller's NUL-terminated name.
    let name = unsafe { CStr::from_ptr(name) }.to_bytes();
    let found: Res<c_uint> = interfaces()
        .into_iter()
        .find(|interface| interface.name.as_bytes() == name)
        .map(|interface| interface.index)
        .ok_or(ENODEV);
    super::errno::returning(found, 0)
}

pub unsafe extern "C" fn if_indextoname(index: c_uint, out: *mut c_char) -> *mut c_char {
    let result = interfaces()
        .into_iter()
        .find(|interface| interface.index == index)
        .ok_or(ENXIO)
        // SAFETY: the caller's `IFNAMSIZ` bytes.
        .and_then(|interface| unsafe {
            super::path::copy_out(interface.name.as_bytes(), out, IFNAMSIZ)
        });
    match status(result) {
        0 => out,
        _ => std::ptr::null_mut(),
    }
}

pub const IPPROTO_UDP: c_int = 17;

pub unsafe extern "C" fn gethostname(out: *mut c_char, size: size_t) -> c_int {
    let name = super::system::host_name();
    // SAFETY: the caller's buffer.
    status(unsafe { super::path::copy_out(name.as_bytes(), out, size) }.map_err(|_| ENAMETOOLONG))
}

pub unsafe extern "C" fn setservent(_: c_int) {}

pub unsafe extern "C" fn endservent() {}

/// Windows looks a service up by name or number, and lists none.
pub unsafe extern "C" fn getservent() -> *mut c_void {
    std::ptr::null_mut()
}

/// An address in the forms BSD reads: one to four numbers, of which the last fills
/// what the others leave, each decimal, octal or hexadecimal.
fn loose_address(text: &str) -> Option<u32> {
    // What follows a space is the caller's.
    let text = text.split_ascii_whitespace().next()?;
    let parts: Vec<u32> = text
        .split('.')
        .map(|part| {
            let (digits, radix) = match part.strip_prefix("0x").or(part.strip_prefix("0X")) {
                Some(rest) => (rest, 16),
                None if part.len() > 1 && part.starts_with('0') => (&part[1..], 8),
                None => (part, 10),
            };
            digits
                .bytes()
                .all(|b| b.is_ascii_alphanumeric())
                .then(|| u32::from_str_radix(digits, radix).ok())?
        })
        .collect::<Option<_>>()?;
    let (&last, before) = parts.split_last()?;
    if before.len() > 3 || before.iter().any(|&part| part > 0xff) {
        return None;
    }
    let left = 32 - 8 * before.len() as u32;
    if left < 32 && last >> left != 0 {
        return None;
    }
    let high = before.iter().fold(0, |high, part| high << 8 | part);
    Some(high.checked_shl(left).unwrap_or(0) | last)
}

pub unsafe extern "C" fn inet_aton(text: *const c_char, out: *mut in_addr) -> c_int {
    // SAFETY: the caller's string and object.
    unsafe {
        match loose_address(&CStr::from_ptr(text).to_string_lossy()) {
            Some(address) => {
                if let Some(out) = out.as_mut() {
                    out.s_addr = address.to_be();
                }
                1
            }
            None => 0,
        }
    }
}

pub unsafe extern "C" fn inet_addr(text: *const c_char) -> in_addr_t {
    let mut out = in_addr { s_addr: !0 };
    // SAFETY: the caller's string; `out` stays as it is if it is not an address.
    unsafe { inet_aton(text, &mut out) };
    out.s_addr
}

/// A one-member structure, which travels as its member.
pub unsafe extern "C" fn inet_ntoa(address: in_addr) -> *mut c_char {
    thread_local! {
        static TEXT: std::cell::UnsafeCell<[c_char; 16]> =
            const { std::cell::UnsafeCell::new([0; 16]) };
    }
    TEXT.with(|text| {
        let out = text.get().cast::<c_char>();
        // SAFETY: the address, and this thread's text, long enough for any.
        unsafe { inet_ntop(AF_INET, (&raw const address).cast(), out, 16) };
        out
    })
}

#[repr(C)]
#[derive(Clone, Copy, Debug)]
pub struct if_nameindex_t {
    pub if_index: c_uint,
    pub if_name: *mut c_char,
}

pub unsafe extern "C" fn if_nameindex() -> *mut if_nameindex_t {
    let mut list: Vec<if_nameindex_t> = interfaces()
        .into_iter()
        .map(|interface| if_nameindex_t {
            if_index: interface.index,
            if_name: CString::new(interface.name).unwrap_or_default().into_raw(),
        })
        .collect();
    list.push(if_nameindex_t {
        if_index: 0,
        if_name: std::ptr::null_mut(),
    });
    Box::into_raw(list.into_boxed_slice()).cast()
}

pub unsafe extern "C" fn if_freenameindex(list: *mut if_nameindex_t) {
    // SAFETY: a list the function above made, which ends at the entry without a name.
    unsafe {
        let mut len = 0;
        while !(*list.add(len)).if_name.is_null() {
            drop(CString::from_raw((*list.add(len)).if_name));
            len += 1;
        }
        drop(Box::from_raw(std::ptr::slice_from_raw_parts_mut(
            list,
            len + 1,
        )));
    }
}
