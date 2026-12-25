//! Secure Transport: a TLS client whose bytes travel through the caller's own
//! read and write functions.
//!
//! rustls speaks the protocol, and neither knows nor cares where the bytes come
//! from, which is what lets the caller's functions stay in charge of the I/O.
//! The statuses are the ones macOS 27 answers for the same calls.
//!
//! FIXME (ACCURACY): rustls has TLS 1.2 with forward-secret AEAD suites. Apple
//! also negotiates TLS 1.0, 1.1 and the CBC and RSA key exchange suites; a
//! server offering nothing better is refused here.

#![allow(non_snake_case)]

use std::ffi::c_void;
use std::sync::{Arc, Mutex, MutexGuard};

use corefoundation::base::CFTypeRef;
use objc::class::Class;
use objc::object::Id;
use rustls::client::danger::{HandshakeSignatureValid, ServerCertVerified, ServerCertVerifier};
use rustls::client::{ClientConnection, ResolvesClientCert, Resumption};
use rustls::crypto::{CryptoProvider, aws_lc_rs};
use rustls::{CertificateError, ClientConfig, DigitallySignedStruct, SignatureScheme};
use rustls_pki_types::{CertificateDer, ServerName, UnixTime};

use crate::trust;

type OSStatus = i32;

/// The statuses of `SecBase.h` and `SecureTransport.h`.
mod status {
    pub const SUCCESS: i32 = 0;
    pub const UNIMPLEMENTED: i32 = -4;
    pub const PARAM: i32 = -50;
    /// `badReqErr`: the session is past the point where this can be set.
    pub const BAD_REQUEST: i32 = -909;
    pub const PROTOCOL: i32 = -9800;
    pub const NEGOTIATION: i32 = -9801;
    pub const FATAL_ALERT: i32 = -9802;
    pub const WOULD_BLOCK: i32 = -9803;
    pub const CLOSED_GRACEFUL: i32 = -9805;
    pub const CLOSED_ABORT: i32 = -9806;
    pub const CERT_CHAIN_INVALID: i32 = -9807;
    pub const CRYPTO: i32 = -9809;
    pub const INTERNAL: i32 = -9810;
    pub const BAD_CIPHER_SUITE: i32 = -9818;
    pub const PEER_HANDSHAKE_FAIL: i32 = -9824;
    pub const ILLEGAL_PARAM: i32 = -9830;
    pub const PEER_PROTOCOL_VERSION: i32 = -9836;
    pub const PEER_AUTH_COMPLETED: i32 = -9841;
    pub const CLIENT_CERT_REQUESTED: i32 = -9842;
    pub const BAD_RECORD_MAC: i32 = -9846;
    pub const RECORD_OVERFLOW: i32 = -9847;
}

/// `SSLProtocol`.
mod protocol {
    pub const UNKNOWN: i32 = 0;
    pub const TLS_1: i32 = 4;
    pub const TLS_1_1: i32 = 7;
    pub const TLS_1_2: i32 = 8;
}

/// `kSSLClientSide` and `kSSLStreamType`.
const CLIENT_SIDE: i32 = 1;
const STREAM_TYPE: i32 = 0;

/// `SSLSessionState`.
#[derive(Clone, Copy, PartialEq, Eq)]
#[repr(i32)]
enum State {
    Idle = 0,
    Handshake = 1,
    Connected = 2,
    Closed = 3,
}

/// The `SSLSessionOption`s that change what a client handshake does.
mod option {
    pub const BREAK_ON_SERVER_AUTH: i32 = 0;
    pub const BREAK_ON_CERT_REQUESTED: i32 = 1;
    /// `kSSLSessionOptionEnableSessionTickets`, the last there is.
    pub const LAST: i32 = 9;
}

/// A TLS record's header: type, version, and the length of what follows.
const RECORD_HEADER: usize = 5;

type ReadFunc = unsafe extern "C" fn(*const c_void, *mut u8, *mut usize) -> OSStatus;
type WriteFunc = unsafe extern "C" fn(*const c_void, *const u8, *mut usize) -> OSStatus;

/// What the handshake learnt that the caller may want to stop for.
#[derive(Default)]
struct Events {
    /// The server's chain, leaf first, once its key exchange is authenticated.
    server_chain: Option<Vec<Vec<u8>>>,
    client_certificate_requested: bool,
}

struct Session {
    state: State,
    read: Option<ReadFunc>,
    write: Option<WriteFunc>,
    /// The caller's `SSLConnectionRef`, as an address.
    connection: usize,
    peer_name: Option<String>,
    minimum: i32,
    maximum: i32,
    ciphers: Vec<u16>,
    alpn: Vec<Vec<u8>>,
    /// The options set, by bit.
    options: u32,
    tls: Option<ClientConnection>,
    events: Arc<Mutex<Events>>,
    /// Which breaks the caller has already been given.
    told_server_auth: bool,
    told_client_certificate: bool,
    /// The record being received, header included.
    incoming: Vec<u8>,
    /// Records the caller's write function has yet to take.
    outgoing: Vec<u8>,
    /// What ended the session, answered again by every later call.
    failure: Option<OSStatus>,
}

impl Session {
    fn new() -> Self {
        Self {
            state: State::Idle,
            read: None,
            write: None,
            connection: 0,
            peer_name: None,
            minimum: protocol::TLS_1,
            maximum: protocol::TLS_1_2,
            ciphers: supported_ciphers(),
            alpn: Vec::new(),
            options: 0,
            tls: None,
            events: Arc::default(),
            told_server_auth: false,
            told_client_certificate: false,
            incoming: Vec::new(),
            outgoing: Vec::new(),
            failure: None,
        }
    }

    fn has_option(&self, option: i32) -> bool {
        self.options & (1 << option) != 0
    }

