use std::ffi::c_void;

use super::host;
use crate::clock::Timeval;

/// Darwin's `struct cmsghdr`.
#[derive(Clone, Copy)]
#[repr(C)]
struct DarwinControlHeader {
    len: u32,
    level: i32,
    kind: i32,
}

impl DarwinControlHeader {
    /// # Safety
    ///
    /// `at` is readable for one potentially unaligned header.
    unsafe fn read(at: *const u8) -> Self {
        unsafe { at.cast::<Self>().read_unaligned() }
    }

    /// # Safety
    ///
    /// `at` is writable for one potentially unaligned header.
    unsafe fn write(self, at: *mut u8) {
        unsafe { at.cast::<Self>().write_unaligned(self) }
    }
}

const DARWIN_HDR: usize = core::mem::size_of::<DarwinControlHeader>();
const _: () = assert!(DARWIN_HDR == 12);

/// Darwin's `CMSG_ALIGN`, which rounds to `sizeof(uint32_t)`.
fn darwin_align(len: usize) -> usize {
    len.next_multiple_of(4)
}

/// Darwin's `struct in_pktinfo`, the payload of its `IP_PKTINFO`.
#[repr(C)]
struct DarwinInPktinfo {
    interface: u32,
    local: [u8; 4],
    destination: [u8; 4],
}

/// Darwin's `struct in6_pktinfo`, the payload of its `IPV6_PKTINFO`.
#[repr(C)]
struct DarwinIn6Pktinfo {
    address: [u8; 16],
    interface: u32,
}

const IN_PKTINFO_LEN: usize = core::mem::size_of::<DarwinInPktinfo>();
const IN6_PKTINFO_LEN: usize = core::mem::size_of::<DarwinIn6Pktinfo>();
const _: () = assert!(IN_PKTINFO_LEN == 12 && IN6_PKTINFO_LEN == 20);

/// Darwin's `SOL_SOCKET`.
const DARWIN_SOL_SOCKET: i32 = 0xffff;

const DARWIN_IP_TOS: i32 = 3;
// Not reachable on a host with no `IP_PKTINFO` of its own, and still named:
// the point of this list is that it is the whole set Darwin can send.
#[allow(dead_code)]
const DARWIN_IP_PKTINFO: i32 = 26;
const DARWIN_IP_RECVTOS: i32 = 27;
const DARWIN_IP_RECVTTL: i32 = 24;
#[cfg(any(target_os = "linux", windows))]
const TTL_MESSAGE: i32 = libc::IP_TTL;
#[cfg(not(any(target_os = "linux", windows)))]
const TTL_MESSAGE: i32 = libc::IP_RECVTTL;
/// The arriving interface's `sockaddr_dl`.
const DARWIN_IP_RECVIF: i32 = 20;
/// The header's destination address on receive; on send, as
/// `IP_SENDSRCADDR`, the source address to use.
const DARWIN_IP_RECVDSTADDR: i32 = 7;
/// A `struct in_addr`, the payload of `IP_RECVDSTADDR`.
const IN_ADDR_LEN: usize = 4;
const DARWIN_IPV6_TCLASS: i32 = 36;
const DARWIN_IPV6_PKTINFO: i32 = 46;
/// RFC 2292's spelling, which a program built without `__APPLE_USE_RFC_3542`
/// both sets and looks for.
const DARWIN_IPV6_2292PKTINFO: i32 = 19;

const SCM_RIGHTS: i32 = 0x01;
/// Darwin's `SCM_TIMESTAMP`, which is this host's `SCM_CREDENTIALS`.
const DARWIN_SCM_TIMESTAMP: i32 = 0x02;

/// A `(level, type)` this module cannot convert, which the caller names.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub struct Untranslatable {
    pub level: i32,
    pub kind: i32,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ControlError {
    Malformed,
    Unsupported(Untranslatable),
}

/// One control message, as its header fields and the bytes of its payload.
struct Message {
    level: i32,
    kind: i32,
    payload: Vec<u8>,
}

