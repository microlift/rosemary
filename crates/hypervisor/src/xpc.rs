//! The sender's identity in launchd's XPC replies.
//!
//! launchd answers a lookup with the pid and exec count of whoever sent it,
//! from the request's audit trailer, and libxpc drops a reply that is not
//! for its own audit token. A guest child's requests leave from the
//! companion while its token is its stub's, so its replies are readdressed.

use crate::stub::AUDIT_TOKEN_WORDS;

type AuditToken = [u32; AUDIT_TOKEN_WORDS];

/// Indexes into an audit token, as `audit_token_to_pid` and
/// `audit_token_to_pidversion` read them.
const TOKEN_PID: usize = 5;
const TOKEN_PIDVERSION: usize = 7;

/// The id of an XPC pipe's reply message.
pub const PIPE_REPLY_ID: u32 = 0x2000_0000;
const MAGIC: &[u8] = b"CPX@\x05\0\0\0";

/// Serialized value types, from a top-level dictionary's entries.
const TYPE_NULL: u32 = 0x1000;
const TYPE_BOOL: u32 = 0x2000;
const TYPE_INT64: u32 = 0x3000;
const TYPE_UINT64: u32 = 0x4000;
const TYPE_DOUBLE: u32 = 0x5000;
const TYPE_DATE: u32 = 0x7000;
const TYPE_DATA: u32 = 0x8000;
const TYPE_STRING: u32 = 0x9000;
const TYPE_UUID: u32 = 0xa000;
const TYPE_MACH_SEND: u32 = 0xd000;
const TYPE_ARRAY: u32 = 0xe000;
const TYPE_DICTIONARY: u32 = 0xf000;

/// A container's size and count, after its type.
const CONTAINER_HEADER: usize = 8;
const ALIGN: usize = 4;

fn u32_at(b: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(b.get(at..at + 4)?.try_into().ok()?))
}

/// The bytes a value takes after its type word, or `None` for a type whose
/// size is not known here.
fn value_size(b: &[u8], ty: u32, at: usize) -> Option<usize> {
    Some(match ty {
        TYPE_NULL | TYPE_MACH_SEND => 0,
        TYPE_BOOL => 4,
        TYPE_INT64 | TYPE_UINT64 | TYPE_DOUBLE | TYPE_DATE => 8,
        TYPE_UUID => 16,
        TYPE_DATA | TYPE_STRING => 4 + (u32_at(b, at)? as usize).checked_next_multiple_of(ALIGN)?,
        TYPE_ARRAY | TYPE_DICTIONARY => 4 + u32_at(b, at)? as usize,
        _ => return None,
    })
}

/// Make a reply in `body` addressed to the process of token `from` one to
/// the process of token `to`. Anything else is left as it is.
pub fn readdress(body: &mut [u8], from: &AuditToken, to: &AuditToken) {
    let Some(start) = body.windows(MAGIC.len()).position(|w| w == MAGIC) else {
        return;
    };
    // Found while walking, replaced only if both are there and name `from`.
    let (mut pid, mut execcnt) = (None, None);
    let mut walk = || {
        let mut at = start + MAGIC.len();
        if u32_at(body, at)? != TYPE_DICTIONARY {
            return None;
        }
        let count = u32_at(body, at + 8)?;
        at += 4 + CONTAINER_HEADER;
        for _ in 0..count {
            let key = body.get(at..)?;
            let key = &key[..key.iter().position(|&b| b == 0)?];
            let value = at + (key.len() + 1).next_multiple_of(ALIGN);
            let ty = u32_at(body, value)?;
            match key {
                b"req_pid" if ty == TYPE_UINT64 => pid = Some(value + 4),
                b"rec_execcnt" if ty == TYPE_UINT64 => execcnt = Some(value + 4),
                _ => {}
            }
            at = value
                .checked_add(4)?
                .checked_add(value_size(body, ty, value + 4)?)?;
        }
        Some(())
    };
    walk();
    let (Some(pid), Some(execcnt)) = (pid, execcnt) else {
        return;
    };
    let fields = [(pid, TOKEN_PID), (execcnt, TOKEN_PIDVERSION)];
    let names_from = |&(at, word): &(usize, usize)| {
        body.get(at..at + 8) == Some(&u64::from(from[word]).to_le_bytes()[..])
    };
    if fields.iter().all(names_from) {
        for (at, word) in fields {
            body[at..at + 8].copy_from_slice(&u64::from(to[word]).to_le_bytes());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn token(pid: u32, pidversion: u32) -> AuditToken {
        let mut token = [0; AUDIT_TOKEN_WORDS];
        token[TOKEN_PID] = pid;
        token[TOKEN_PIDVERSION] = pidversion;
        token
    }

    /// A lookup's reply, with a string entry ahead of the identity.
    fn reply(pid: u64, execcnt: u64) -> Vec<u8> {
        let mut b = vec![0xaa; 16];
        b.extend(MAGIC);
        for v in [TYPE_DICTIONARY, 0, 4] {
            b.extend(v.to_le_bytes());
        }
        b.extend(b"name\0\0\0\0");
        b.extend(TYPE_STRING.to_le_bytes());
        b.extend(5u32.to_le_bytes());
        b.extend(b"port\0\0\0\0");
        for (key, value) in [(&b"rec_execcnt\0"[..], execcnt), (b"req_pid\0", pid)] {
            b.extend(key);
            b.extend(TYPE_UINT64.to_le_bytes());
            b.extend(value.to_le_bytes());
        }
        b.extend(b"port\0\0\0\0");
        b.extend(TYPE_MACH_SEND.to_le_bytes());
        b
    }

    #[test]
    fn a_reply_to_the_companion_becomes_one_to_the_child() {
        let mut body = reply(100, 7);
        readdress(&mut body, &token(100, 7), &token(200, 9));
        assert_eq!(body, reply(200, 9));
    }

    #[test]
    fn a_reply_to_another_process_is_left_alone() {
        let mut body = reply(101, 7);
        readdress(&mut body, &token(100, 7), &token(200, 9));
        assert_eq!(body, reply(101, 7));
    }

    #[test]
    fn a_truncated_reply_is_left_alone() {
        for len in 0..reply(100, 7).len() - 24 {
            let whole = reply(100, 7);
            let mut body = whole[..len].to_vec();
            readdress(&mut body, &token(100, 7), &token(200, 9));
            assert_eq!(body, whole[..len]);
        }
    }
}