    fn events(&self) -> MutexGuard<'_, Events> {
        self.events.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The connection, made from the settings on first ask.
    fn start(&mut self) -> Result<(), OSStatus> {
        if self.tls.is_some() {
            return Ok(());
        }
        let provider = CryptoProvider {
            cipher_suites: aws_lc_rs::ALL_CIPHER_SUITES
                .iter()
                .filter(|suite| self.ciphers.contains(&u16::from(suite.suite())))
                .copied()
                .collect(),
            ..aws_lc_rs::default_provider()
        };
        let verifier = Verifier {
            provider: provider.clone(),
            events: self.events.clone(),
            peer_name: self.peer_name.clone(),
            caller_decides: self.has_option(option::BREAK_ON_SERVER_AUTH),
        };
        let mut config = ClientConfig::builder_with_provider(Arc::new(provider))
            .with_protocol_versions(&[&rustls::version::TLS12])
            .map_err(|_| status::BAD_CIPHER_SUITE)?
            .dangerous()
            .with_custom_certificate_verifier(Arc::new(verifier))
            .with_client_cert_resolver(Arc::new(NoCertificate(self.events.clone())));
        config.alpn_protocols = self.alpn.clone();
        // A resumed session has no chain to break on.
        config.resumption = Resumption::disabled();
        // A name rustls cannot parse is sent as none, and fails evaluation.
        let name = self
            .peer_name
            .clone()
            .and_then(|name| ServerName::try_from(name).ok());
        config.enable_sni = name.is_some();
        let name = name.unwrap_or(ServerName::IpAddress(
            std::net::Ipv4Addr::UNSPECIFIED.into(),
        ));
        let mut tls = ClientConnection::new(Arc::new(config), name).map_err(|e| status_of(&e))?;
        // The caller's write function is what bounds the queue.
        tls.set_buffer_limit(None);
        self.tls = Some(tls);
        self.state = State::Handshake;
        Ok(())
    }

    /// Moves what rustls has to send into [`Session::outgoing`].
    fn collect(&mut self) {
        if let Some(tls) = self.tls.as_mut() {
            while tls.wants_write() {
                if tls.write_tls(&mut self.outgoing).is_err() {
                    break;
                }
            }
        }
    }

    /// How much more of the record being received to ask the caller for:
    /// exactly that, since a blocking read function waits for all of it.
    fn missing(&self) -> usize {
        match self.incoming.get(..RECORD_HEADER) {
            None => RECORD_HEADER - self.incoming.len(),
            Some(header) => {
                let length = u16::from_be_bytes([header[3], header[4]]) as usize;
                RECORD_HEADER + length - self.incoming.len()
            }
        }
    }

    /// Hands the received record to rustls.
    fn process(&mut self) -> Result<(), OSStatus> {
        let record = std::mem::take(&mut self.incoming);
        let tls = self.tls.as_mut().ok_or(status::INTERNAL)?;
        let mut rest = record.as_slice();
        while !rest.is_empty() {
            if tls.read_tls(&mut rest).is_err() {
                return Err(status::RECORD_OVERFLOW);
            }
            if let Err(error) = tls.process_new_packets() {
                return Err(status_of(&error));
            }
        }
        Ok(())
    }

    fn fail(&mut self, status: OSStatus) -> OSStatus {
        if status != status::WOULD_BLOCK {
            self.failure = Some(status);
            if status == status::CLOSED_GRACEFUL {
                self.state = State::Closed;
            }
        }
        status
    }
}

/// The status for a failure rustls found.
fn status_of(error: &rustls::Error) -> OSStatus {
    use rustls::{AlertDescription as Alert, Error, PeerIncompatible};
    match error {
        Error::InvalidCertificate(_) | Error::NoCertificatesPresented => status::CERT_CHAIN_INVALID,
        Error::PeerIncompatible(
            PeerIncompatible::ServerDoesNotSupportTls12Or13
            | PeerIncompatible::ServerTlsVersionIsDisabledByOurConfig,
        ) => status::PEER_PROTOCOL_VERSION,
        Error::PeerIncompatible(_) => status::NEGOTIATION,
        Error::AlertReceived(Alert::HandshakeFailure) => status::PEER_HANDSHAKE_FAIL,
        Error::AlertReceived(Alert::ProtocolVersion) => status::PEER_PROTOCOL_VERSION,
        Error::AlertReceived(_) => status::FATAL_ALERT,
        Error::DecryptError => status::BAD_RECORD_MAC,
        Error::PeerSentOversizedRecord => status::RECORD_OVERFLOW,
        Error::EncryptError | Error::FailedToGetRandomBytes => status::CRYPTO,
        Error::PeerMisbehaved(_)
        | Error::InvalidMessage(_)
        | Error::InappropriateMessage { .. }
        | Error::InappropriateHandshakeMessage { .. } => status::PROTOCOL,
        _ => status::INTERNAL,
    }
}

/// Judges the server's chain as the system would, or records it for a caller
/// that asked to. The proof that the server holds the leaf's key is not the
/// caller's to waive, and is always checked.
#[derive(Debug)]
struct Verifier {
    provider: CryptoProvider,
    events: Arc<Mutex<Events>>,
    peer_name: Option<String>,
    caller_decides: bool,
}

impl std::fmt::Debug for Events {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("Events")
    }
}

impl ServerCertVerifier for Verifier {
    fn verify_server_cert(
        &self,
        end_entity: &CertificateDer<'_>,
        intermediates: &[CertificateDer<'_>],
        _server_name: &ServerName<'_>,
        _ocsp_response: &[u8],
        _now: UnixTime,
    ) -> Result<ServerCertVerified, rustls::Error> {
        let chain: Vec<Vec<u8>> = std::iter::once(end_entity)
            .chain(intermediates)
            .map(|der| der.to_vec())
            .collect();
        let trusted =
            self.caller_decides || trust::trusts_server(&chain, self.peer_name.as_deref());
        self.events
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .server_chain = Some(chain);
        if trusted {
            Ok(ServerCertVerified::assertion())
        } else {
            Err(CertificateError::ApplicationVerificationFailure.into())
        }
    }

    fn verify_tls12_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        let algorithms = &self.provider.signature_verification_algorithms;
        rustls::crypto::verify_tls12_signature(message, cert, dss, algorithms)
    }

    fn verify_tls13_signature(
        &self,
        message: &[u8],
        cert: &CertificateDer<'_>,
        dss: &DigitallySignedStruct,
    ) -> Result<HandshakeSignatureValid, rustls::Error> {
        let algorithms = &self.provider.signature_verification_algorithms;
        rustls::crypto::verify_tls13_signature(message, cert, dss, algorithms)
    }

    fn supported_verify_schemes(&self) -> Vec<SignatureScheme> {
        self.provider
            .signature_verification_algorithms
            .supported_schemes()
    }
}

/// Answers a request for a client certificate with none, and notes it.
#[derive(Debug)]
struct NoCertificate(Arc<Mutex<Events>>);

impl ResolvesClientCert for NoCertificate {
    fn resolve(
        &self,
        _root_hint_subjects: &[&[u8]],
        _sigschemes: &[SignatureScheme],
    ) -> Option<Arc<rustls::sign::CertifiedKey>> {
        self.0
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .client_certificate_requested = true;
        None
    }

