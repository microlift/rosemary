use std::ffi::{CStr, CString, c_char, c_void};
use std::sync::OnceLock;

/// CoreFoundation, from whichever one this process is using.
///
/// Not `dlsym`: under `ROSEMARY_OBJC=builtin` the strings this module reads are
/// objects of *this tree's* runtime, and handing one to Apple's
/// `CFStringGetCString` would be a foreign structure read as a native one. The
/// frameworks register themselves with `darwin`, which is what makes one lookup
/// answer for both. See [`crate::frameworks`].
///
/// Found addresses are kept: a guest logging every frame formats objects
/// every frame, and each lookup walks export tries. A miss is asked again,
/// since the framework may load later.
fn dlsym(name: &str) -> Option<*mut c_void> {
    static FOUND: std::sync::Mutex<Vec<(String, u64)>> = std::sync::Mutex::new(Vec::new());
    let mut found = FOUND.lock().unwrap_or_else(|e| e.into_inner());
    let addr = match found.iter().find(|(n, _)| n == name) {
        Some(&(_, addr)) => addr,
        None => {
            let addr = crate::frameworks::symbol(name).or_else(|| crate::host::symbol(name))?;
            found.push((name.to_owned(), addr));
            addr
        }
    };
    Some(addr as usize as *mut c_void)
}
use crate::abi::{GuestMemory, Result};
use crate::objc::send::{Id, class, responds, sel, send0, send1};

/// `kCFStringEncodingUTF8`. A constant rather than an import: it is part of the
/// CoreFoundation *interface*, and one that has never changed.
const UTF8: u32 = 0x0800_0100;

/// The largest rendering of one object or format this shim will read back out of
/// CoreFoundation.
///
/// Totality, in the same spirit as [`crate::abi::MAX_CSTR`].
const MAX_TEXT: usize = 64 * 1024;

/// `bytes` as an autoreleased `NSString`, with every `%` doubled.
pub fn escaped_string(bytes: &[u8]) -> Option<u64> {
    let mut escaped = Vec::with_capacity(bytes.len());
    for b in bytes {
        escaped.push(*b);
        if *b == b'%' {
            escaped.push(b'%');
        }
    }
    let create = dlsym("CFStringCreateWithBytes")?;
    let autorelease = dlsym("CFAutorelease")?;
    // SAFETY: both are CoreFoundation's own, called with their declared
    // signatures. A null allocator means the default one; the byte slice
    // outlives the call, and `CFStringCreateWithBytes` copies it.
    unsafe {
        let f: unsafe extern "C" fn(*const c_void, *const u8, isize, u32, u8) -> *const c_void =
            core::mem::transmute(create);
        let s = f(
            core::ptr::null(),
            escaped.as_ptr(),
            escaped.len() as isize,
            UTF8,
            0,
        );
        if s.is_null() {
            return None;
        }
        let auto: unsafe extern "C" fn(*const c_void) -> *const c_void =
            core::mem::transmute(autorelease);
        Some(auto(s) as usize as u64)
    }
}

/// Hand `text` to the host's own `NSLog`, as the whole of a `%s` conversion.
///
/// With no Foundation to hand it to, it goes to stderr in the shape Apple's
/// `NSLog` writes. Losing the guest's log entirely is the one outcome worth
/// avoiding: it is how a Cocoa program says what went wrong.
fn emit(text: &[u8]) {
    // An interior NUL would end the C string early; replacing it keeps the rest
    // of the line, which is what a reader wants from a log.
    let sanitised: Vec<u8> = text
        .iter()
        .map(|b| if *b == 0 { b'?' } else { *b })
        .collect();
    let (Some(nslog), Some(fmt)) = (host_nslog(), percent_s()) else {
        eprintln!("{}", String::from_utf8_lossy(&sanitised));
        return;
    };
    let Ok(c) = CString::new(sanitised) else {
        return;
    };
    // SAFETY: `nslog` is Foundation's own `NSLog`, called through a *variadic*
    // prototype - which is the load-bearing part, since Apple's arm64 ABI
    // passes a variadic argument on the stack and a fixed prototype would put
    // `c` in `x1` where the callee never looks. `fmt` is a `CFStringRef` this
    // module created and keeps alive for the process, and `c` outlives the
    // call.
    unsafe { nslog(fmt, c.as_ptr()) };
}

type NsLogFn = unsafe extern "C" fn(*const c_void, ...);

/// Foundation's `NSLog`, if this process has a Foundation it may hand a string.
///
/// **Not under the builtin frameworks.** [`dlsym`] answers `NSLog` from the host
/// - this tree has no `NSLog` of its own - and answers
/// `CFStringCreateWithCString` from *here*, so the two together would hand
/// Apple's Foundation an object of this runtime and crash inside libobjc. The
/// stderr fallback in [`emit`] is what a process with no Foundation already
/// took, and it is the right path for a process whose Foundation is this one.
fn host_nslog() -> Option<NsLogFn> {
    if crate::frameworks::using_builtin() {
        return None;
    }
    static FOUND: OnceLock<Option<usize>> = OnceLock::new();
    let addr = *FOUND.get_or_init(|| dlsym("NSLog").map(|p| p as usize));
    // SAFETY: `dlsym` returned Foundation's `NSLog`, whose C declaration is
    // `void NSLog(NSString *format, ...)`.
    addr.map(|a| unsafe { core::mem::transmute::<usize, NsLogFn>(a) })
}

/// A `CFStringRef` for `"%s"`, made once and never released.
fn percent_s() -> Option<*const c_void> {
    static FMT: OnceLock<Option<usize>> = OnceLock::new();
    let addr = *FMT.get_or_init(|| {
        let create = dlsym("CFStringCreateWithCString")?;
        // SAFETY: the signature is CoreFoundation's, and a null allocator means
        // the default one. The literal outlives the call.
        let s = unsafe {
            let f: unsafe extern "C" fn(*const c_void, *const c_char, u32) -> *const c_void =
                core::mem::transmute(create);
            f(core::ptr::null(), c"%s".as_ptr(), UTF8)
        };
        (!s.is_null()).then_some(s as usize)
    });
    addr.map(|a| a as *const c_void)
}

