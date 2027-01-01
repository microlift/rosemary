//! Method and block type encodings, down to what a message sent from one
//! runtime to the other has to convert.

#[derive(Clone, Debug, PartialEq)]
pub enum Type {
    Void,
    /// An object, with its class or `<protocol>` where the encoding names one.
    Object(Option<String>),
    /// A block, with its signature where the encoding carries one.
    Block(Option<Box<Signature>>),
    Selector,
    Bool,
    /// An integer of this many bytes.
    Integer {
        bytes: u8,
        signed: bool,
    },
    Double,
    /// A structure of two doubles: `CGPoint` or `CGSize`.
    Pair,
    /// Anything not carried across, by its encoding.
    Unsupported(String),
}

impl Type {
    fn encode(&self) -> &str {
        match self {
            Type::Void => "v",
            Type::Object(_) => "@",
            Type::Block(_) => "@?",
            Type::Selector => ":",
            Type::Bool => "B",
            Type::Integer { bytes, signed } => match (bytes, signed) {
                (1, true) => "c",
                (1, false) => "C",
                (2, true) => "s",
                (2, false) => "S",
                (4, true) => "i",
                (4, false) => "I",
                (_, true) => "q",
                (_, false) => "Q",
            },
            Type::Double => "d",
            Type::Pair => "{CGPoint=dd}",
            Type::Unsupported(encoding) => encoding,
        }
    }
}

#[derive(Clone, Debug, PartialEq)]
pub struct Signature {
    pub returns: Type,
    /// The declared arguments: neither a method's receiver and selector, nor a
    /// block's literal.
    pub arguments: Vec<Type>,
}

/// How many integer and double arguments the forwarding entry points carry.
pub const WORDS: usize = 6;
pub const DOUBLES: usize = 8;

impl Signature {
    /// A method's signature.
    pub fn method(encoding: &[u8]) -> Option<Signature> {
        Signature::parse(encoding, 2)
    }

    /// A block's signature.
    pub fn block(encoding: &[u8]) -> Option<Signature> {
        Signature::parse(encoding, 1)
    }

    fn parse(encoding: &[u8], implicit: usize) -> Option<Signature> {
        let mut parser = Parser { rest: encoding };
        let returns = parser.next()?;
        let mut arguments = Vec::new();
        while let Some(argument) = parser.next() {
            arguments.push(argument);
        }
        if !parser.rest.is_empty() || arguments.len() < implicit {
            return None;
        }
        arguments.drain(..implicit);
        Some(Signature { returns, arguments })
    }

    /// The encoding of a block of this signature, without frame offsets or
    /// nested signatures, neither of which a caller needs.
    pub fn encode_block(&self) -> String {
        let mut encoding = self.returns.encode().to_string();
        encoding.push_str("@?");
        encoding.extend(self.arguments.iter().map(Type::encode));
        encoding
    }

    /// The first type here that a message cannot carry, if there is one.
    pub fn unsupported(&self) -> Option<String> {
        if let Type::Unsupported(what) = &self.returns {
            return Some(what.clone());
        }
        if self.returns == Type::Pair {
            return Some("a structure returned by value".to_string());
        }
        let (mut words, mut doubles) = (0, 0);
        for argument in &self.arguments {
            match argument {
                Type::Unsupported(what) => return Some(what.clone()),
                Type::Double => doubles += 1,
                Type::Pair => doubles += 2,
                _ => words += 1,
            }
        }
        (words > WORDS || doubles > DOUBLES).then(|| "more arguments than registers".to_string())
    }
}

struct Parser<'a> {
    rest: &'a [u8],
}

