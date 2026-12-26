//! The regular expressions of a sandbox profile, as sets of whole strings.
//!
//! A profile's pattern is searched for within a guest path. The kernel matches
//! host paths, so the pattern has to become the one that matches what follows a
//! mount: its derivative by the mount's guest path.

use std::fmt;

/// A set of bytes.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct Bytes([u64; 4]);

impl Bytes {
    const NONE: Bytes = Bytes([0; 4]);
    const ALL: Bytes = Bytes([u64::MAX; 4]);

    fn one(byte: u8) -> Bytes {
        let mut set = Bytes::NONE;
        set.insert(byte);
        set
    }

    fn insert(&mut self, byte: u8) {
        self.0[usize::from(byte / 64)] |= 1 << (byte % 64);
    }

    fn contains(self, byte: u8) -> bool {
        self.0[usize::from(byte / 64)] & (1 << (byte % 64)) != 0
    }

    fn complement(self) -> Bytes {
        Bytes(self.0.map(|word| !word))
    }
}

impl fmt::Debug for Bytes {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let mut out = Vec::new();
        write_set(*self, &mut out);
        f.write_str(&String::from_utf8_lossy(&out))
    }
}

/// A regular expression.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum Node {
    /// Matches nothing.
    Never,
    /// Matches the empty string.
    Empty,
    /// `^`
    Start,
    /// `$`
    End,
    Set(Bytes),
    Sequence(Vec<Node>),
    Any(Vec<Node>),
    Star(Box<Node>),
}

/// Why a pattern is refused.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Unsupported(pub &'static str);

/// The set of whole strings `pattern` is found in.
pub fn parse(pattern: &[u8]) -> Result<Node, Unsupported> {
    let mut parser = Parser { rest: pattern };
    let node = parser.alternatives()?;
    if !parser.rest.is_empty() {
        return Err(Unsupported("an unmatched `)`"));
    }
    whole(node)
}

struct Parser<'a> {
    rest: &'a [u8],
}

impl Parser<'_> {
    fn next(&mut self) -> Option<u8> {
        let (&byte, rest) = self.rest.split_first()?;
        self.rest = rest;
        Some(byte)
    }

    fn eat(&mut self, byte: u8) -> bool {
        let found = self.rest.first() == Some(&byte);
        if found {
            self.next();
        }
        found
    }

    fn alternatives(&mut self) -> Result<Node, Unsupported> {
        let mut branches = vec![self.sequence()?];
        while self.eat(b'|') {
            branches.push(self.sequence()?);
        }
        Ok(any(branches))
    }

    fn sequence(&mut self) -> Result<Node, Unsupported> {
        let mut parts = Vec::new();
        while !matches!(self.rest.first(), None | Some(b'|' | b')')) {
            parts.push(self.repeated()?);
        }
        Ok(sequence(parts))
    }

    fn repeated(&mut self) -> Result<Node, Unsupported> {
        let mut node = self.atom()?;
        while let Some(&quantifier @ (b'*' | b'+' | b'?')) = self.rest.first() {
            self.next();
            if anchored(&node) {
                return Err(Unsupported("a repeated anchor"));
            }
            node = match quantifier {
                b'*' => star(node),
                b'+' => sequence(vec![node.clone(), star(node)]),
                _ => any(vec![node, Node::Empty]),
            };
        }
        Ok(node)
    }

    fn atom(&mut self) -> Result<Node, Unsupported> {
        Ok(match self.next() {
            None => Node::Empty,
            Some(b'(') => {
                let node = self.alternatives()?;
                if !self.eat(b')') {
                    return Err(Unsupported("an unmatched `(`"));
                }
                node
            }
            Some(b'[') => Node::Set(self.class()?),
            Some(b'.') => Node::Set(Bytes::ALL),
            Some(b'^') => Node::Start,
            Some(b'$') => Node::End,
            Some(b'\\') => match self.next() {
                Some(byte) => Node::Set(Bytes::one(byte)),
                None => return Err(Unsupported("a trailing `\\`")),
            },
            // The host takes these in ways of its own.
            Some(b'*' | b'+' | b'?') => return Err(Unsupported("a quantifier of nothing")),
            Some(byte) => Node::Set(Bytes::one(byte)),
        })
    }

    /// What follows a `[`. A backslash is itself in here.
    fn class(&mut self) -> Result<Bytes, Unsupported> {
        const UNTERMINATED: Unsupported = Unsupported("an unterminated `[`");
        let negated = self.eat(b'^');
        let mut set = Bytes::NONE;
        let mut first = true;
        loop {
            let low = self.next().ok_or(UNTERMINATED)?;
            match low {
                b']' if !first => break,
                b'[' if matches!(self.rest.first(), Some(b':' | b'.' | b'=')) => {
                    self.named_class(&mut set)?;
                }
                _ if self.rest.first() == Some(&b'-') && self.rest.get(1) != Some(&b']') => {
                    self.next();
                    let high = self.next().ok_or(UNTERMINATED)?;
                    if high == b'[' || high < low {
                        return Err(Unsupported("a range out of order"));
                    }
                    (low..=high).for_each(|byte| set.insert(byte));
                }
                byte => set.insert(byte),
            }
            first = false;
        }
        Ok(if negated { set.complement() } else { set })
    }

    /// What follows the `[` of a `[:alpha:]`.
    fn named_class(&mut self, set: &mut Bytes) -> Result<(), Unsupported> {
        const UNKNOWN: Unsupported = Unsupported("an unknown character class");
        let end = self
            .rest
            .windows(2)
            .position(|pair| pair == b":]")
            .ok_or(UNKNOWN)?;
        let member: fn(&u8) -> bool = match self.rest.get(..end).ok_or(UNKNOWN)? {
            b":alnum" => u8::is_ascii_alphanumeric,
            b":alpha" => u8::is_ascii_alphabetic,
            b":blank" => |byte| matches!(byte, b' ' | b'\t'),
            b":cntrl" => u8::is_ascii_control,
            b":digit" => u8::is_ascii_digit,
            b":graph" => u8::is_ascii_graphic,
            b":lower" => u8::is_ascii_lowercase,
            b":print" => |byte| byte.is_ascii_graphic() || *byte == b' ',
            b":punct" => u8::is_ascii_punctuation,
            // Rust's `is_ascii_whitespace` leaves out the vertical tab.
            b":space" => |byte| matches!(byte, b' ' | b'\t'..=b'\r'),
            b":upper" => u8::is_ascii_uppercase,
            b":xdigit" => u8::is_ascii_hexdigit,
            _ => return Err(UNKNOWN),
        };
        (0..=u8::MAX)
            .filter(member)
            .for_each(|byte| set.insert(byte));
        self.rest = &self.rest[end + 2..];
        Ok(())
    }
}