/// The UTF-8 bytes of a `CFStringRef`/`NSString *`.
///
/// A word that is not an object *at all* is still not survivable, and cannot be.
fn cf_string_bytes(obj: u64) -> Option<Vec<u8>> {
    if obj == 0 {
        return None;
    }
    if !is_kind_of(obj, "NSString") {
        return None;
    }
    let get = dlsym("CFStringGetCString")?;
    let length = dlsym("CFStringGetLength")?;
    // SAFETY: both are CoreFoundation's own, called with their declared
    // signatures. `obj` is a `CFStringRef` - either the host's, or a constant
    // `@"..."` in the guest's `__cfstring` whose `isa` is a bind of
    // `___CFConstantStringClassReference` and which the host runtime therefore
    // understands (see the roadmap).
    unsafe {
        let len_fn: unsafe extern "C" fn(*const c_void) -> isize = core::mem::transmute(length);
        let n = len_fn(obj as usize as *const c_void);
        if n < 0 {
            return None;
        }
        // Four bytes per UTF-16 unit is the worst case UTF-8 needs, plus the
        // NUL. Capped, because the string may be a guest object's own.
        let cap = (n as usize)
            .saturating_mul(4)
            .saturating_add(1)
            .min(MAX_TEXT);
        let mut buf = vec![0u8; cap];
        let get_fn: unsafe extern "C" fn(*const c_void, *mut c_char, isize, u32) -> u8 =
            core::mem::transmute(get);
        let ok = get_fn(
            obj as usize as *const c_void,
            buf.as_mut_ptr().cast(),
            cap as isize,
            UTF8,
        );
        if ok == 0 {
            return None;
        }
        let s = CStr::from_bytes_until_nul(&buf).ok()?;
        Some(s.to_bytes().to_vec())
    }
}

/// `[obj description]`, as UTF-8.
fn description_bytes(obj: u64) -> Option<Vec<u8>> {
    if obj == 0 {
        // Cocoa prints `(null)` for a nil object, and a reader who sees an
        // empty field instead would look for the wrong bug.
        return Some(b"(null)".to_vec());
    }
    // Every `NSObject` implements `description`, and not every object is an
    // `NSObject` - a class built on `NSProxy`, or one of the few root classes
    // Foundation keeps, answers `doesNotRecognizeSelector:` and raises.
    if !responds_to(obj, "description") {
        return None;
    }
    // SAFETY: the prototype `- (NSString *)description` has, against an object
    // that was just shown to respond to it.
    let text = unsafe { send0::<Id>(obj as usize as Id, sel("description")) };
    cf_string_bytes(text as usize as u64)
}

/// Whether `obj` is an instance of `class_name` or one of its subclasses.
fn is_kind_of(obj: u64, class_name: &str) -> bool {
    let cls = class(class_name);
    if cls.is_null() {
        return false;
    }
    // SAFETY: `- (BOOL)isKindOfClass:(Class)`, whose argument is the class just
    // looked up. A `BOOL` is one byte.
    unsafe { send1::<u8, Id>(obj as usize as Id, sel("isKindOfClass:"), cls) != 0 }
}

/// Whether `obj`'s class implements `selector`.
fn responds_to(obj: u64, selector: &str) -> bool {
    // SAFETY: `obj` is an object pointer - the host runtime's own allocation,
    // or a guest constant whose `isa` is a bind of a Foundation class.
    unsafe { responds(obj as usize as Id, sel(selector)) }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Load Foundation, and say whether these tests can run at all.
    ///
    /// The driver deliberately never links it - the roadmap records what a framework's
    /// initializers do to the `errno` a guest then reads - so a test binary has no
    /// `NSString` until it asks for one.
    ///
    /// Also false under `ROSEMARY_OBJC=builtin`. Everything below reaches the
    /// host's CoreFoundation by `dlsym` and hands it an object found by name,
    /// and under the builtin runtime that object is one of ours. The subject of
    /// these tests is the host's CF, so with the host's runtime out of the
    /// picture there is nothing here to test rather than something failing.
    fn foundation() -> bool {
        if crate::objc::host::backend() != crate::objc::host::Backend::Native {
            return false;
        }
        // SAFETY: `dlopen` of an absolute path, answering null when absent.
        let handle = unsafe {
            libc::dlopen(
                c"/System/Library/Frameworks/Foundation.framework/Foundation".as_ptr(),
                libc::RTLD_LAZY | libc::RTLD_GLOBAL,
            )
        };
        !handle.is_null()
    }

    /// The guard, against the host's own runtime: an object that is not a string must
    /// come back as `None` rather than raise.
    #[test]
    fn a_non_string_object_is_not_asked_for_its_bytes() {
        if !foundation() {
            return;
        }
        // SAFETY: `objc_getClass` answers null for a name no class has, which
        // is what the skip below checks. A class object is an object.
        let object_class = unsafe { crate::objc::host::objc_getClass(c"NSObject".as_ptr()) };
        if object_class.is_null() {
            return;
        }
        assert_eq!(cf_string_bytes(object_class as u64), None);
    }

    /// The other side of the same claim: a real string still renders, so the
    /// guard is a filter rather than a wall.
    #[test]
    fn a_real_string_still_reads_back() {
        if !foundation() {
            return;
        }
        let Some(fmt) = percent_s() else {
            return;
        };
        assert_eq!(
            cf_string_bytes(fmt as usize as u64).as_deref(),
            Some(&b"%s"[..])
        );
    }

    /// `description` is guarded the same way, and a class object answers it -
    /// so the guard must not refuse the case it is meant to let through.
    #[test]
    fn a_class_describes_itself() {
        if !foundation() {
            return;
        }
        let object_class = unsafe { crate::objc::host::objc_getClass(c"NSObject".as_ptr()) };
        if object_class.is_null() {
            return;
        }
        assert_eq!(
            description_bytes(object_class as u64).as_deref(),
            Some(&b"NSObject"[..])
        );
    }
}