/// The guest's control buffer as this host's, or the first message in it that
/// cannot be converted.
///
/// # Safety
///
/// `control` is `len` readable bytes, or is null with `len` zero.
pub unsafe fn to_host(control: *const c_void, len: u32) -> Result<Vec<u8>, ControlError> {
    let mut out = Vec::new();
    let mut at = 0usize;
    let len = len as usize;
    if len != 0 && len < DARWIN_HDR {
        return Err(ControlError::Malformed);
    }
    while at + DARWIN_HDR <= len {
        // SAFETY: the caller's bytes, read a header at a time and never past
        // the length they gave. Unaligned because a guest's control buffer is
        // only ever four-byte aligned.
        let header = unsafe { DarwinControlHeader::read(control.cast::<u8>().add(at)) };
        let message_len = header.len as usize;
        let level = header.level;
        let kind = header.kind;
        if message_len < DARWIN_HDR || message_len > len - at {
            return Err(ControlError::Malformed);
        }
        let payload_len = message_len - DARWIN_HDR;
        // SAFETY: the header and its payload are within the caller's buffer.
        let payload = unsafe {
            core::slice::from_raw_parts(control.cast::<u8>().add(at + DARWIN_HDR), payload_len)
        };
        if (level, kind, payload.len()) == (libc::IPPROTO_IP, DARWIN_IP_RECVDSTADDR, IN_ADDR_LEN) {
            let (host_kind, host_payload) =
                source_address(payload).map_err(ControlError::Unsupported)?;
            push_host(&mut out, level, host_kind, &host_payload);
            at += darwin_align(message_len);
            continue;
        }
        let host_kind = match (level, kind, payload.len()) {
            (DARWIN_SOL_SOCKET, SCM_RIGHTS, n) if !n.is_multiple_of(size_of::<i32>()) => {
                return Err(ControlError::Malformed);
            }
            (DARWIN_SOL_SOCKET, SCM_RIGHTS, _) => SCM_RIGHTS,
            (libc::IPPROTO_IP, DARWIN_IP_TOS, 1 | 4) => libc::IP_TOS,
            // A host with no `IP_PKTINFO` carries nothing in Darwin's `struct
            // in_pktinfo`, so the message is refused rather than rewritten
            // into a different shape.
            (libc::IPPROTO_IP, DARWIN_IP_PKTINFO, IN_PKTINFO_LEN) => {
                host::IP_PKTINFO.ok_or(ControlError::Unsupported(Untranslatable { level, kind }))?
            }
            (libc::IPPROTO_IPV6, DARWIN_IPV6_TCLASS, 4) => libc::IPV6_TCLASS,
            (libc::IPPROTO_IPV6, DARWIN_IPV6_PKTINFO, IN6_PKTINFO_LEN) => libc::IPV6_PKTINFO,
            _ => return Err(ControlError::Unsupported(Untranslatable { level, kind })),
        };
        let host_level = if level == DARWIN_SOL_SOCKET {
            libc::SOL_SOCKET
        } else {
            level
        };
        push_host(&mut out, host_level, host_kind, payload);
        at += darwin_align(message_len);
    }
    Ok(out)
}

/// Darwin's `IP_SENDSRCADDR` as this host says it: its own option where it
/// has one, otherwise an `IP_PKTINFO` whose `ipi_spec_dst` is the address,
/// which is the source Linux sends from.
fn source_address(address: &[u8]) -> Result<(i32, Vec<u8>), Untranslatable> {
    if let Some(kind) = host::IP_RECVDSTADDR {
        return Ok((kind, address.to_vec()));
    }
    let untranslatable = Untranslatable {
        level: libc::IPPROTO_IP,
        kind: DARWIN_IP_RECVDSTADDR,
    };
    let kind = host::IP_PKTINFO.ok_or(untranslatable)?;
    let mut info = vec![0u8; IN_PKTINFO_LEN];
    info[core::mem::offset_of!(DarwinInPktinfo, local)..][..IN_ADDR_LEN].copy_from_slice(address);
    Ok((kind, info))
}

/// Append one host control message with `payload`.
///
/// Laid out by the host's own `CMSG_*` arithmetic, which is not Darwin's: the
/// header, where the data starts and what the padding rounds to all differ.
fn push_host(out: &mut Vec<u8>, level: i32, kind: i32, payload: &[u8]) {
    // SAFETY: pure arithmetic on a length.
    let (data_at, len, space) = unsafe {
        (
            libc::CMSG_LEN(0) as usize,
            libc::CMSG_LEN(payload.len() as u32) as usize,
            libc::CMSG_SPACE(payload.len() as u32) as usize,
        )
    };
    let header = out.len();
    out.resize(header + space, 0);
    // SAFETY: a zeroed `cmsghdr` is valid.
    let mut value: libc::cmsghdr = unsafe { core::mem::zeroed() };
    value.cmsg_len = len as _;
    value.cmsg_level = level;
    value.cmsg_type = kind;
    // SAFETY: `space` bytes were just reserved, which holds the header. A byte
    // buffer provides no alignment guarantee, so write it unaligned.
    unsafe {
        out.as_mut_ptr()
            .add(header)
            .cast::<libc::cmsghdr>()
            .write_unaligned(value)
    };
    out[header + data_at..header + data_at + payload.len()].copy_from_slice(payload);
}