    fn has_certs(&self) -> bool {
        // Asked before `resolve`, which a `false` would keep from being called.
        true
    }
}

fn supported_ciphers() -> Vec<u16> {
    aws_lc_rs::ALL_CIPHER_SUITES
        .iter()
        .filter(|suite| suite.tls13().is_none())
        .map(|suite| u16::from(suite.suite()))
        .collect()
}

#[repr(C)]
struct Body {
    isa: *const Class,
    session: *mut Mutex<Session>,
}

fn class() -> &'static Class {
    static CLASS: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    let pointer = *CLASS.get_or_init(|| {
        let class = corefoundation::base::register(c"SSLContext", None, size_of::<Body>(), true);
        class.replace_method(
            objc::sel::get("dealloc"),
            dealloc as *const c_void,
            c"v16@0:8",
        );
        objc::class::ptr(class) as usize
    });
    // SAFETY: a class registered above and kept for the process.
    unsafe { objc::class::from_ptr(pointer as *const Class).expect("an SSLContext class") }
}

unsafe extern "C" fn dealloc(receiver: Id, _sel: objc::sel::Sel) {
    // SAFETY: this class's layout, and the session `SSLCreateContext` boxed.
    unsafe {
        drop(Box::from_raw((*(receiver as *mut Body)).session));
        objc::arc::finalize(receiver);
    }
}

/// The session of `context`, or `None` if it is not one.
///
/// Locked only between the caller's I/O functions, never across one: they call
/// back into the context they were called for.
///
/// # Safety
///
/// `context` is null or an object this runtime allocated, live for `'a`.
unsafe fn session<'a>(context: CFTypeRef) -> Option<&'a Mutex<Session>> {
    // SAFETY: the caller's guarantee.
    if context.is_null() || !unsafe { corefoundation::base::is_kind_of(context, class()) } {
        return None;
    }
    // SAFETY: a body of this class, whose session lives as long as it does.
    Some(unsafe { &*(*(context as *const Body)).session })
}

fn lock(session: &Mutex<Session>) -> MutexGuard<'_, Session> {
    session.lock().unwrap_or_else(|e| e.into_inner())
}

/// Offers the queued records to the caller's write function until it takes
/// them all or answers with a status of its own.
fn flush(session: &Mutex<Session>) -> OSStatus {
    loop {
        let (write, connection, pending) = {
            let mut session = lock(session);
            session.collect();
            if session.outgoing.is_empty() {
                return status::SUCCESS;
            }
            let Some(write) = session.write else {
                return status::PARAM;
            };
            (write, session.connection, session.outgoing.clone())
        };
        let mut taken = pending.len();
        // SAFETY: the function the caller set, on the buffer it describes.
        let result = unsafe {
            darwin::call_as_darwin!(write(
                connection as *const c_void,
                pending.as_ptr(),
                &mut taken
            ))
        };
        let taken = taken.min(pending.len());
        lock(session).outgoing.drain(..taken);
        if result != status::SUCCESS {
            return result;
        }
        if taken == 0 {
            return status::WOULD_BLOCK;
        }
    }
}

/// Receives one whole record through the caller's read function and processes
/// it. What arrives of a record before the function would block is kept.
fn receive(session: &Mutex<Session>) -> OSStatus {
    loop {
        let (read, connection, missing) = {
            let mut session = lock(session);
            let missing = session.missing();
            if missing == 0 {
                return match session.process() {
                    Ok(()) => status::SUCCESS,
                    Err(status) => status,
                };
            }
            let Some(read) = session.read else {
                return status::PARAM;
            };
            (read, session.connection, missing)
        };
        let mut buffer = vec![0u8; missing];
        let mut got = missing;
        // SAFETY: the function the caller set, on a buffer of the stated size.
        let result = unsafe {
            darwin::call_as_darwin!(read(
                connection as *const c_void,
                buffer.as_mut_ptr(),
                &mut got
            ))
        };
        let got = got.min(missing);
        lock(session).incoming.extend_from_slice(&buffer[..got]);
        if result != status::SUCCESS {
            return result;
        }
        if got == 0 {
            return status::WOULD_BLOCK;
        }
    }
}

/// `CFTypeID SSLContextGetTypeID(void)`.
pub extern "C" fn SSLContextGetTypeID() -> usize {
    corefoundation::base::type_id(class())
}

/// `SSLContextRef SSLCreateContext(CFAllocatorRef, SSLProtocolSide,
/// SSLConnectionType)`: null for a server or for datagrams, neither of which
/// this implements.
pub extern "C" fn SSLCreateContext(_allocator: CFTypeRef, side: i32, kind: i32) -> CFTypeRef {
    if side != CLIENT_SIDE || kind != STREAM_TYPE {
        eprintln!("rosemary: security: SSLCreateContext: only stream clients are supported");
        return std::ptr::null();
    }
    // SAFETY: `Body` is the registered layout.
    let body = unsafe { corefoundation::base::allocate::<Body>(class()) };
    if body.is_null() {
        return std::ptr::null();
    }
    // SAFETY: a freshly allocated body.
    unsafe { (*body).session = Box::into_raw(Box::new(Mutex::new(Session::new()))) };
    body as CFTypeRef
}

/// Runs `change` on a session that has not started, which is when its settings
/// may still change.
///
/// # Safety
///
/// As [`session`].
unsafe fn configure(context: CFTypeRef, change: impl FnOnce(&mut Session) -> OSStatus) -> OSStatus {
    // SAFETY: the caller's guarantee.
    let Some(session) = (unsafe { session(context) }) else {
        return status::PARAM;
    };
    let mut session = lock(session);
    if session.tls.is_some() {
        return status::BAD_REQUEST;
    }
    change(&mut session)
}

/// `OSStatus SSLSetIOFuncs(SSLContextRef, SSLReadFunc, SSLWriteFunc)`.
///
/// # Safety
///
/// `context` is null or live; the functions keep Secure Transport's contract.
pub unsafe extern "C" fn SSLSetIOFuncs(
    context: CFTypeRef,
    read: Option<ReadFunc>,
    write: Option<WriteFunc>,
) -> OSStatus {
    // SAFETY: the caller's guarantee.
    unsafe {
        configure(context, |session| {
            session.read = read;
            session.write = write;
            status::SUCCESS
        })
    }
}

/// `OSStatus SSLSetConnection(SSLContextRef, SSLConnectionRef)`.
///
/// # Safety
///
/// `context` is null or live.
pub unsafe extern "C" fn SSLSetConnection(
    context: CFTypeRef,
    connection: *const c_void,
) -> OSStatus {
    // SAFETY: the caller's guarantee.
    unsafe {
        configure(context, |session| {
            session.connection = connection as usize;
            status::SUCCESS
        })
    }
}