/// Bytes of `va_list` register save area holding the six integer registers.
const GP_SAVE_END: u32 = 48;
/// ...and the end of the eight 16-byte vector slots that follow them.
const FP_SAVE_END: u32 = GP_SAVE_END + 8 * 16;
/// One stack argument slot.
const SLOT: u64 = 8;

/// A walk over the variadic tail of a native call.
#[derive(Clone)]
pub struct VarArgs<'a> {
    symbol: &'a str,
    mem: &'a dyn GuestMemory,
    source: Source,
    /// How to render `%@`, for a format string that is an `NSString`.
    object: Option<&'a dyn Fn(u64) -> Vec<u8>>,
}

/// Where the arguments are.
#[derive(Clone)]
enum Source {
    /// A SysV `va_list` - this process's own under the native backend.
    List(VaList),
    /// AArch64's variadic tail, which Darwin puts entirely on the stack: a
    /// pointer, and every argument one eight-byte slot.
    Stack(u64),
}

impl<'a> VarArgs<'a> {
    /// Read arguments from the SysV `va_list` at `addr`.
    pub fn from_va_list(symbol: &'a str, mem: &'a dyn GuestMemory, addr: u64) -> Result<Self> {
        Ok(VarArgs {
            symbol,
            mem,
            source: Source::List(VaList::read(symbol, mem, addr)?),
            object: None,
        })
    }

    /// Read arguments from an AAPCS64 variadic tail: a pointer to the first of
    /// them, which is all Darwin's `va_list` is.
    pub fn from_stack(symbol: &'a str, mem: &'a dyn GuestMemory, ap: u64) -> Self {
        VarArgs {
            symbol,
            mem,
            source: Source::Stack(ap),
            object: None,
        }
    }

    /// Render `%@` as an object's description, which is what an `NSString`
    /// format adds to the C ones.
    pub fn describing(mut self, object: &'a dyn Fn(u64) -> Vec<u8>) -> Self {
        self.object = Some(object);
        self
    }

    /// The next integer or pointer argument.
    pub fn next_int(&mut self) -> Result<u64> {
        let at = match &mut self.source {
            Source::List(list) => {
                let in_regs = list.gp_offset < GP_SAVE_END;
                let at = match in_regs {
                    true => list.reg_save.wrapping_add(u64::from(list.gp_offset)),
                    false => list.overflow,
                };
                match in_regs {
                    true => list.gp_offset += 8,
                    false => list.overflow = list.overflow.wrapping_add(SLOT),
                }
                at
            }
            Source::Stack(ap) => {
                let at = *ap;
                *ap = ap.wrapping_add(SLOT);
                at
            }
        };
        self.mem.read_u64(at, self.symbol)
    }

    /// The next floating-point argument. C promotes a variadic `float` to
    /// `double`, so the slot always holds a `double`.
    pub fn next_fp(&mut self) -> Result<f64> {
        let at = match &mut self.source {
            Source::List(list) => {
                // A vector slot in the save area is sixteen bytes wide and
                // holds a `double` in its low half; a spilled one is eight.
                let in_regs = list.fp_offset < FP_SAVE_END;
                let at = match in_regs {
                    true => list.reg_save.wrapping_add(u64::from(list.fp_offset)),
                    false => list.overflow,
                };
                match in_regs {
                    true => list.fp_offset += 16,
                    false => list.overflow = list.overflow.wrapping_add(SLOT),
                }
                at
            }
            Source::Stack(ap) => {
                let at = *ap;
                *ap = ap.wrapping_add(SLOT);
                at
            }
        };
        Ok(f64::from_bits(self.mem.read_u64(at, self.symbol)?))
    }
}

/// The guest's `va_list`, as SysV AMD64 defines it.
#[derive(Clone, Copy)]
struct VaList {
    /// Bytes of the integer half of the save area already consumed.
    gp_offset: u32,
    /// ...and of the vector half, which begins at [`GP_SAVE_END`].
    fp_offset: u32,
    /// The next argument that did not fit in a register.
    overflow: u64,
    /// The 176-byte block the callee's prologue spilled its registers into.
    reg_save: u64,
}