impl Parser<'_> {
    /// The next type and its frame offset, if it has one.
    fn next(&mut self) -> Option<Type> {
        let parsed = self.one()?;
        while self.rest.first().is_some_and(u8::is_ascii_digit) {
            self.rest = &self.rest[1..];
        }
        Some(parsed)
    }

    fn one(&mut self) -> Option<Type> {
        // const, in, inout, out, bycopy, byref, oneway.
        while matches!(
            self.rest.first(),
            Some(b'r' | b'n' | b'N' | b'o' | b'O' | b'R' | b'V')
        ) {
            self.rest = &self.rest[1..];
        }
        let (&code, after) = self.rest.split_first()?;
        let integer = |bytes, signed| Type::Integer { bytes, signed };
        Some(match code {
            b'@' => {
                self.rest = after;
                return self.object();
            }
            b'^' => {
                let start = self.rest;
                self.rest = after;
                self.one()?;
                let used = start.len() - self.rest.len();
                return Some(unsupported(&start[..used]));
            }
            b'{' | b'(' | b'[' => {
                let len = objc::encoding::first_type_len(self.rest);
                let (group, after) = self.rest.split_at(len);
                self.rest = after;
                return Some(match group {
                    b"{CGPoint=dd}" | b"{CGSize=dd}" => Type::Pair,
                    _ => unsupported(group),
                });
            }
            _ => {
                let whole = self.rest;
                self.rest = after;
                match code {
                    b'v' => Type::Void,
                    b'B' => Type::Bool,
                    b'c' => integer(1, true),
                    b'C' => integer(1, false),
                    b's' => integer(2, true),
                    b'S' => integer(2, false),
                    b'i' => integer(4, true),
                    b'I' => integer(4, false),
                    b'l' | b'q' => integer(8, true),
                    b'L' | b'Q' => integer(8, false),
                    b'd' => Type::Double,
                    b':' => Type::Selector,
                    _ => unsupported(&whole[..1]),
                }
            }
        })
    }

    /// What follows an `@`.
    fn object(&mut self) -> Option<Type> {
        match self.rest.first() {
            Some(b'?') => {
                self.rest = &self.rest[1..];
                if self.rest.first() != Some(&b'<') {
                    return Some(Type::Block(None));
                }
                let mut depth = 0;
                let mut quoted = false;
                let end = self.rest.iter().position(|&c| {
                    match c {
                        b'"' => quoted = !quoted,
                        b'<' if !quoted => depth += 1,
                        b'>' if !quoted => depth -= 1,
                        _ => {}
                    }
                    depth == 0
                })?;
                let signature = Signature::block(&self.rest[1..end])?;
                self.rest = &self.rest[end + 1..];
                Some(Type::Block(Some(Box::new(signature))))
            }
            Some(b'"') => {
                let name = &self.rest[1..];
                let end = name.iter().position(|&c| c == b'"')?;
                let (name, after) = name.split_at(end);
                self.rest = &after[1..];
                Some(Type::Object(Some(
                    String::from_utf8_lossy(name).into_owned(),
                )))
            }
            _ => Some(Type::Object(None)),
        }
    }
}

fn unsupported(encoding: &[u8]) -> Type {
    Type::Unsupported(String::from_utf8_lossy(encoding).into_owned())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_protocol_method_carries_its_blocks_signature() {
        let signature =
            Signature::method(b"v40@0:8@\"WKWebView\"16@\"<P>\"24@?<v@?q@\"NSString\"@?<v@?B>>32")
                .expect("well formed");
        let Type::Block(Some(block)) = &signature.arguments[2] else {
            panic!("{signature:?}");
        };
        assert_eq!(signature.returns, Type::Void);
        assert_eq!(signature.arguments[1], Type::Object(Some("<P>".into())));
        assert_eq!(block.arguments.len(), 3);
        assert_eq!(
            block.arguments[1],
            Type::Object(Some("NSString".to_string()))
        );
        assert_eq!(signature.unsupported(), None);
    }

    #[test]
    fn structures_and_pointers_are_named_where_they_are_not_carried() {
        let size = Signature::method(b"v32@0:8{CGSize=dd}16").expect("well formed");
        assert_eq!(size.arguments, [Type::Pair]);
        let rect = Signature::method(b"{CGRect={CGPoint=dd}{CGSize=dd}}16@0:8").unwrap();
        assert!(
            rect.unsupported()
                .is_some_and(|what| what.contains("CGRect"))
        );
        let error = Signature::method(b"@32@0:8@16^@24").expect("well formed");
        assert_eq!(error.unsupported().as_deref(), Some("^@"));
    }
}