/// `OSStatus SSLGetConnection(SSLContextRef, SSLConnectionRef *)`.
///
/// # Safety
///
/// `context` is null or live, `connection` null or writable.
pub unsafe extern "C" fn SSLGetConnection(
    context: CFTypeRef,
    connection: *mut *const c_void,
) -> OSStatus {
    // SAFETY: the caller's guarantee.
    unsafe { answer(context, connection, |s| s.connection as *const c_void) }
}

/// Writes what `read` finds in the session to `out`.
///
/// # Safety
///
/// As [`session`], and `out` is null or writable.
unsafe fn answer<T>(context: CFTypeRef, out: *mut T, read: impl FnOnce(&Session) -> T) -> OSStatus {
    // SAFETY: the caller's guarantee.
    let Some(session) = (unsafe { session(context) }) else {
        return status::PARAM;
    };
    if out.is_null() {
        return status::PARAM;
    }
    let value = read(&lock(session));
    // SAFETY: writable, per the caller.
    unsafe { out.write(value) };
    status::SUCCESS
}

/// `OSStatus SSLSetSessionOption(SSLContextRef, SSLSessionOption, Boolean)`.
///
/// # Safety
///
/// `context` is null or live.
pub unsafe extern "C" fn SSLSetSessionOption(
    context: CFTypeRef,
    option: i32,
    value: u8,
) -> OSStatus {
    if !(0..=option::LAST).contains(&option) {
        return status::PARAM;
    }
    // SAFETY: the caller's guarantee.
    unsafe {
        configure(context, |session| {
            session.options &= !(1 << option);
            session.options |= u32::from(value != 0) << option;
            status::SUCCESS
        })
    }
}

/// `OSStatus SSLGetSessionOption(SSLContextRef, SSLSessionOption, Boolean *)`.
///
/// # Safety
///
/// `context` is null or live, `value` null or writable.
pub unsafe extern "C" fn SSLGetSessionOption(
    context: CFTypeRef,
    option: i32,
    value: *mut u8,
) -> OSStatus {
    if !(0..=option::LAST).contains(&option) {
        return status::PARAM;
    }
    // SAFETY: the caller's guarantee.
    unsafe { answer(context, value, |s| u8::from(s.has_option(option))) }
}

/// Whether Secure Transport takes `version` as a bound; TLS 1.3 it does not.
fn is_bound(version: i32) -> bool {
    matches!(
        version,
        protocol::TLS_1 | protocol::TLS_1_1 | protocol::TLS_1_2
    )
}

/// `OSStatus SSLSetProtocolVersionMin(SSLContextRef, SSLProtocol)`.
///
/// # Safety
///
/// `context` is null or live.
pub unsafe extern "C" fn SSLSetProtocolVersionMin(context: CFTypeRef, version: i32) -> OSStatus {
    if !is_bound(version) {
        return status::ILLEGAL_PARAM;
    }
    // SAFETY: the caller's guarantee.
    unsafe {
        configure(context, |session| {
            session.minimum = version;
            session.maximum = session.maximum.max(version);
            status::SUCCESS
        })
    }
}

/// `OSStatus SSLSetProtocolVersionMax(SSLContextRef, SSLProtocol)`.
///
/// # Safety
///
/// `context` is null or live.
pub unsafe extern "C" fn SSLSetProtocolVersionMax(context: CFTypeRef, version: i32) -> OSStatus {
    if !is_bound(version) {
        return status::ILLEGAL_PARAM;
    }
    if version < protocol::TLS_1_2 {
        eprintln!("rosemary: security: SSLSetProtocolVersionMax: TLS before 1.2 is not supported");
        return status::ILLEGAL_PARAM;
    }
    // SAFETY: the caller's guarantee.
    unsafe {
        configure(context, |session| {
            session.maximum = version;
            session.minimum = session.minimum.min(version);
            status::SUCCESS
        })
    }
}

/// `OSStatus SSLGetProtocolVersionMin(SSLContextRef, SSLProtocol *)`.
///
/// # Safety
///
/// `context` is null or live, `version` null or writable.
pub unsafe extern "C" fn SSLGetProtocolVersionMin(
    context: CFTypeRef,
    version: *mut i32,
) -> OSStatus {
    // SAFETY: the caller's guarantee.
    unsafe { answer(context, version, |s| s.minimum) }
}

/// `OSStatus SSLGetProtocolVersionMax(SSLContextRef, SSLProtocol *)`.
///
/// # Safety
///
/// `context` is null or live, `version` null or writable.
pub unsafe extern "C" fn SSLGetProtocolVersionMax(
    context: CFTypeRef,
    version: *mut i32,
) -> OSStatus {
    // SAFETY: the caller's guarantee.
    unsafe { answer(context, version, |s| s.maximum) }
}

/// `OSStatus SSLSetPeerDomainName(SSLContextRef, const char *, size_t)`.
///
/// # Safety
///
/// `context` is null or live, `name` null or readable for `length` bytes.
pub unsafe extern "C" fn SSLSetPeerDomainName(
    context: CFTypeRef,
    name: *const u8,
    length: usize,
) -> OSStatus {
    let name = if name.is_null() || length == 0 {
        None
    } else {
        // SAFETY: readable, per the caller.
        let bytes = unsafe { std::slice::from_raw_parts(name, length) };
        // The length may count a terminating NUL.
        let bytes = bytes.strip_suffix(&[0]).unwrap_or(bytes);
        Some(String::from_utf8_lossy(bytes).into_owned())
    };
    // SAFETY: the caller's guarantee.
    unsafe {
        configure(context, |session| {
            session.peer_name = name;
            status::SUCCESS
        })
    }
}

/// `OSStatus SSLSetALPNProtocols(SSLContextRef, CFArrayRef)`: the names as
/// strings, the preferred first.
///
/// # Safety
///
/// `context` and `protocols` are null or live.
pub unsafe extern "C" fn SSLSetALPNProtocols(context: CFTypeRef, protocols: CFTypeRef) -> OSStatus {
    if protocols.is_null() {
        return status::PARAM;
    }
    // SAFETY: a live array of strings, per the caller.
    let names: Vec<Vec<u8>> = unsafe {
        (0..corefoundation::api::CFArrayGetCount(protocols))
            .map(|i| corefoundation::api::CFArrayGetValueAtIndex(protocols, i))
            .map(|name| foundation::string::bytes(name as Id))
            .collect()
    };
    // The extension gives a name's length one byte, and no name none.
    if names
        .iter()
        .any(|name| name.is_empty() || name.len() > u8::MAX as usize)
    {
        return status::PARAM;
    }
    // SAFETY: the caller's guarantee.
    unsafe {
        configure(context, |session| {
            session.alpn = names;
            status::SUCCESS
        })
    }
}