fn anchored(node: &Node) -> bool {
    match node {
        Node::Start | Node::End => true,
        Node::Sequence(parts) | Node::Any(parts) => parts.iter().any(anchored),
        Node::Star(inner) => anchored(inner),
        Node::Never | Node::Empty | Node::Set(_) => false,
    }
}

pub fn anything() -> Node {
    star(Node::Set(Bytes::ALL))
}

/// Turn a searched-for pattern into the whole strings it is found in.
fn whole(node: Node) -> Result<Node, Unsupported> {
    let (tied, free) = split(node, &Node::Start, false);
    let node = any(vec![tied, sequence(vec![anything(), free])]);
    let (tied, free) = split(node, &Node::End, true);
    let node = any(vec![tied, sequence(vec![free, anything()])]);
    match anchored(&node) {
        true => Err(Unsupported("an anchor inside the pattern")),
        false => Ok(node),
    }
}

/// `node` as the alternatives that have `anchor` at their edge, with it taken
/// off, and those that do not. The edge is the last part when `last`.
fn split(node: Node, anchor: &Node, last: bool) -> (Node, Node) {
    match node {
        node if node == *anchor => (Node::Empty, Node::Never),
        Node::Any(branches) => {
            let (tied, free) = branches.into_iter().map(|b| split(b, anchor, last)).unzip();
            (any(tied), any(free))
        }
        Node::Sequence(mut parts) => {
            let edge = if last {
                parts.pop()
            } else {
                Some(parts.remove(0))
            };
            let (tied, free) = split(edge.unwrap_or(Node::Empty), anchor, last);
            let around = |edge: Node| {
                let mut parts = parts.clone();
                parts.insert(if last { parts.len() } else { 0 }, edge);
                sequence(parts)
            };
            (around(tied), around(free))
        }
        node => (Node::Never, node),
    }
}

/// `parts` one after another, in the one form equal patterns share.
pub fn sequence(parts: Vec<Node>) -> Node {
    let mut flat = Vec::with_capacity(parts.len());
    for part in parts {
        match part {
            Node::Never => return Node::Never,
            Node::Empty => {}
            Node::Sequence(inner) => flat.extend(inner),
            // `x*x*` is `x*`, and derivatives make many of them.
            part @ Node::Star(_) if flat.last() == Some(&part) => {}
            part => flat.push(part),
        }
    }
    match flat.len() {
        0 => Node::Empty,
        1 => flat.remove(0),
        _ => Node::Sequence(flat),
    }
}