/// This host's control messages in Darwin's shape.
///
/// `None` for a message this module cannot convert; the caller decides what to
/// do with the rest, which for a received `SCM_RIGHTS` means closing the
/// descriptors rather than leaking them.
fn message_from_host(level: i32, kind: i32, payload: &[u8]) -> Option<Message> {
    match (level, kind) {
        (libc::SOL_SOCKET, SCM_RIGHTS) => Some(Message {
            level: DARWIN_SOL_SOCKET,
            kind: SCM_RIGHTS,
            payload: payload.to_vec(),
        }),
        (libc::SOL_SOCKET, libc::SCM_TIMESTAMP) => {
            // Darwin's `tv_usec` is a 32-bit `int` followed by four bytes of
            // padding; the host's width is whatever its `timeval` says.
            if payload.len() < core::mem::size_of::<libc::timeval>() {
                return None;
            }
            // SAFETY: a full `timeval` of readable bytes, just checked; read
            // unaligned because the payload is a byte buffer.
            let host = unsafe { payload.as_ptr().cast::<libc::timeval>().read_unaligned() };
            let mut darwin = vec![0u8; core::mem::size_of::<Timeval>()];
            // SAFETY: room for one Darwin `timeval`, written unaligned.
            unsafe { Timeval::from_host(host).write(darwin.as_mut_ptr().cast()) };
            Some(Message {
                level: DARWIN_SOL_SOCKET,
                kind: DARWIN_SCM_TIMESTAMP,
                payload: darwin,
            })
        }
        (libc::IPPROTO_IP, TTL_MESSAGE) => {
            // Linux reports an int, Darwin returns a single byte.
            let ttl = match payload {
                [ttl] => *ttl,
                bytes => u8::try_from(i32::from_ne_bytes(bytes.try_into().ok()?)).ok()?,
            };
            Some(Message {
                level,
                kind: DARWIN_IP_RECVTTL,
                payload: vec![ttl],
            })
        }
        (libc::IPPROTO_IP, host::IP_TOS_MESSAGE) if payload.len() == 1 => Some(Message {
            level,
            // Darwin receives IP_RECVTOS, not the IP_TOS used on send.
            kind: DARWIN_IP_RECVTOS,
            payload: payload.to_vec(),
        }),
        // As above; a host without the option has no message to recognise.
        (libc::IPPROTO_IP, host_kind)
            if payload.len() == IN_PKTINFO_LEN && host::IP_PKTINFO == Some(host_kind) =>
        {
            Some(Message {
                level,
                kind: DARWIN_IP_PKTINFO,
                payload: payload.to_vec(),
            })
        }
        (libc::IPPROTO_IP, host_kind) if host::IP_RECVIF == Some(host_kind) => Some(Message {
            level,
            kind: DARWIN_IP_RECVIF,
            payload: payload.to_vec(),
        }),
        (libc::IPPROTO_IP, host_kind)
            if payload.len() == IN_ADDR_LEN && host::IP_RECVDSTADDR == Some(host_kind) =>
        {
            Some(Message {
                level,
                kind: DARWIN_IP_RECVDSTADDR,
                payload: payload.to_vec(),
            })
        }
        (libc::IPPROTO_IPV6, host_kind)
            if payload.len() == IN6_PKTINFO_LEN && host::IPV6_2292PKTINFO == Some(host_kind) =>
        {
            Some(Message {
                level,
                kind: DARWIN_IPV6_2292PKTINFO,
                payload: payload.to_vec(),
            })
        }
        (libc::IPPROTO_IPV6, libc::IPV6_TCLASS) if payload.len() == 4 => Some(Message {
            level,
            kind: DARWIN_IPV6_TCLASS,
            payload: payload.to_vec(),
        }),
        (libc::IPPROTO_IPV6, libc::IPV6_PKTINFO) if payload.len() == IN6_PKTINFO_LEN => {
            Some(Message {
                level,
                kind: DARWIN_IPV6_PKTINFO,
                payload: payload.to_vec(),
            })
        }
        _ => None,
    }
}

/// What `fd`'s guest is owed for one host message: usually its one Darwin
/// counterpart, but on a host whose `IP_PKTINFO` stands in for Darwin's
/// `IP_RECVIF` too, whichever of the two the socket asked for.
#[cfg_attr(not(any(target_os = "linux", windows)), allow(unused_variables))]
fn messages_from_host(fd: i32, level: i32, kind: i32, payload: &[u8]) -> Vec<Message> {
    #[cfg(any(target_os = "linux", windows))]
    if (level, kind) == (libc::IPPROTO_IP, libc::IP_PKTINFO) && payload.len() == IN_PKTINFO_LEN {
        let wanted = super::sockopt::interface::wanted(fd);
        let mut out = Vec::new();
        if wanted.pktinfo {
            out.push(Message {
                level,
                kind: DARWIN_IP_PKTINFO,
                payload: payload.to_vec(),
            });
        }
        if wanted.recvif {
            // `ipi_ifindex` leads both hosts' `in_pktinfo`.
            let index = u32::from_ne_bytes(payload[..4].try_into().expect("checked length"));
            out.push(Message {
                level,
                kind: DARWIN_IP_RECVIF,
                payload: super::ifaddrs::link_of_index(index).unwrap_or_else(unnamed_link),
            });
        }
        if wanted.dstaddr {
            let at = core::mem::offset_of!(DarwinInPktinfo, destination);
            out.push(Message {
                level,
                kind: DARWIN_IP_RECVDSTADDR,
                payload: payload[at..at + IN_ADDR_LEN].to_vec(),
            });
        }
        return out;
    }
    message_from_host(level, kind, payload)
        .into_iter()
        .collect()
}