/// `OSStatus SSLCopyALPNProtocols(SSLContextRef, CFArrayRef *)`: the one the
/// server chose, and `errSecParam` while it has chosen none.
///
/// # Safety
///
/// `context` is null or live, `protocols` null or writable.
pub unsafe extern "C" fn SSLCopyALPNProtocols(
    context: CFTypeRef,
    protocols: *mut CFTypeRef,
) -> OSStatus {
    // SAFETY: the caller's guarantee.
    let Some(session) = (unsafe { session(context) }) else {
        return status::PARAM;
    };
    if protocols.is_null() {
        return status::PARAM;
    }
    let chosen = lock(session)
        .tls
        .as_ref()
        .and_then(|tls| tls.alpn_protocol().map(<[u8]>::to_vec));
    let Some(chosen) = chosen else {
        // SAFETY: writable, per the caller.
        unsafe { protocols.write(std::ptr::null()) };
        return status::PARAM;
    };
    let name = corefoundation::string::from_bytes(&chosen, false);
    let array = corefoundation::collections::new_array(
        &[name],
        corefoundation::callbacks::Policy::from_type_callbacks(),
        false,
    );
    // SAFETY: the array took its own reference; writable, per the caller.
    unsafe {
        corefoundation::api::CFRelease(name);
        protocols.write(array);
    }
    status::SUCCESS
}

/// The width of the guest's `SSLCipherSuite`, which is 32 bits on Intel Macs
/// and 16 everywhere else.
fn cipher_width() -> usize {
    match darwin::sysctl::guest_arch() {
        darwin::sysctl::GuestArch::X86_64 => size_of::<u32>(),
        darwin::sysctl::GuestArch::Arm64 => size_of::<u16>(),
    }
}

/// Writes `cipher` as element `index` of the guest's array at `out`.
///
/// # Safety
///
/// `out` is writable there.
unsafe fn write_cipher(out: *mut c_void, index: usize, cipher: u16) {
    // SAFETY: the caller's guarantee.
    unsafe {
        if cipher_width() == size_of::<u32>() {
            out.cast::<u32>().add(index).write(u32::from(cipher));
        } else {
            out.cast::<u16>().add(index).write(cipher);
        }
    }
}

/// `OSStatus SSLGetNumberSupportedCiphers(SSLContextRef, size_t *)`.
///
/// # Safety
///
/// `context` is null or live, `count` null or writable.
pub unsafe extern "C" fn SSLGetNumberSupportedCiphers(
    context: CFTypeRef,
    count: *mut usize,
) -> OSStatus {
    // SAFETY: the caller's guarantee.
    unsafe { answer(context, count, |_| supported_ciphers().len()) }
}

/// `OSStatus SSLGetSupportedCiphers(SSLContextRef, SSLCipherSuite *, size_t *)`.
///
/// # Safety
///
/// `context` is null or live, `count` null or readable and writable, and
/// `ciphers` null or writable for `*count` elements.
pub unsafe extern "C" fn SSLGetSupportedCiphers(
    context: CFTypeRef,
    ciphers: *mut c_void,
    count: *mut usize,
) -> OSStatus {
    // SAFETY: the caller's guarantee.
    if unsafe { session(context) }.is_none() || ciphers.is_null() || count.is_null() {
        return status::PARAM;
    }
    let supported = supported_ciphers();
    // SAFETY: as the caller states.
    unsafe {
        if count.read() < supported.len() {
            return status::PARAM;
        }
        for (index, &cipher) in supported.iter().enumerate() {
            write_cipher(ciphers, index, cipher);
        }
        count.write(supported.len());
    }
    status::SUCCESS
}

/// `OSStatus SSLSetEnabledCiphers(SSLContextRef, const SSLCipherSuite *,
/// size_t)`. Suites this does not have are passed over, as Apple's are.
///
/// # Safety
///
/// `context` is null or live, `ciphers` null or readable for `count` elements.
pub unsafe extern "C" fn SSLSetEnabledCiphers(
    context: CFTypeRef,
    ciphers: *const c_void,
    count: usize,
) -> OSStatus {
    if ciphers.is_null() || count == 0 {
        return status::PARAM;
    }
    let supported = supported_ciphers();
    let enabled = (0..count)
        // SAFETY: readable, per the caller.
        .filter_map(|index| unsafe {
            if cipher_width() == size_of::<u32>() {
                u16::try_from(ciphers.cast::<u32>().add(index).read()).ok()
            } else {
                Some(ciphers.cast::<u16>().add(index).read())
            }
        })
        .filter(|cipher| supported.contains(cipher))
        .collect();
    // SAFETY: the caller's guarantee.
    unsafe {
        configure(context, |session| {
            session.ciphers = enabled;
            status::SUCCESS
        })
    }
}

/// `OSStatus SSLSetDiffieHellmanParams(SSLContextRef, const void *, size_t)`:
/// a server's parameters, which a client has no use for.
///
/// # Safety
///
/// `context` is null or live.
pub unsafe extern "C" fn SSLSetDiffieHellmanParams(
    context: CFTypeRef,
    _params: *const c_void,
    _length: usize,
) -> OSStatus {
    // SAFETY: the caller's guarantee.
    unsafe { configure(context, |_| status::SUCCESS) }
}

/// `OSStatus SSLSetClientSideAuthenticate(SSLContextRef, SSLAuthenticate)`:
/// only a server asks its client for a certificate.
///
/// # Safety
///
/// None: the context is always a client.
pub unsafe extern "C" fn SSLSetClientSideAuthenticate(
    _context: CFTypeRef,
    _authenticate: i32,
) -> OSStatus {
    status::PARAM
}

/// `OSStatus SSLSetCertificate(SSLContextRef, CFArrayRef)`: none is a client's
/// default; there is no `SecIdentity` here to present one with.
///
/// # Safety
///
/// Both are null or live.
pub unsafe extern "C" fn SSLSetCertificate(
    context: CFTypeRef,
    certificates: CFTypeRef,
) -> OSStatus {
    // SAFETY: the caller's guarantee.
    if unsafe { session(context) }.is_none() {
        return status::PARAM;
    }
    // SAFETY: a live array, per the caller.
    if certificates.is_null() || unsafe { corefoundation::api::CFArrayGetCount(certificates) } == 0
    {
        return status::SUCCESS;
    }
    eprintln!("rosemary: security: SSLSetCertificate: client certificates are not supported");
    status::UNIMPLEMENTED
}