impl VaList {
    fn read(symbol: &str, mem: &dyn GuestMemory, addr: u64) -> Result<Self> {
        if addr == 0 {
            return Err(crate::abi::AbiError::Memory {
                symbol: symbol.to_string(),
                addr: 0,
            });
        }
        let head = mem.read_u64(addr, symbol)?;
        Ok(VaList {
            gp_offset: head as u32,
            fp_offset: (head >> 32) as u32,
            overflow: mem.read_u64(addr.wrapping_add(8), symbol)?,
            reg_save: mem.read_u64(addr.wrapping_add(16), symbol)?,
        })
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum Len {
    Char,
    Short,
    Int,
    Long,
    LongLong,
    Size,
}

#[derive(Default)]
struct Spec {
    minus: bool,
    plus: bool,
    space: bool,
    hash: bool,
    zero: bool,
    width: usize,
    prec: Option<usize>,
}

/// An argument a numbered format read ahead of rendering.
#[derive(Clone, Copy)]
enum Fetched {
    Int(u64),
    Fp(f64),
}

/// `n` in a `%n$` or `*n$` at `fmt[i..]`, and the index past the `$`.
fn position_at(fmt: &[u8], i: usize) -> Option<(usize, usize)> {
    let digits = fmt[i..].iter().take_while(|b| b.is_ascii_digit()).count();
    let n = std::str::from_utf8(&fmt[i..i + digits])
        .ok()?
        .parse()
        .ok()?;
    (digits > 0 && n > 0 && fmt.get(i + digits) == Some(&b'$')).then_some((n, i + digits + 1))
}

/// Whether each argument a numbered format names is floating-point, by
/// position, or `None` for a format that numbers none.
///
/// The arguments are fetched in position order before anything is rendered,
/// because what kind each one is decides where the next one is.
fn numbered_kinds(fmt: &[u8]) -> Option<Vec<bool>> {
    let mut kinds: Vec<Option<bool>> = Vec::new();
    let mut note = |position: usize, fp: bool| {
        if kinds.len() < position {
            kinds.resize(position, None);
        }
        kinds[position - 1] = Some(fp);
    };
    let mut i = 0;
    while i < fmt.len() {
        if fmt[i] != b'%' {
            i += 1;
            continue;
        }
        i += 1;
        if fmt.get(i) == Some(&b'%') {
            i += 1;
            continue;
        }
        let position = position_at(fmt, i).map(|(n, after)| {
            i = after;
            n
        });
        while i < fmt.len() && b"-+ #0'".contains(&fmt[i]) {
            i += 1;
        }
        for _ in 0..2 {
            if fmt.get(i) == Some(&b'*') {
                if let Some((n, after)) = position_at(fmt, i + 1) {
                    note(n, false);
                    i = after;
                } else {
                    i += 1;
                }
            }
            while i < fmt.len() && fmt[i].is_ascii_digit() {
                i += 1;
            }
            if fmt.get(i) == Some(&b'.') {
                i += 1;
            }
        }
        while i < fmt.len() && b"hlLqjzt".contains(&fmt[i]) {
            i += 1;
        }
        let Some(&conv) = fmt.get(i) else {
            break;
        };
        i += 1;
        if let Some(n) = position {
            note(n, b"fFeEgGaA".contains(&conv));
        }
    }
    // An argument no conversion names is still in the list, and its kind is
    // unknown; an integer slot is the guess C's own `va_arg` walk would make.
    (!kinds.is_empty()).then(|| kinds.into_iter().map(|k| k.unwrap_or(false)).collect())
}

/// The integer argument a conversion takes: its numbered one, or the next.
fn take_int(args: &mut VarArgs<'_>, numbered: &[Fetched], position: Option<usize>) -> Result<u64> {
    match position.and_then(|n| numbered.get(n - 1)) {
        Some(Fetched::Int(v)) => Ok(*v),
        Some(Fetched::Fp(v)) => Ok(v.to_bits()),
        None => args.next_int(),
    }
}

/// The floating-point argument a conversion takes: its numbered one, or the next.
fn take_fp(args: &mut VarArgs<'_>, numbered: &[Fetched], position: Option<usize>) -> Result<f64> {
    match position.and_then(|n| numbered.get(n - 1)) {
        Some(Fetched::Fp(v)) => Ok(*v),
        Some(Fetched::Int(v)) => Ok(f64::from_bits(*v)),
        None => args.next_fp(),
    }
}

/// Format `fmt` against `args`, exactly as C would print it - numbered
/// arguments (`%2$d`) included, which a localized format reorders.
pub fn render(fmt: &[u8], args: &mut VarArgs<'_>) -> Result<Vec<u8>> {
    let mut numbered = Vec::new();
    for fp in numbered_kinds(fmt).unwrap_or_default() {
        numbered.push(match fp {
            true => Fetched::Fp(args.next_fp()?),
            false => Fetched::Int(args.next_int()?),
        });
    }
    let numbered = numbered.as_slice();
    let mut out = Vec::with_capacity(fmt.len());
    let mut i = 0usize;

    while i < fmt.len() {
        if fmt[i] != b'%' {
            out.push(fmt[i]);
            i += 1;
            continue;
        }
        let start = i;
        i += 1;
        let position = match fmt.get(i) {
            Some(b'%') => None,
            _ => position_at(fmt, i).map(|(n, after)| {
                i = after;
                n
            }),
        };

        let mut spec = Spec::default();
        while i < fmt.len() {
            match fmt[i] {
                b'-' => spec.minus = true,
                b'+' => spec.plus = true,
                b' ' => spec.space = true,
                b'#' => spec.hash = true,
                b'0' => spec.zero = true,
                _ => break,
            }
            i += 1;
        }

        if i < fmt.len() && fmt[i] == b'*' {
            i += 1;
            let at = position_at(fmt, i).map(|(n, after)| {
                i = after;
                n
            });
            let w = take_int(args, numbered, at)? as u32 as i32;
            if w < 0 {
                spec.minus = true;
                spec.width = w.unsigned_abs() as usize;
            } else {
                spec.width = w as usize;
            }
        } else {
            while i < fmt.len() && fmt[i].is_ascii_digit() {
                spec.width = spec.width.saturating_mul(10) + usize::from(fmt[i] - b'0');
                i += 1;
            }
        }

        if i < fmt.len() && fmt[i] == b'.' {
            i += 1;
            if i < fmt.len() && fmt[i] == b'*' {
                i += 1;
                let at = position_at(fmt, i).map(|(n, after)| {
                    i = after;
                    n
                });
                let p = take_int(args, numbered, at)? as u32 as i32;
                // A negative `*` precision is as if it were omitted.
                spec.prec = (p >= 0).then_some(p as usize);
            } else {
                let mut p = 0usize;
                while i < fmt.len() && fmt[i].is_ascii_digit() {
                    p = p.saturating_mul(10) + usize::from(fmt[i] - b'0');
                    i += 1;
                }
                spec.prec = Some(p);
            }
        }

        let mut len = Len::Int;
        loop {
            match fmt.get(i) {
                Some(b'h') => {
                    len = if len == Len::Short {
                        Len::Char
                    } else {
                        Len::Short
                    };
                    i += 1;
                }
                Some(b'l') => {
                    len = if len == Len::Long {
                        Len::LongLong
                    } else {
                        Len::Long
                    };
                    i += 1;
                }
                // `z`, `j`, `t` are all 64-bit here, and so is BSD's `q`
                // ("quad") - which is not a historical curiosity to skip.
                Some(b'z') | Some(b'j') | Some(b't') | Some(b'q') => {
                    len = Len::Size;
                    i += 1;
                }
                Some(b'L') => i += 1,
                _ => break,
            }
        }

        let Some(&conv) = fmt.get(i) else {
            // A format string ending mid-conversion: emit what was there.
            out.extend_from_slice(&fmt[start..]);
            break;
        };
        i += 1;

        match conv {
            b'%' => out.push(b'%'),
            // Cocoa's object conversion.
            b'@' if args.object.is_some() => {
                let obj = take_int(args, numbered, position)?;
                let text = args.object.expect("checked")(obj);
                pad_bytes(&mut out, &text, &spec);
            }
            b'd' | b'i' => {
                let v = sign_extend(take_int(args, numbered, position)?, len);
                let neg = v < 0;
                let body = digits_with_precision(v.unsigned_abs(), 10, false, spec.prec);
                pad_number(&mut out, &body, neg, &spec, "", spec.prec);
            }
            b'u' | b'o' | b'x' | b'X' => {
                let v = zero_extend(take_int(args, numbered, position)?, len);
                let (base, upper) = match conv {
                    b'o' => (8, false),
                    b'x' => (16, false),
                    b'X' => (16, true),
                    _ => (10, false),
                };
                let prefix = match (spec.hash, conv, v) {
                    (true, _, 0) => "",
                    (true, b'o', _) => "0",
                    (true, b'x', _) => "0x",
                    (true, b'X', _) => "0X",
                    _ => "",
                };
                let body = digits_with_precision(v, base, upper, spec.prec);
                pad_number(&mut out, &body, false, &spec, prefix, spec.prec);
            }
            // `%lc` and `%C` are a `wint_t` - a whole `wchar_t` rather than a
            // byte - and come out as UTF-8 because that is what this renderer's
            // output is.
            b'C' | b'c' if len == Len::Long || conv == b'C' => {
                let v = take_int(args, numbered, position)? as u32;
                let body = char::from_u32(v).map(String::from).unwrap_or_default();
                pad_bytes(&mut out, body.as_bytes(), &spec);
            }
            b'c' => {
                let v = take_int(args, numbered, position)? as u8;
                pad_bytes(&mut out, &[v], &spec);
            }
            // `%ls` and `%S` are a `wchar_t *`.
            b'S' | b's' if len == Len::Long || conv == b'S' => {
                let ptr = take_int(args, numbered, position)?;
                let mut s = read_wide_string(args, ptr)?;
                // A wide string's precision counts *characters*, so it is
                // applied before the UTF-8 encoding rather than after.
                if let Some(p) = spec.prec {
                    s.truncate(p);
                }
                let body: String = s.into_iter().collect();
                pad_bytes(&mut out, body.as_bytes(), &spec);
            }
            b's' => {
                let ptr = take_int(args, numbered, position)?;
                // Read to the NUL first and truncate after.
                let mut s = read_string(args, ptr)?;
                if let Some(p) = spec.prec {
                    s.truncate(p);
                }
                pad_bytes(&mut out, &s, &spec);
            }
            b'p' => {
                let v = take_int(args, numbered, position)?;
                // Apple's libc prints `0x0` for null and lower-case hex
                // otherwise, with no padding of its own.
                let body = format!("0x{}", String::from_utf8_lossy(&digits(v, 16, false)));
                let mut spec = Spec { prec: None, ..spec };
                spec.zero = false;
                pad_bytes(&mut out, body.as_bytes(), &spec);
            }
            b'f' | b'F' | b'e' | b'E' | b'g' | b'G' => {
                let v = take_fp(args, numbered, position)?;
                let body = format_float(v, conv, &spec);
                // Darwin prints a NaN with no sign at all, and pads neither a
                // NaN nor an infinity with zeros.
                let spec = Spec {
                    plus: spec.plus && !v.is_nan(),
                    space: spec.space && !v.is_nan(),
                    zero: spec.zero && v.is_finite(),
                    ..spec
                };
                let negative = v.is_sign_negative() && !v.is_nan();
                pad_number(&mut out, body.as_bytes(), negative, &spec, "", None);
            }
            // Everything unhandled - `%n` included - comes out verbatim and
            // fetches no argument of its own, so the rest of the format still
            // lines up with the rest of the arguments.
            _ => out.extend_from_slice(&fmt[start..i]),
        }
    }
    Ok(out)
}

/// Follow a `%s` pointer into guest memory.
fn read_string(args: &VarArgs<'_>, ptr: u64) -> Result<Vec<u8>> {
    if ptr == 0 {
        // What both glibc and Apple's libc do rather than fault.
        return Ok(b"(null)".to_vec());
    }
    args.mem.read_cstr(ptr, args.symbol)
}

/// Follow a `%ls` pointer into guest memory.
fn read_wide_string(args: &VarArgs<'_>, ptr: u64) -> Result<Vec<char>> {
    if ptr == 0 {
        return Ok("(null)".chars().collect());
    }
    let mut out = Vec::new();
    for i in 0..MAX_WIDE {
        let unit = args
            .mem
            .read_u32(ptr.wrapping_add(i as u64 * 4), args.symbol)?;
        if unit == 0 {
            break;
        }
        out.push(char::from_u32(unit).unwrap_or('\u{fffd}'));
    }
    Ok(out)
}

/// How many `wchar_t` a wide string or format is followed for.
const MAX_WIDE: usize = 64 * 1024;

fn sign_extend(raw: u64, len: Len) -> i64 {
    match len {
        Len::Char => raw as u8 as i8 as i64,
        Len::Short => raw as u16 as i16 as i64,
        Len::Int => raw as u32 as i32 as i64,
        Len::Long | Len::LongLong | Len::Size => raw as i64,
    }
}

fn zero_extend(raw: u64, len: Len) -> u64 {
    match len {
        Len::Char => u64::from(raw as u8),
        Len::Short => u64::from(raw as u16),
        Len::Int => u64::from(raw as u32),
        Len::Long | Len::LongLong | Len::Size => raw,
    }
}

/// As [`digits`], except that zero with an explicit precision of zero prints *nothing*
/// - the one place C's integer precision changes the digits rather than padding them.
fn digits_with_precision(v: u64, base: u64, upper: bool, prec: Option<usize>) -> Vec<u8> {
    if v == 0 && prec == Some(0) {
        return Vec::new();
    }
    digits(v, base, upper)
}

fn digits(mut v: u64, base: u64, upper: bool) -> Vec<u8> {
    if v == 0 {
        return vec![b'0'];
    }
    let alphabet: &[u8] = if upper {
        b"0123456789ABCDEF"
    } else {
        b"0123456789abcdef"
    };
    let mut out = Vec::new();
    while v > 0 {
        out.push(alphabet[(v % base) as usize]);
        v /= base;
    }
    out.reverse();
    out
}

/// Render a float's magnitude, C-style; the sign is the caller's.
fn format_float(v: f64, conv: u8, spec: &Spec) -> String {
    let upper = conv.is_ascii_uppercase();
    let mag = v.abs();

    if mag.is_nan() {
        return if upper { "NAN".into() } else { "nan".into() };
    }
    if mag.is_infinite() {
        return if upper { "INF".into() } else { "inf".into() };
    }

    let prec = spec.prec.unwrap_or(6);
    match conv {
        b'f' | b'F' => format!("{mag:.prec$}"),
        b'e' | b'E' => exponential(mag, prec, upper),
        _ => {
            // %g: C chooses %e when the exponent is < -4 or >= the precision,
            // and strips trailing zeros unless `#` was given.
            let p = prec.max(1);
            let exp = decimal_exponent(mag, p);
            let s = if exp < -4 || exp >= p as i32 {
                exponential(mag, p - 1, upper)
            } else {
                let decimals = (p as i32 - 1 - exp).max(0) as usize;
                format!("{mag:.decimals$}")
            };
            match spec.hash {
                true => s,
                false => strip_trailing_zeros(&s),
            }
        }
    }
}

/// `%e`, from Rust's exact `{:e}` digits: C wants a signed exponent of at
/// least two digits where Rust writes the fewest.
fn exponential(mag: f64, prec: usize, upper: bool) -> String {
    let exact = format!("{mag:.prec$e}");
    let (mantissa, exp) = exact.split_once('e').expect("`{:e}` writes an exponent");
    let exp: i32 = exp.parse().expect("`{:e}` writes a decimal exponent");
    let e = if upper { 'E' } else { 'e' };
    let sign = if exp < 0 { '-' } else { '+' };
    format!("{mantissa}{e}{sign}{:02}", exp.unsigned_abs())
}

/// The base-10 exponent of `mag` rounded to `sig` significant digits.
fn decimal_exponent(mag: f64, sig: usize) -> i32 {
    if mag == 0.0 || !mag.is_finite() {
        return 0;
    }
    let s = format!("{:.*e}", sig.saturating_sub(1), mag);
    s.split('e')
        .nth(1)
        .and_then(|e| e.parse::<i32>().ok())
        .unwrap_or(0)
}

fn strip_trailing_zeros(s: &str) -> String {
    let (mantissa, exp) = match s.find(['e', 'E']) {
        Some(i) => (&s[..i], &s[i..]),
        None => (s, ""),
    };
    if !mantissa.contains('.') {
        return s.to_string();
    }
    let trimmed = mantissa.trim_end_matches('0').trim_end_matches('.');
    format!("{trimmed}{exp}")
}

/// Place sign, prefix, precision zeros and field padding around a number.
fn pad_number(
    out: &mut Vec<u8>,
    body: &[u8],
    negative: bool,
    spec: &Spec,
    prefix: &str,
    min_digits: Option<usize>,
) {
    let sign: &[u8] = if negative {
        b"-"
    } else if spec.plus {
        b"+"
    } else if spec.space {
        b" "
    } else {
        b""
    };

    let zeros = min_digits.map_or(0, |p| p.saturating_sub(body.len()));
    let zero_pad = spec.zero && min_digits.is_none();
    let fixed = sign.len() + prefix.len() + zeros + body.len();
    let pad = spec.width.saturating_sub(fixed);

    if !spec.minus && !zero_pad {
        out.extend(core::iter::repeat_n(b' ', pad));
    }
    out.extend_from_slice(sign);
    out.extend_from_slice(prefix.as_bytes());
    if !spec.minus && zero_pad {
        out.extend(core::iter::repeat_n(b'0', pad));
    }
    out.extend(core::iter::repeat_n(b'0', zeros));
    out.extend_from_slice(body);
    if spec.minus {
        out.extend(core::iter::repeat_n(b' ', pad));
    }
}

/// Field padding for `%c`, `%s` and `%p`, which never take a sign or zeros.
fn pad_bytes(out: &mut Vec<u8>, body: &[u8], spec: &Spec) {
    let pad = spec.width.saturating_sub(body.len());
    if !spec.minus {
        out.extend(core::iter::repeat_n(b' ', pad));
    }
    out.extend_from_slice(body);
    if spec.minus {
        out.extend(core::iter::repeat_n(b' ', pad));
    }
}

/// `NSLog` for the native backend, which calls it rather than intercepting it.
///
/// The rendering is the same; only the argument source differs. There is no
/// `RegisterContext` here, so a trampoline captures the variadic tail the way a
/// callee's own `va_start` would and hands [`render_native`] its address.
pub mod native {
    use std::ffi::c_void;

    use crate::abi::GuestMemory;

    use super::{VarArgs, render};
    use super::{cf_string_bytes, description_bytes, emit};

    /// The address `_NSLog` is bound to.
    pub fn nslog() -> *const c_void {
        trampoline as *const c_void
    }

    /// The address `_NSLogv` is bound to: Darwin's `va_list` is the tail
    /// pointer [`render_tail`] already takes, on either architecture.
    pub fn nslogv() -> *const c_void {
        render_native as *const c_void
    }

    /// The address `_NSRunAlertPanel` is bound to by the built-in frameworks.
    pub fn run_alert_panel() -> *const c_void {
        alert_trampoline as *const c_void
    }

    /// The address `_CFStringCreateWithFormat` is bound to by the built-in
    /// frameworks.
    pub fn cfstring_create_with_format() -> *const c_void {
        cfstring_trampoline as *const c_void
    }

    /// The address `_CFStringCreateWithFormatAndArguments` is bound to.
    pub fn cfstring_create_with_format_and_arguments() -> *const c_void {
        render_cfstring as *const c_void
    }

    /// This process's own memory.
    ///
    /// A native image's pointers are host pointers, and what a `%s` names is as
    /// likely to be in a host library as in the program - so there is nothing
    /// to bound the read against but the process itself. A pointer that is not
    /// mapped faults here exactly as it would inside the real `NSLog`.
    struct ProcessMemory;

    impl GuestMemory for ProcessMemory {
        fn read(&self, va: u64, out: &mut [u8]) -> Result<(), machish::Error> {
            if va == 0 {
                return Err(machish::Error::Memory("a null pointer"));
            }
            // SAFETY: the caller of `NSLog` promised these pointers are its own.
            unsafe {
                core::ptr::copy_nonoverlapping(
                    va as usize as *const u8,
                    out.as_mut_ptr(),
                    out.len(),
                )
            };
            Ok(())
        }

        fn write(&mut self, _va: u64, _data: &[u8]) -> Result<(), machish::Error> {
            // `%n` is the only conversion that writes, and this tree's renderer
            // does not implement it.
            Err(machish::Error::Memory(
                "NSLog does not write through arguments",
            ))
        }
    }

    /// Render `format` against the tail a trampoline captured.
    ///
    /// `tail` is a `va_list` on x86-64 and the address of the first stack
    /// argument on AArch64, which is what Darwin's `va_list` is there.
    ///
    /// `None` is a format that was not a readable string, which is the caller's
    /// error and not this runtime's - a logging or formatting call must not be
    /// the thing that stops a program.
    pub fn render_tail(symbol: &str, format: u64, tail: u64) -> Option<Vec<u8>> {
        let mem = ProcessMemory;
        let bytes = cf_string_bytes(format)?;
        let describe = |obj: u64| description_bytes(obj).unwrap_or_default();
        #[cfg(target_arch = "aarch64")]
        let args: crate::abi::Result<VarArgs> = Ok(VarArgs::from_stack(symbol, &mem, tail));
        #[cfg(not(target_arch = "aarch64"))]
        let args: crate::abi::Result<VarArgs> = VarArgs::from_va_list(symbol, &mem, tail);
        let mut args = args.ok()?.describing(&describe);
        render(&bytes, &mut args).ok()
    }

    /// The arguments of a captured tail, one per conversion in `kinds`: `d`
    /// for an integer, `f` for a double, anything else for an object pointer.
    pub fn tail_arguments(
        symbol: &str,
        tail: u64,
        kinds: &[char],
    ) -> Option<Vec<foundation::predicate::Argument>> {
        use foundation::predicate::Argument;
        let mem = ProcessMemory;
        #[cfg(target_arch = "aarch64")]
        let mut args = VarArgs::from_stack(symbol, &mem, tail);
        #[cfg(not(target_arch = "aarch64"))]
        let mut args = VarArgs::from_va_list(symbol, &mem, tail).ok()?;
        kinds
            .iter()
            .map(|kind| {
                Some(match kind {
                    'd' => Argument::Integer(args.next_int().ok()? as i64),
                    'f' => Argument::Real(args.next_fp().ok()?),
                    _ => Argument::Object(args.next_int().ok()? as usize as objc::object::Id),
                })
            })
            .collect()
    }

    /// [`render_tail`] as an autoreleased `NSString` with every `%` doubled,
    /// which is the form the frameworks' own format methods expect.
    pub fn render_escaped(symbol: &str, format: u64, tail: u64) -> Option<u64> {
        super::escaped_string(&render_tail(symbol, format, tail)?)
    }

    unsafe extern "C" fn render_native(fmt: u64, tail: u64) {
        if let Some(out) = render_tail("NSLog", fmt, tail) {
            emit(&out);
        }
    }

    /// `CFStringRef CFStringCreateWithFormatAndArguments(CFAllocatorRef,
    /// CFDictionaryRef formatOptions, CFStringRef format, va_list)`, which is
    /// also where [`cfstring_trampoline`] lands with the tail it captured.
    ///
    /// The result follows the create rule, and the options - a locale
    /// dictionary - are not consulted, as `NSLog` does not consult one either.
    unsafe extern "C" fn render_cfstring(
        _allocator: u64,
        _options: u64,
        format: u64,
        tail: u64,
    ) -> u64 {
        match render_tail("CFStringCreateWithFormat", format, tail) {
            Some(out) => corefoundation::string::from_bytes(&out, false) as usize as u64,
            None => 0,
        }
    }

    unsafe extern "C" fn render_alert_native(
        title: u64,
        format: u64,
        default_button: u64,
        alternate_button: u64,
        other_button: u64,
        tail: u64,
    ) -> i64 {
        let title = cf_string_bytes(title).unwrap_or_default();
        let message = render_tail("NSRunAlertPanel", format, tail).unwrap_or_default();
        let [default, alternate, other] =
            [default_button, alternate_button, other_button].map(cf_string_bytes);
        appkit::alert::run_alert_panel(
            &title,
            &message,
            default.as_deref(),
            alternate.as_deref(),
            other.as_deref(),
        )
    }

    /// Darwin's AArch64 ABI passes every variadic argument on the stack, so
    /// `va_start` is the stack pointer on entry and nothing has to be spilled.
    #[cfg(target_arch = "aarch64")]
    #[unsafe(naked)]
    unsafe extern "C" fn trampoline() {
        core::arch::naked_asm!(
            "mov x1, sp",
            "b   {render}",
            render = sym render_native,
        )
    }

    /// The tail after three named arguments is on the stack from its start.
    #[cfg(target_arch = "aarch64")]
    #[unsafe(naked)]
    unsafe extern "C" fn cfstring_trampoline() {
        core::arch::naked_asm!(
            "mov x3, sp",
            "b   {render}",
            render = sym render_cfstring,
        )
    }

    /// Darwin puts the variadic tail after the five named arguments on the
    /// stack. Pass that address alongside the named arguments already in x0-x4.
    #[cfg(target_arch = "aarch64")]
    #[unsafe(naked)]
    unsafe extern "C" fn alert_trampoline() {
        core::arch::naked_asm!(
            "mov x5, sp",
            "b   {render}",
            render = sym render_alert_native,
        )
    }

    /// SysV puts the first arguments in registers, so the save area a callee's
    /// prologue would build has to be built here: five integer registers (`rdi`
    /// is the format and is not part of the tail) and, when `al` says the call
    /// site passed any, the eight vector ones.
    #[cfg(not(target_arch = "aarch64"))]
    #[unsafe(naked)]
    unsafe extern "C" fn trampoline() {
        core::arch::naked_asm!(
            "push rbp",
            "mov  rbp, rsp",
            // 176 bytes of save area, then the four-field `va_list`.
            "sub  rsp, 208",
            "mov  [rsp + 8],  rsi",
            "mov  [rsp + 16], rdx",
            "mov  [rsp + 24], rcx",
            "mov  [rsp + 32], r8",
            "mov  [rsp + 40], r9",
            "test al, al",
            "je   2f",
            "movaps [rsp + 48],  xmm0",
            "movaps [rsp + 64],  xmm1",
            "movaps [rsp + 80],  xmm2",
            "movaps [rsp + 96],  xmm3",
            "movaps [rsp + 112], xmm4",
            "movaps [rsp + 128], xmm5",
            "movaps [rsp + 144], xmm6",
            "movaps [rsp + 160], xmm7",
            "2:",
            // gp_offset skips `rdi`; fp_offset is the start of the vector half.
            "mov  dword ptr [rsp + 176], 8",
            "mov  dword ptr [rsp + 180], 48",
            // The overflow area is whatever the call site pushed, which begins
            // above the return address and the saved frame pointer.
            "lea  rax, [rbp + 16]",
            "mov  [rsp + 184], rax",
            "mov  [rsp + 192], rsp",
            "lea  rsi, [rsp + 176]",
            "call {render}",
            "mov  rsp, rbp",
            "pop  rbp",
            "ret",
            render = sym render_native,
        )
    }

    /// Build the SysV `va_list` for the tail after five named integer
    /// arguments. Only r9 remains available to the variadic arguments.
    #[cfg(not(target_arch = "aarch64"))]
    #[unsafe(naked)]
    unsafe extern "C" fn alert_trampoline() {
        core::arch::naked_asm!(
            "push rbp",
            "mov  rbp, rsp",
            "sub  rsp, 208",
            "mov  [rsp],      rdi",
            "mov  [rsp + 8],  rsi",
            "mov  [rsp + 16], rdx",
            "mov  [rsp + 24], rcx",
            "mov  [rsp + 32], r8",
            "mov  [rsp + 40], r9",
            "test al, al",
            "je   2f",
            "movaps [rsp + 48],  xmm0",
            "movaps [rsp + 64],  xmm1",
            "movaps [rsp + 80],  xmm2",
            "movaps [rsp + 96],  xmm3",
            "movaps [rsp + 112], xmm4",
            "movaps [rsp + 128], xmm5",
            "movaps [rsp + 144], xmm6",
            "movaps [rsp + 160], xmm7",
            "2:",
            "mov  dword ptr [rsp + 176], 40",
            "mov  dword ptr [rsp + 180], 48",
            "lea  rax, [rbp + 16]",
            "mov  [rsp + 184], rax",
            "mov  [rsp + 192], rsp",
            "lea  r9, [rsp + 176]",
            "call {render}",
            "mov  rsp, rbp",
            "pop  rbp",
            "ret",
            render = sym render_alert_native,
        )
    }

    /// The tail after three named integer arguments, which leaves `rcx`, `r8`
    /// and `r9` to it.
    #[cfg(not(target_arch = "aarch64"))]
    #[unsafe(naked)]
    unsafe extern "C" fn cfstring_trampoline() {
        core::arch::naked_asm!(
            "push rbp",
            "mov  rbp, rsp",
            "sub  rsp, 208",
            "mov  [rsp + 24], rcx",
            "mov  [rsp + 32], r8",
            "mov  [rsp + 40], r9",
            "test al, al",
            "je   2f",
            "movaps [rsp + 48],  xmm0",
            "movaps [rsp + 64],  xmm1",
            "movaps [rsp + 80],  xmm2",
            "movaps [rsp + 96],  xmm3",
            "movaps [rsp + 112], xmm4",
            "movaps [rsp + 128], xmm5",
            "movaps [rsp + 144], xmm6",
            "movaps [rsp + 160], xmm7",
            "2:",
            "mov  dword ptr [rsp + 176], 24",
            "mov  dword ptr [rsp + 180], 48",
            "lea  rax, [rbp + 16]",
            "mov  [rsp + 184], rax",
            "mov  [rsp + 192], rsp",
            "lea  rcx, [rsp + 176]",
            "call {render}",
            "mov  rsp, rbp",
            "pop  rbp",
            "ret",
            render = sym render_cfstring,
        )
    }
}