/// What xnu's `ip_savecontrol` reports for an interface it cannot name: a
/// `sockaddr_dl` that is only its header, with index zero.
#[cfg(any(target_os = "linux", windows))]
fn unnamed_link() -> Vec<u8> {
    /// `offsetof(struct sockaddr_dl, sdl_data)`.
    const HEADER_LEN: u8 = 8;
    /// Darwin's `AF_LINK`.
    const AF_LINK: u8 = 18;
    let mut link = vec![0u8; HEADER_LEN as usize];
    link[0] = HEADER_LEN;
    link[1] = AF_LINK;
    link
}

/// Close the descriptors a received `SCM_RIGHTS` carries.
///
/// The kernel has already installed them in this process, so a message that is
/// dropped - refused, or too large for the guest's buffer - leaks one
/// descriptor per entry unless they are closed here.
fn discard(level: i32, kind: i32, payload: &[u8]) {
    if (level, kind) != (libc::SOL_SOCKET, SCM_RIGHTS) {
        return;
    }
    for fd in payload.chunks_exact(4) {
        // SAFETY: a descriptor this process was just given and will not use.
        unsafe { libc::close(i32::from_ne_bytes(fd.try_into().unwrap())) };
    }
}

/// Write the control messages `host` received on `fd` into the guest's buffer.
///
/// Answers with the bytes written and whether anything was dropped, which the
/// caller reports as `MSG_CTRUNC` - the same thing the kernel says when a
/// control buffer was too small, and the only word this interface has for it.
///
/// # Safety
///
/// `host` is a `msghdr` a `recvmsg` has just filled in, and `control` is
/// `capacity` writable bytes or is null with `capacity` zero.
pub unsafe fn from_host(
    fd: i32,
    host: &libc::msghdr,
    control: *mut c_void,
    capacity: u32,
) -> (u32, bool) {
    let mut written = 0usize;
    let mut dropped = false;
    let capacity = capacity as usize;

    // SAFETY: the caller's guarantee; the walk is the kernel's own, which is
    // what bounds it to the `msg_controllen` the kernel wrote.
    let mut entry = unsafe { libc::CMSG_FIRSTHDR(host) };
    while !entry.is_null() {
        // SAFETY: an entry the walk produced, whose `cmsg_len` covers its data.
        let (level, kind, payload) = unsafe {
            let len = (*entry).cmsg_len as usize;
            (
                (*entry).cmsg_level,
                (*entry).cmsg_type,
                core::slice::from_raw_parts(
                    libc::CMSG_DATA(entry),
                    len.saturating_sub(libc::CMSG_LEN(0) as usize),
                ),
            )
        };
        let messages = messages_from_host(fd, level, kind, payload);
        if messages.is_empty() {
            discard(level, kind, payload);
            dropped = true;
        }
        for message in messages {
            let len = DARWIN_HDR + message.payload.len();
            if written + len > capacity {
                discard(level, kind, payload);
                dropped = true;
                continue;
            }
            // SAFETY: `len` bytes within the caller's capacity, just checked,
            // written at Darwin's offsets and unaligned because the guest's
            // buffer need only be four-byte aligned.
            unsafe {
                let at = control.cast::<u8>().add(written);
                DarwinControlHeader {
                    len: len as u32,
                    level: message.level,
                    kind: message.kind,
                }
                .write(at);
                core::ptr::copy_nonoverlapping(
                    message.payload.as_ptr(),
                    at.add(DARWIN_HDR),
                    message.payload.len(),
                );
            }
            // The padding is not written: it is not part of the message, and
            // the next one starting where the alignment says is the only
            // thing that depends on it.
            written = (written + darwin_align(len)).min(capacity);
        }
        entry = unsafe { libc::CMSG_NXTHDR(host, entry) };
    }
    (written as u32, dropped)
}

/// Room for the host's answer to a guest that reserved `capacity` bytes.
///
/// Each message grows by four bytes of header and up to four more of padding,
/// so the guest's own capacity is not enough to receive into.
pub fn host_capacity(capacity: u32) -> usize {
    capacity as usize * 2 + core::mem::size_of::<libc::cmsghdr>()
}

#[cfg(test)]
mod tests {
    use super::*;