/// `OSStatus SecPKCS12Import(CFDataRef, CFDictionaryRef, CFArrayRef *)`.
///
/// # Safety
///
/// `items` is null or writable.
pub unsafe extern "C" fn SecPKCS12Import(
    _data: CFTypeRef,
    _options: CFTypeRef,
    items: *mut CFTypeRef,
) -> OSStatus {
    eprintln!("rosemary: security: SecPKCS12Import: identities are not supported");
    if !items.is_null() {
        // SAFETY: writable, per the caller.
        unsafe { items.write(std::ptr::null()) };
    }
    status::UNIMPLEMENTED
}

/// `OSStatus SSLGetSessionState(SSLContextRef, SSLSessionState *)`.
///
/// # Safety
///
/// `context` is null or live, `state` null or writable.
pub unsafe extern "C" fn SSLGetSessionState(context: CFTypeRef, state: *mut i32) -> OSStatus {
    // SAFETY: the caller's guarantee.
    unsafe { answer(context, state, |s| s.state as i32) }
}

/// `OSStatus SSLGetNegotiatedProtocolVersion(SSLContextRef, SSLProtocol *)`.
///
/// # Safety
///
/// `context` is null or live, `version` null or writable.
pub unsafe extern "C" fn SSLGetNegotiatedProtocolVersion(
    context: CFTypeRef,
    version: *mut i32,
) -> OSStatus {
    // SAFETY: the caller's guarantee.
    unsafe {
        answer(context, version, |session| {
            match session.tls.as_ref().and_then(|tls| tls.protocol_version()) {
                Some(rustls::ProtocolVersion::TLSv1_2) => protocol::TLS_1_2,
                _ => protocol::UNKNOWN,
            }
        })
    }
}

/// `OSStatus SSLGetNegotiatedCipher(SSLContextRef, SSLCipherSuite *)`.
///
/// # Safety
///
/// `context` is null or live, `cipher` null or writable.
pub unsafe extern "C" fn SSLGetNegotiatedCipher(
    context: CFTypeRef,
    cipher: *mut c_void,
) -> OSStatus {
    // SAFETY: the caller's guarantee.
    let Some(session) = (unsafe { session(context) }) else {
        return status::PARAM;
    };
    if cipher.is_null() {
        return status::PARAM;
    }
    let chosen = lock(session)
        .tls
        .as_ref()
        .and_then(|tls| tls.negotiated_cipher_suite());
    let Some(chosen) = chosen else {
        return status::BAD_REQUEST;
    };
    // SAFETY: writable, per the caller.
    unsafe { write_cipher(cipher, 0, u16::from(chosen.suite())) };
    status::SUCCESS
}

/// `OSStatus SSLCopyPeerTrust(SSLContextRef, SecTrustRef *)`: null, with
/// success, until the server has sent its chain.
///
/// # Safety
///
/// `context` is null or live, `trust` null or writable.
pub unsafe extern "C" fn SSLCopyPeerTrust(context: CFTypeRef, trust: *mut CFTypeRef) -> OSStatus {
    // SAFETY: the caller's guarantee.
    unsafe {
        answer(context, trust, |session| {
            let chain = session.events().server_chain.clone();
            chain.map_or(std::ptr::null(), |chain| {
                trust::for_server(chain, session.peer_name.clone())
            })
        })
    }
}

/// `OSStatus SSLHandshake(SSLContextRef)`.
///
/// The client's answer to the server's chain is not sent until the caller, if
/// it asked for the break, comes back.
///
/// # Safety
///
/// `context` is null or live, with I/O functions and a connection set.
pub unsafe extern "C" fn SSLHandshake(context: CFTypeRef) -> OSStatus {
    // SAFETY: the caller's guarantee.
    let Some(session) = (unsafe { session(context) }) else {
        return status::PARAM;
    };
    {
        let mut session = lock(session);
        if let Some(failure) = session.failure {
            return failure;
        }
        // Asked again once done, Apple looks for a renegotiation, finds
        // nothing to read, and says so.
        if session.state == State::Connected {
            return status::WOULD_BLOCK;
        }
        if session.state == State::Closed {
            return status::CLOSED_ABORT;
        }
        if let Err(status) = session.start() {
            return session.fail(status);
        }
    }
    loop {
        if let Some(stop) = pending_break(&mut lock(session)) {
            return stop;
        }
        let flushed = flush(session);
        if flushed != status::SUCCESS {
            return lock(session).fail(flushed);
        }
        {
            let mut session = lock(session);
            if session
                .tls
                .as_ref()
                .is_some_and(|tls| !tls.is_handshaking())
            {
                session.state = State::Connected;
                return status::SUCCESS;
            }
        }
        let received = receive(session);
        if received != status::SUCCESS {
            // The alert that says why goes out before the caller hears.
            if received != status::WOULD_BLOCK {
                flush(session);
            }
            return lock(session).fail(received);
        }
    }
}

/// The break the caller asked for and has not had yet, if the handshake has
/// reached one.
fn pending_break(session: &mut Session) -> Option<OSStatus> {
    let (authenticated, requested) = {
        let events = session.events();
        let authenticated = events.server_chain.is_some();
        // The request comes earlier in the server's flight, but the server is
        // judged first.
        (
            authenticated,
            authenticated && events.client_certificate_requested,
        )
    };
    if authenticated && !session.told_server_auth {
        session.told_server_auth = true;
        if session.has_option(option::BREAK_ON_SERVER_AUTH) {
            return Some(status::PEER_AUTH_COMPLETED);
        }
    }
    if requested && !session.told_client_certificate {
        session.told_client_certificate = true;
        if session.has_option(option::BREAK_ON_CERT_REQUESTED) {
            return Some(status::CLIENT_CERT_REQUESTED);
        }
    }
    None
}

/// Runs the handshake if it is not done, as reading and writing do.
///
/// # Safety
///
/// As [`SSLHandshake`].
unsafe fn connected(context: CFTypeRef, session: &Mutex<Session>) -> OSStatus {
    let state = lock(session).state;
    match state {
        State::Connected => status::SUCCESS,
        // SAFETY: the caller's guarantee.
        State::Idle | State::Handshake => unsafe { SSLHandshake(context) },
        State::Closed => status::CLOSED_GRACEFUL,
    }
}