/// Any one of `branches`, in the one form equal patterns share.
pub fn any(branches: Vec<Node>) -> Node {
    let mut flat = Vec::with_capacity(branches.len());
    let mut set = Bytes::NONE;
    for branch in branches {
        match branch {
            Node::Never => {}
            Node::Set(more) => (0..4).for_each(|i| set.0[i] |= more.0[i]),
            Node::Any(inner) => {
                for node in inner {
                    match node {
                        Node::Set(more) => (0..4).for_each(|i| set.0[i] |= more.0[i]),
                        node => flat.push(node),
                    }
                }
            }
            branch => flat.push(branch),
        }
    }
    if set != Bytes::NONE {
        flat.push(Node::Set(set));
    }
    if flat.contains(&anything()) {
        return anything();
    }
    flat.sort();
    flat.dedup();
    match flat.len() {
        0 => Node::Never,
        1 => flat.remove(0),
        _ => Node::Any(flat),
    }
}

pub fn star(node: Node) -> Node {
    match node {
        Node::Never | Node::Empty => Node::Empty,
        star @ Node::Star(_) => star,
        node => Node::Star(Box::new(node)),
    }
}

impl Node {
    pub fn literal(text: &[u8]) -> Node {
        sequence(
            text.iter()
                .map(|&byte| Node::Set(Bytes::one(byte)))
                .collect(),
        )
    }

    /// Whether the empty string is in the set.
    pub fn nullable(&self) -> bool {
        match self {
            Node::Empty | Node::Star(_) => true,
            Node::Never | Node::Set(_) | Node::Start | Node::End => false,
            Node::Sequence(parts) => parts.iter().all(Node::nullable),
            Node::Any(branches) => branches.iter().any(Node::nullable),
        }
    }

    /// What may follow `text` for the whole to be in the set.
    pub fn after(&self, text: &[u8]) -> Node {
        text.iter()
            .fold(self.clone(), |node, &byte| node.derivative(byte))
    }

    fn derivative(&self, byte: u8) -> Node {
        match self {
            Node::Set(set) if set.contains(byte) => Node::Empty,
            Node::Never | Node::Empty | Node::Set(_) | Node::Start | Node::End => Node::Never,
            Node::Star(inner) => sequence(vec![inner.derivative(byte), self.clone()]),
            Node::Any(branches) => any(branches.iter().map(|b| b.derivative(byte)).collect()),
            Node::Sequence(parts) => {
                let mut branches = Vec::new();
                for (at, part) in parts.iter().enumerate() {
                    let mut rest = vec![part.derivative(byte)];
                    rest.extend_from_slice(&parts[at + 1..]);
                    branches.push(sequence(rest));
                    if !part.nullable() {
                        break;
                    }
                }
                any(branches)
            }
        }
    }

    /// The pattern with every byte of the strings it matches written as `f`
    /// writes it.
    pub fn map_bytes(&self, f: &impl Fn(u8) -> Node) -> Node {
        let all = |nodes: &[Node]| nodes.iter().map(|n| n.map_bytes(f)).collect();
        match self {
            Node::Set(set) => any((1..=u8::MAX)
                .filter(|&byte| set.contains(byte))
                .map(f)
                .collect()),
            Node::Sequence(parts) => sequence(all(parts)),
            Node::Any(branches) => any(all(branches)),
            Node::Star(inner) => star(inner.map_bytes(f)),
            node => node.clone(),
        }
    }

    /// The pattern that finds exactly the strings of `prefix` and then this.
    pub fn pattern(&self, prefix: &[u8]) -> Vec<u8> {
        let mut out = vec![b'^'];
        prefix.iter().for_each(|&byte| write_byte(byte, &mut out));
        match self {
            Node::Any(_) => write_group(self, &mut out),
            node => write_node(node, &mut out),
        }
        out.push(b'$');
        out
    }
}

fn write_group(node: &Node, out: &mut Vec<u8>) {
    out.push(b'(');
    write_node(node, out);
    out.push(b')');
}

fn write_node(node: &Node, out: &mut Vec<u8>) {
    match node {
        Node::Empty => {}
        Node::Set(set) => write_set(*set, out),
        Node::Sequence(parts) => {
            for part in parts {
                match part {
                    Node::Any(_) => write_group(part, out),
                    part => write_node(part, out),
                }
            }
        }
        Node::Any(branches) => {
            for (at, branch) in branches.iter().enumerate() {
                if at != 0 {
                    out.push(b'|');
                }
                write_node(branch, out);
            }
        }
        Node::Star(inner) => {
            match **inner {
                Node::Set(_) => write_node(inner, out),
                _ => write_group(inner, out),
            }
            out.push(b'*');
        }
        Node::Never | Node::Start | Node::End => {
            unreachable!("only a pattern that matches something is written, without its anchors")
        }
    }
}