    /// The first control message's header, read out of host bytes.
    fn host_header(host: &[u8]) -> libc::cmsghdr {
        assert!(host.len() >= core::mem::size_of::<libc::cmsghdr>());
        // SAFETY: a full header of readable bytes, read unaligned.
        unsafe { host.as_ptr().cast::<libc::cmsghdr>().read_unaligned() }
    }

    fn guest_message(level: i32, kind: i32, payload: &[u8]) -> Vec<u8> {
        let len = DARWIN_HDR + payload.len();
        let mut out = (len as u32).to_ne_bytes().to_vec();
        out.extend_from_slice(&level.to_ne_bytes());
        out.extend_from_slice(&kind.to_ne_bytes());
        out.extend_from_slice(payload);
        out.resize(darwin_align(len), 0);
        out
    }

    #[test]
    fn quic_control_messages_preserve_payloads_and_translate_types() {
        for (level, send_kind, recv_kind, host_kind, host_recv_kind, payload) in [
            (
                libc::IPPROTO_IP,
                DARWIN_IP_TOS,
                DARWIN_IP_RECVTOS,
                libc::IP_TOS,
                host::IP_TOS_MESSAGE,
                vec![3],
            ),
            // Not on every host; see `to_host`.
            (
                libc::IPPROTO_IP,
                DARWIN_IP_PKTINFO,
                DARWIN_IP_PKTINFO,
                host::IP_PKTINFO.unwrap_or(-1),
                host::IP_PKTINFO.unwrap_or(-1),
                vec![1, 0, 0, 0, 127, 0, 0, 1, 127, 0, 0, 2],
            ),
            (
                libc::IPPROTO_IPV6,
                DARWIN_IPV6_TCLASS,
                DARWIN_IPV6_TCLASS,
                libc::IPV6_TCLASS,
                libc::IPV6_TCLASS,
                3i32.to_ne_bytes().to_vec(),
            ),
            (
                libc::IPPROTO_IPV6,
                DARWIN_IPV6_PKTINFO,
                DARWIN_IPV6_PKTINFO,
                libc::IPV6_PKTINFO,
                libc::IPV6_PKTINFO,
                (0..20).collect(),
            ),
        ] {
            if host_kind < 0 {
                continue;
            }
            let guest = guest_message(level, send_kind, &payload);
            // SAFETY: guest is a complete control buffer.
            let host = unsafe { to_host(guest.as_ptr().cast(), guest.len() as u32) }.unwrap();
            let header = host_header(&host);
            assert_eq!((header.cmsg_level, header.cmsg_type), (level, host_kind));
            let data = unsafe { libc::CMSG_LEN(0) } as usize;
            assert_eq!(&host[data..data + payload.len()], payload);
            let received = message_from_host(level, host_recv_kind, &payload).unwrap();
            assert_eq!((received.level, received.kind), (level, recv_kind));
            assert_eq!(received.payload, payload);

            let short = guest_message(level, send_kind, &[]);
            // SAFETY: short is a complete header with an empty payload.
            assert!(unsafe { to_host(short.as_ptr().cast(), short.len() as u32) }.is_err());
            assert!(message_from_host(level, host_recv_kind, &[]).is_none());
        }
    }

    /// The host and guest option numbers for one address family, or `None`
    /// where this host cannot be asked for what the test needs: FreeBSD has no
    /// IPv4 `IP_PKTINFO`, so only the IPv6 half of this runs there.
    fn family_options(ipv6: bool) -> Option<(i32, i32, i32, i32, i32, i32)> {
        if ipv6 {
            return Some((
                libc::IPPROTO_IPV6,
                libc::IPV6_RECVTCLASS,
                libc::IPV6_RECVPKTINFO,
                DARWIN_IPV6_TCLASS,
                DARWIN_IPV6_TCLASS,
                DARWIN_IPV6_PKTINFO,
            ));
        }
        Some((
            libc::IPPROTO_IP,
            host::IP_RECVTOS,
            host::IP_PKTINFO?,
            DARWIN_IP_TOS,
            DARWIN_IP_RECVTOS,
            DARWIN_IP_PKTINFO,
        ))
    }