/// `OSStatus SSLWrite(SSLContextRef, const void *, size_t, size_t *processed)`.
///
/// All of `data` is taken unless earlier records still wait, and then none is.
/// `errSSLWouldBlock` with everything taken means the records are queued, for
/// the next call to send.
///
/// # Safety
///
/// `context` is null or live, `data` readable for `length` bytes, `processed`
/// null or writable.
pub unsafe extern "C" fn SSLWrite(
    context: CFTypeRef,
    data: *const u8,
    length: usize,
    processed: *mut usize,
) -> OSStatus {
    // SAFETY: the caller's guarantee.
    let Some(session) = (unsafe { session(context) }) else {
        return status::PARAM;
    };
    if processed.is_null() || (data.is_null() && length != 0) {
        return status::PARAM;
    }
    // SAFETY: writable, per the caller.
    unsafe { processed.write(0) };
    // SAFETY: the caller's guarantee.
    let ready = unsafe { connected(context, session) };
    if ready != status::SUCCESS {
        return ready;
    }
    let queued = flush(session);
    if queued != status::SUCCESS {
        return queued;
    }
    if length == 0 {
        return status::SUCCESS;
    }
    // SAFETY: readable, per the caller.
    let data = unsafe { std::slice::from_raw_parts(data, length) };
    {
        let mut session = lock(session);
        let Some(tls) = session.tls.as_mut() else {
            return status::INTERNAL;
        };
        if std::io::Write::write_all(&mut tls.writer(), data).is_err() {
            return status::INTERNAL;
        }
    }
    // SAFETY: writable, per the caller.
    unsafe { processed.write(length) };
    flush(session)
}

/// `OSStatus SSLRead(SSLContextRef, void *, size_t, size_t *processed)`.
///
/// Answers with what one record holds rather than waiting to fill `data`.
///
/// # Safety
///
/// `context` is null or live, `data` writable for `length` bytes, `processed`
/// null or writable.
pub unsafe extern "C" fn SSLRead(
    context: CFTypeRef,
    data: *mut u8,
    length: usize,
    processed: *mut usize,
) -> OSStatus {
    // SAFETY: the caller's guarantee.
    let Some(session) = (unsafe { session(context) }) else {
        return status::PARAM;
    };
    if processed.is_null() || (data.is_null() && length != 0) {
        return status::PARAM;
    }
    // SAFETY: writable, per the caller.
    unsafe { processed.write(0) };
    if length == 0 {
        return status::SUCCESS;
    }
    // SAFETY: the caller's guarantee.
    let ready = unsafe { connected(context, session) };
    if ready != status::SUCCESS {
        return ready;
    }
    // SAFETY: writable, per the caller; zeroed so that it is initialized.
    let buffer = unsafe {
        data.write_bytes(0, length);
        std::slice::from_raw_parts_mut(data, length)
    };
    loop {
        {
            let mut session = lock(session);
            let Some(tls) = session.tls.as_mut() else {
                return status::INTERNAL;
            };
            // No plaintext yet is an error of kind `WouldBlock`; an end is a
            // read of nothing, once the peer has said goodbye.
            match std::io::Read::read(&mut tls.reader(), buffer) {
                Ok(0) => return session.fail(status::CLOSED_GRACEFUL),
                Ok(count) => {
                    // SAFETY: writable, per the caller.
                    unsafe { processed.write(count) };
                    return status::SUCCESS;
                }
                Err(_) => {
                    if let Some(failure) = session.failure {
                        return failure;
                    }
                }
            }
        }
        let received = receive(session);
        if received != status::SUCCESS {
            return lock(session).fail(received);
        }
        // An answer the record called for, such as to a renegotiation.
        flush(session);
    }
}

/// `OSStatus SSLGetBufferedReadSize(SSLContextRef, size_t *)`: plaintext that
/// `SSLRead` can answer with no I/O.
///
/// # Safety
///
/// `context` is null or live, `size` null or writable.
pub unsafe extern "C" fn SSLGetBufferedReadSize(context: CFTypeRef, size: *mut usize) -> OSStatus {
    // SAFETY: the caller's guarantee.
    let Some(session) = (unsafe { session(context) }) else {
        return status::PARAM;
    };
    if size.is_null() {
        return status::PARAM;
    }
    let buffered = lock(session)
        .tls
        .as_mut()
        .and_then(|tls| tls.process_new_packets().ok())
        .map_or(0, |io| io.plaintext_bytes_to_read());
    // SAFETY: writable, per the caller.
    unsafe { size.write(buffered) };
    status::SUCCESS
}

/// `OSStatus SSLClose(SSLContextRef)`: says goodbye, and leaves the connection
/// itself to its owner.
///
/// # Safety
///
/// `context` is null or live.
pub unsafe extern "C" fn SSLClose(context: CFTypeRef) -> OSStatus {
    // SAFETY: the caller's guarantee.
    let Some(session) = (unsafe { session(context) }) else {
        return status::PARAM;
    };
    let speaking = {
        let mut session = lock(session);
        let speaking = session.state == State::Connected;
        if speaking && let Some(tls) = session.tls.as_mut() {
            tls.send_close_notify();
        }
        session.state = State::Closed;
        speaking
    };
    if speaking {
        flush(session)
    } else {
        status::SUCCESS
    }
}

/// The PKCS #12 option and result keys, as (Mach-O name, value).
pub const KEYS: &[(&str, &str)] = &[
    ("_kSecImportExportPassphrase", "passphrase"),
    ("_kSecImportExportKeychain", "keychain"),
    ("_kSecImportToMemoryOnly", "memory"),
    ("_kSecImportItemIdentity", "identity"),
    ("_kSecImportItemCertChain", "chain"),
];