fn write_byte(byte: u8, out: &mut Vec<u8>) {
    if !byte.is_ascii_alphanumeric() && !matches!(byte, b'/' | b'_' | b'-') && byte.is_ascii() {
        out.push(b'\\');
    }
    out.push(byte);
}

/// `set` without its zero byte, which is in no string.
fn write_set(set: Bytes, out: &mut Vec<u8>) {
    if (1..=u8::MAX).all(|byte| set.contains(byte)) {
        out.push(b'.');
        return;
    }
    // Bytes a class gives a meaning of its own are written outside of it.
    let special = |byte: u8| matches!(byte, b'[' | b']' | b'^' | b'-' | b'\\');
    let mut ranges: Vec<(u8, u8)> = Vec::new();
    let mut apart = Vec::new();
    let mut byte = 1;
    while byte != 0 {
        if !set.contains(byte) {
            byte = byte.wrapping_add(1);
            continue;
        }
        let low = byte;
        let mut high = byte;
        while high != u8::MAX && set.contains(high + 1) {
            high += 1;
        }
        byte = high.wrapping_add(1);
        let (mut from, mut to) = (low, high);
        while special(from) && from < to {
            apart.push(from);
            from += 1;
        }
        while special(to) && from < to {
            apart.push(to);
            to -= 1;
        }
        match special(from) {
            true => apart.push(from),
            false => ranges.push((from, to)),
        }
    }
    if let ([(low, high)], []) = (ranges.as_slice(), apart.as_slice())
        && low == high
    {
        return write_byte(*low, out);
    }
    if let ([], [only]) = (ranges.as_slice(), apart.as_slice()) {
        return write_byte(*only, out);
    }
    if !apart.is_empty() {
        out.push(b'(');
        for byte in &apart {
            write_byte(*byte, out);
            out.push(b'|');
        }
    }
    if !ranges.is_empty() {
        out.push(b'[');
        for (low, high) in &ranges {
            out.push(*low);
            if low != high {
                out.extend([b'-', *high]);
            }
        }
        out.push(b']');
    }
    if !apart.is_empty() {
        if ranges.is_empty() {
            out.pop();
        }
        out.push(b')');
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn found(pattern: &str, text: &str) -> bool {
        parse(pattern.as_bytes())
            .unwrap()
            .after(text.as_bytes())
            .nullable()
    }

    /// Answers a Mac's own kernel gave.
    #[test]
    fn finds_what_the_kernel_finds() {
        for (pattern, text, expected) in [
            ("b", "abc", true),
            ("^b", "abc", false),
            ("^/a/", "/a/b", true),
            ("c$", "abc", true),
            ("b$", "abc", false),
            ("^a.c$", "a/c", true),
            ("^[^a]$", "/", true),
            ("(^|/)x($|/)", "a/x", true),
            ("(^|/)x($|/)", "ax", false),
            ("a|^b", "cb", false),
            ("^a{2}$", "a{2}", true),
            (r"^\d$", "d", true),
            ("^[]a]$", "]", true),
            (r"^[a\]$", r"\", true),
            ("^[[:alnum:]]+$", "a1", true),
            ("^a**$", "aa", true),
            ("^.$", "\u{e9}", false),
        ] {
            assert_eq!(found(pattern, text), expected, "{pattern} in {text}");
        }
    }

    #[test]
    fn refuses_an_anchor_that_is_not_at_the_edge() {
        for pattern in ["a^b", "a$b", "(a|b$)c", "(^a)*", "*a", "(a", "a)"] {
            assert!(parse(pattern.as_bytes()).is_err(), "{pattern}");
        }
    }

    #[test]
    fn a_derivative_matches_what_follows() {
        let node = parse(br"^/private/var/folders/[^/]+/[^/]+/T/").unwrap();
        let rest = node.after(b"/private");
        assert!(rest.after(b"/var/folders/a/b/T/c").nullable());
        assert!(!rest.after(b"/var/folders/a/T/c").nullable());
        assert_eq!(node.after(b"/dev"), Node::Never);
    }

    #[test]
    fn a_written_pattern_means_the_same() {
        for pattern in [
            r"^/a\.b[]^-]*(c|d|)$",
            "^[^/]+/x$",
            "/[A-Z_]+-[0-9]+",
            r"^[!-~]$",
            "(foo|bar)?baz$",
        ] {
            let node = parse(pattern.as_bytes()).unwrap();
            let again = parse(&node.pattern(b"")).unwrap();
            for text in [
                "", "/a.b", "/a.b^-]c", "/a.bcd", "a/x", "/a/x", "/A-1", "/A_-", "]", "[", "-",
                "foobaz", "bazz", "\\", " ",
            ] {
                assert_eq!(
                    node.after(text.as_bytes()).nullable(),
                    again.after(text.as_bytes()).nullable(),
                    "{pattern} in {text}"
                );
            }
        }
    }
}