    #[cfg(unix)]
    #[test]
    fn udp_ecn_and_packet_info_reach_the_guest() {
        use libc::os::fd::AsRawFd;
        for ipv6 in [false, true] {
            let Some((level, recv_ecn, recv_info, send_kind, ecn_kind, info_kind)) =
                family_options(ipv6)
            else {
                continue;
            };
            let address = if ipv6 { "[::1]:0" } else { "127.0.0.1:0" };
            let receiver = std::net::UdpSocket::bind(address).unwrap();
            receiver
                .set_read_timeout(Some(std::time::Duration::from_secs(2)))
                .unwrap();
            let sender = std::net::UdpSocket::bind(address).unwrap();
            sender.connect(receiver.local_addr().unwrap()).unwrap();
            let enabled = 1i32;
            for option in [recv_ecn, recv_info] {
                // SAFETY: a live socket and a readable integer option.
                assert_eq!(
                    unsafe {
                        libc::setsockopt(
                            receiver.as_raw_fd(),
                            level,
                            option,
                            (&enabled as *const i32).cast(),
                            4,
                        )
                    },
                    0
                );
            }
            let guest = guest_message(level, send_kind, &3i32.to_ne_bytes());
            // SAFETY: all message buffers below are live for their respective calls.
            unsafe {
                let mut control = to_host(guest.as_ptr().cast(), guest.len() as u32).unwrap();
                let mut byte = 42u8;
                let mut iov = libc::iovec {
                    iov_base: (&mut byte as *mut u8).cast(),
                    iov_len: 1,
                };
                let mut msg: libc::msghdr = core::mem::zeroed();
                msg.msg_iov = &mut iov;
                msg.msg_iovlen = 1;
                msg.msg_control = control.as_mut_ptr().cast();
                msg.msg_controllen = control.len() as _;
                assert_eq!(libc::sendmsg(sender.as_raw_fd(), &msg, 0), 1);
                let mut incoming = vec![0u8; 256];
                msg.msg_control = incoming.as_mut_ptr().cast();
                msg.msg_controllen = incoming.len() as _;
                assert_eq!(libc::recvmsg(receiver.as_raw_fd(), &mut msg, 0), 1);
                let mut output = [0u8; 128];
                let (len, dropped) =
                    from_host(-1, &msg, output.as_mut_ptr().cast(), output.len() as u32);
                assert!(!dropped);
                let mut at = 0;
                let mut kinds = Vec::new();
                while at < len as usize {
                    let size = u32::from_ne_bytes(output[at..at + 4].try_into().unwrap()) as usize;
                    let kind = i32::from_ne_bytes(output[at + 8..at + 12].try_into().unwrap());
                    kinds.push(kind);
                    if kind == ecn_kind {
                        assert_eq!(output[at + 12], 3);
                    }
                    at += darwin_align(size);
                }
                assert!(kinds.contains(&ecn_kind));
                assert!(kinds.contains(&info_kind));
                let (_, dropped) = from_host(-1, &msg, output.as_mut_ptr().cast(), 12);
                assert!(dropped);
            }
        }
    }

    /// The Darwin control messages one loopback datagram arrives with, after
    /// the guest set `options` at `level` on the receiving socket.
    #[cfg(unix)]
    fn received_over_loopback(ipv6: bool, level: i32, options: &[i32]) -> Vec<(i32, Vec<u8>)> {
        use libc::os::fd::AsRawFd;
        let address = if ipv6 { "[::1]:0" } else { "127.0.0.1:0" };
        let receiver = std::net::UdpSocket::bind(address).unwrap();
        receiver
            .set_read_timeout(Some(std::time::Duration::from_secs(2)))
            .unwrap();
        let sender = std::net::UdpSocket::bind(address).unwrap();
        if options.contains(&DARWIN_IP_RECVTTL) {
            sender.set_ttl(37).unwrap();
        }
        let fd = receiver.as_raw_fd();
        let on = 1i32;
        for option in options {
            // SAFETY: a live socket and a readable `int`.
            let rc = unsafe {
                super::super::sockopt::setsockopt(fd, level, *option, (&raw const on).cast(), 4)
            };
            assert_eq!(rc, 0, "option {option}");
        }
        sender
            .send_to(b"x", receiver.local_addr().unwrap())
            .unwrap();
        let mut byte = 0u8;
        let mut incoming = vec![0u8; 256];
        let mut output = [0u8; 256];
        // SAFETY: every buffer is live for the calls that use it.
        let (len, dropped) = unsafe {
            let mut iov = libc::iovec {
                iov_base: (&raw mut byte).cast(),
                iov_len: 1,
            };
            let mut msg: libc::msghdr = core::mem::zeroed();
            msg.msg_iov = &mut iov;
            msg.msg_iovlen = 1;
            msg.msg_control = incoming.as_mut_ptr().cast();
            msg.msg_controllen = incoming.len() as _;
            assert_eq!(libc::recvmsg(fd, &mut msg, 0), 1);
            from_host(fd, &msg, output.as_mut_ptr().cast(), output.len() as u32)
        };
        assert!(!dropped);
        super::super::sockopt::forget(fd);
        let mut messages = Vec::new();
        let mut at = 0;
        while at < len as usize {
            let size = u32::from_ne_bytes(output[at..at + 4].try_into().unwrap()) as usize;
            let kind = i32::from_ne_bytes(output[at + 8..at + 12].try_into().unwrap());
            messages.push((kind, output[at + DARWIN_HDR..at + size].to_vec()));
            at += darwin_align(size);
        }
        messages
    }