exports::exports! {
    functions {
        "SSLContextGetTypeID" => SSLContextGetTypeID,
        "SSLCreateContext" => SSLCreateContext,
        "SSLSetIOFuncs" => SSLSetIOFuncs,
        "SSLSetConnection" => SSLSetConnection,
        "SSLGetConnection" => SSLGetConnection,
        "SSLSetSessionOption" => SSLSetSessionOption,
        "SSLGetSessionOption" => SSLGetSessionOption,
        "SSLSetProtocolVersionMin" => SSLSetProtocolVersionMin,
        "SSLSetProtocolVersionMax" => SSLSetProtocolVersionMax,
        "SSLGetProtocolVersionMin" => SSLGetProtocolVersionMin,
        "SSLGetProtocolVersionMax" => SSLGetProtocolVersionMax,
        "SSLSetPeerDomainName" => SSLSetPeerDomainName,
        "SSLSetALPNProtocols" => SSLSetALPNProtocols,
        "SSLCopyALPNProtocols" => SSLCopyALPNProtocols,
        "SSLGetNumberSupportedCiphers" => SSLGetNumberSupportedCiphers,
        "SSLGetSupportedCiphers" => SSLGetSupportedCiphers,
        "SSLSetEnabledCiphers" => SSLSetEnabledCiphers,
        "SSLSetDiffieHellmanParams" => SSLSetDiffieHellmanParams,
        "SSLSetClientSideAuthenticate" => SSLSetClientSideAuthenticate,
        "SSLSetCertificate" => SSLSetCertificate,
        "SecPKCS12Import" => SecPKCS12Import,
        "SSLGetSessionState" => SSLGetSessionState,
        "SSLGetNegotiatedProtocolVersion" => SSLGetNegotiatedProtocolVersion,
        "SSLGetNegotiatedCipher" => SSLGetNegotiatedCipher,
        "SSLCopyPeerTrust" => SSLCopyPeerTrust,
        "SSLHandshake" => SSLHandshake,
        "SSLWrite" => SSLWrite,
        "SSLRead" => SSLRead,
        "SSLGetBufferedReadSize" => SSLGetBufferedReadSize,
        "SSLClose" => SSLClose,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rustls::pki_types::{PrivateKeyDer, PrivatePkcs8KeyDer};
    use rustls::{ServerConfig, ServerConnection};
    use std::io::{Read, Write};

    /// The name `testdata/server.der` is for, issued by `testdata/root.der`.
    /// Both are valid for a century from their making.
    const SERVER_NAME: &str = "rosemary.test";

    /// The far end of a connection, which the I/O functions talk to directly.
    fn server() -> ServerConnection {
        let config = ServerConfig::builder_with_provider(Arc::new(aws_lc_rs::default_provider()))
            .with_protocol_versions(&[&rustls::version::TLS12])
            .expect("TLS 1.2")
            .with_no_client_auth()
            .with_single_cert(
                vec![CertificateDer::from_slice(include_bytes!(
                    "testdata/server.der"
                ))],
                PrivateKeyDer::Pkcs8(PrivatePkcs8KeyDer::from(
                    include_bytes!("testdata/server.key.der").as_slice(),
                )),
            )
            .expect("the fixture's certificate and key");
        ServerConnection::new(Arc::new(config)).expect("a server")
    }

    unsafe extern "C" fn read(
        connection: *const c_void,
        data: *mut u8,
        length: *mut usize,
    ) -> OSStatus {
        // SAFETY: the server `client` was given, and Secure Transport's buffer.
        unsafe {
            let server = &mut *(connection as *mut ServerConnection);
            let wanted = *length;
            let mut buffer = std::slice::from_raw_parts_mut(data, wanted);
            while !buffer.is_empty() && server.wants_write() {
                // `write_tls` offers whole records; take what fits of them.
                server.write_tls(&mut buffer).expect("a slice takes bytes");
            }
            *length = wanted - buffer.len();
            match *length == wanted {
                true => status::SUCCESS,
                false => status::WOULD_BLOCK,
            }
        }
    }

    unsafe extern "C" fn write(
        connection: *const c_void,
        data: *const u8,
        length: *mut usize,
    ) -> OSStatus {
        // SAFETY: as in `read`.
        unsafe {
            let server = &mut *(connection as *mut ServerConnection);
            let mut records = std::slice::from_raw_parts(data, *length);
            while !records.is_empty() {
                server.read_tls(&mut records).expect("room for a record");
                // A refusal is the client's to report.
                let _ = server.process_new_packets();
            }
        }
        status::SUCCESS
    }

    /// A client of `server`, which has to outlive it.
    fn client(server: &mut ServerConnection) -> CFTypeRef {
        objc::bootstrap();
        // SAFETY: a context this makes, and a name's bytes.
        unsafe {
            let context = SSLCreateContext(std::ptr::null(), CLIENT_SIDE, STREAM_TYPE);
            SSLSetIOFuncs(context, Some(read), Some(write));
            SSLSetConnection(context, std::ptr::from_mut(server).cast());
            SSLSetPeerDomainName(context, SERVER_NAME.as_ptr(), SERVER_NAME.len());
            context
        }
    }

    #[test]
    fn a_server_the_system_does_not_know_is_refused() {
        let mut server = server();
        let context = client(&mut server);
        // SAFETY: the context just made.
        unsafe {
            assert_eq!(SSLHandshake(context), status::CERT_CHAIN_INVALID);
            assert_eq!(
                SSLHandshake(context),
                status::CERT_CHAIN_INVALID,
                "a failed session stays failed"
            );
            corefoundation::api::CFRelease(context);
        }
    }

    #[test]
    fn a_caller_that_judges_the_server_itself_can_go_on_to_exchange_data() {
        let mut server = server();
        let context = client(&mut server);
        // SAFETY: the context just made, and this test's own buffers.
        unsafe {
            SSLSetSessionOption(context, option::BREAK_ON_SERVER_AUTH, 1);
            assert_eq!(SSLHandshake(context), status::PEER_AUTH_COMPLETED);
            let mut trust = std::ptr::null();
            assert_eq!(SSLCopyPeerTrust(context, &mut trust), status::SUCCESS);
            assert_eq!(trust::SecTrustGetCertificateCount(trust), 1);
            corefoundation::api::CFRelease(trust);
            assert_eq!(SSLHandshake(context), status::SUCCESS);

            let mut count = 0;
            assert_eq!(
                SSLWrite(context, b"ping".as_ptr(), 4, &mut count),
                status::SUCCESS
            );
            assert_eq!(count, 4);
            let mut received = [0; 4];
            server.reader().read_exact(&mut received).expect("the ping");
            assert_eq!(&received, b"ping");

            let read = || {
                let (mut buffer, mut count) = ([0u8; 16], 0);
                let status = SSLRead(context, buffer.as_mut_ptr(), buffer.len(), &mut count);
                (status, buffer[..count].to_vec())
            };
            assert_eq!(read(), (status::WOULD_BLOCK, vec![]));
            server.writer().write_all(b"pong").expect("room");
            assert_eq!(read(), (status::SUCCESS, b"pong".to_vec()));
            server.send_close_notify();
            assert_eq!(read(), (status::CLOSED_GRACEFUL, vec![]));
            corefoundation::api::CFRelease(context);
        }
    }
}