    /// HTTP/3's UDP sockets ask which address each datagram was sent to.
    #[cfg(unix)]
    #[test]
    fn ip_recvdstaddr_gives_the_address_a_datagram_was_sent_to() {
        let messages = received_over_loopback(false, libc::IPPROTO_IP, &[DARWIN_IP_RECVDSTADDR]);
        assert_eq!(messages, [(DARWIN_IP_RECVDSTADDR, vec![127, 0, 0, 1])]);
    }

    /// The same number on send is `IP_SENDSRCADDR`, which picks the source.
    #[cfg(unix)]
    #[test]
    fn ip_sendsrcaddr_sends_from_the_address_given() {
        use libc::os::fd::AsRawFd;
        let receiver = std::net::UdpSocket::bind("127.0.0.1:0").unwrap();
        receiver
            .set_read_timeout(Some(std::time::Duration::from_secs(2)))
            .unwrap();
        let sender = std::net::UdpSocket::bind("0.0.0.0:0").unwrap();
        let source = [127, 0, 0, 1];
        let guest = guest_message(libc::IPPROTO_IP, DARWIN_IP_RECVDSTADDR, &source);
        // SAFETY: the guest's buffer, whole.
        let mut control = unsafe { to_host(guest.as_ptr().cast(), guest.len() as u32) }.unwrap();
        let std::net::SocketAddr::V4(to) = receiver.local_addr().unwrap() else {
            unreachable!()
        };
        // SAFETY: every buffer is live for the call.
        let sent = unsafe {
            let mut address: libc::sockaddr_in = core::mem::zeroed();
            address.sin_family = libc::AF_INET as _;
            address.sin_port = to.port().to_be();
            address.sin_addr.s_addr = u32::from_ne_bytes(to.ip().octets());
            #[cfg(not(any(target_os = "linux", windows)))]
            {
                address.sin_len = core::mem::size_of::<libc::sockaddr_in>() as u8;
            }
            let mut byte = b'x';
            let mut iov = libc::iovec {
                iov_base: (&raw mut byte).cast(),
                iov_len: 1,
            };
            let mut msg: libc::msghdr = core::mem::zeroed();
            msg.msg_name = (&raw mut address).cast();
            msg.msg_namelen = core::mem::size_of::<libc::sockaddr_in>() as _;
            msg.msg_iov = &mut iov;
            msg.msg_iovlen = 1;
            msg.msg_control = control.as_mut_ptr().cast();
            msg.msg_controllen = control.len() as _;
            libc::sendmsg(sender.as_raw_fd(), &msg, 0)
        };
        assert_eq!(sent, 1, "{}", std::io::Error::last_os_error());
        let mut byte = [0u8; 1];
        let (_, from) = receiver.recv_from(&mut byte).unwrap();
        assert_eq!(from.ip(), std::net::IpAddr::from(source));
    }

    /// libresolv's `recvmsg` is refused unless the arriving interface comes
    /// with every answer: `IP_RECVIF`'s `sockaddr_dl`, naming it.
    #[cfg(unix)]
    #[test]
    fn ip_recvif_names_the_interface_a_datagram_arrived_on() {
        /// Darwin's `IP_RECVIF` option and `AF_LINK`.
        const IP_RECVIF: i32 = 20;
        const AF_LINK: u8 = 18;
        let messages = received_over_loopback(false, libc::IPPROTO_IP, &[IP_RECVIF]);
        let kinds: Vec<i32> = messages.iter().map(|(k, _)| *k).collect();
        assert_eq!(kinds, [DARWIN_IP_RECVIF], "only what was asked for");
        let link = &messages[0].1;
        assert_eq!(link[0] as usize, link.len(), "sdl_len");
        assert_eq!(link[1], AF_LINK, "sdl_family");
        let index = u16::from_ne_bytes([link[2], link[3]]);
        let name = &link[8..8 + link[5] as usize];
        let mut expected = [0 as libc::c_char; libc::IF_NAMESIZE];
        // SAFETY: a buffer of `IF_NAMESIZE`, as `if_indextoname` wants.
        let named = unsafe { libc::if_indextoname(index as u32, expected.as_mut_ptr()) };
        assert!(!named.is_null(), "index {index} names an interface");
        // SAFETY: just filled in with a NUL-terminated name.
        let expected = unsafe { std::ffi::CStr::from_ptr(expected.as_ptr()) };
        assert_eq!(name, expected.to_bytes(), "sdl_data starts with the name");

        let both = received_over_loopback(false, libc::IPPROTO_IP, &[IP_RECVIF, DARWIN_IP_PKTINFO]);
        let mut kinds: Vec<i32> = both.iter().map(|(k, _)| *k).collect();
        kinds.sort();
        assert_eq!(kinds, [DARWIN_IP_RECVIF, DARWIN_IP_PKTINFO]);
    }

    /// RFC 2292's spelling of `IPV6_PKTINFO`, which libresolv also sets.
    #[cfg(unix)]
    #[test]
    fn rfc_2292_packet_info_arrives_under_its_own_number() {
        if host::IPV6_2292PKTINFO.is_none() {
            return;
        }
        let messages = received_over_loopback(true, libc::IPPROTO_IPV6, &[DARWIN_IPV6_2292PKTINFO]);
        assert_eq!(messages.len(), 1, "{messages:?}");
        assert_eq!(messages[0].0, DARWIN_IPV6_2292PKTINFO);
        assert_eq!(messages[0].1.len(), IN6_PKTINFO_LEN);
    }

    /// The claim the whole module rests on, as an assertion.
    #[test]
    fn the_guests_cmsghdr_is_not_the_hosts() {
        assert_eq!(DARWIN_HDR, 12);
        assert_eq!(darwin_align(13), 16);
        assert_eq!(darwin_align(20), 20);
        // The host's own arithmetic is the only authority on its layout; what
        // matters is that it is asked, not assumed equal to Darwin's.
        let space = unsafe { libc::CMSG_SPACE(0) } as usize;
        assert_eq!(space, unsafe { libc::CMSG_LEN(0) } as usize);
        assert!(space >= core::mem::size_of::<libc::cmsghdr>());
    }

    /// A type Darwin numbers and this host numbers differently is refused by
    /// number rather than converted into whatever it means here.
    #[test]
    fn a_type_this_module_cannot_convert_is_named_rather_than_guessed_at() {
        // Darwin's `SCM_CREDS`, whose payload is BSD's `struct cmsgcred` and
        // this host's 3 is `SCM_SECURITY`.
        let mut guest = [0u8; 16];
        guest[0..4].copy_from_slice(&16u32.to_ne_bytes());
        guest[4..8].copy_from_slice(&DARWIN_SOL_SOCKET.to_ne_bytes());
        guest[8..12].copy_from_slice(&3i32.to_ne_bytes());
        // SAFETY: sixteen readable bytes, and the length says sixteen.
        assert_eq!(
            unsafe { to_host(guest.as_ptr().cast(), 16) },
            Err(ControlError::Unsupported(Untranslatable {
                level: DARWIN_SOL_SOCKET,
                kind: 3
            }))
        );
    }

    /// A descriptor array converts into one this host's kernel will read: the
    /// header grows by four bytes and the payload does not move relative to it.
    #[test]
    fn a_descriptor_array_lands_where_this_hosts_kernel_looks_for_it() {
        let mut guest = [0u8; 20];
        guest[0..4].copy_from_slice(&16u32.to_ne_bytes());
        guest[4..8].copy_from_slice(&DARWIN_SOL_SOCKET.to_ne_bytes());
        guest[8..12].copy_from_slice(&SCM_RIGHTS.to_ne_bytes());
        guest[12..16].copy_from_slice(&7i32.to_ne_bytes());

        // SAFETY: sixteen readable bytes of a twenty-byte array.
        let host = unsafe { to_host(guest.as_ptr().cast(), 16) }.expect("SCM_RIGHTS converts");
        assert_eq!(host.len(), unsafe { libc::CMSG_SPACE(4) } as usize);
        let header = host_header(&host);
        assert_eq!(header.cmsg_len as usize, unsafe { libc::CMSG_LEN(4) }
            as usize);
        assert_eq!(header.cmsg_level, libc::SOL_SOCKET);
        assert_eq!(header.cmsg_type, SCM_RIGHTS);
        let data = unsafe { libc::CMSG_LEN(0) } as usize;
        assert_eq!(
            i32::from_ne_bytes(host[data..data + 4].try_into().unwrap()),
            7
        );
    }

    #[cfg(unix)]
    #[test]
    fn recvttl_reports_the_datagrams_ttl_as_one_byte() {
        assert_eq!(
            received_over_loopback(false, libc::IPPROTO_IP, &[DARWIN_IP_RECVTTL]),
            [(DARWIN_IP_RECVTTL, vec![37])]
        );
    }

    #[test]
    fn malformed_control_after_a_valid_entry_rejects_the_whole_message() {
        let mut data = guest_message(DARWIN_SOL_SOCKET, SCM_RIGHTS, &1i32.to_ne_bytes());
        data.extend(guest_message(DARWIN_SOL_SOCKET, SCM_RIGHTS, &[]));
        let end = data.len() - DARWIN_HDR;
        data[end..end + 4].copy_from_slice(&((DARWIN_HDR + 4) as u32).to_ne_bytes());
        assert_eq!(
            unsafe { to_host(data.as_ptr().cast(), data.len() as u32) },
            Err(ControlError::Malformed)
        );
    }
}
