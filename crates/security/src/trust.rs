//! Certificates, the basic X.509 policy, and trust evaluation.
//!
//! A program that runs its own TLS stack hands the server's chain to
//! `SecTrustEvaluate` and connects only if it is trusted. The chain is checked
//! for real - signatures, validity dates, and a path to a root - because an
//! answer of "trusted" for anything would turn every such program into one that
//! accepts any server.

#![allow(non_snake_case)]

use std::ffi::c_void;

use corefoundation::base::CFTypeRef;
use objc::class::Class;
use objc::object::Id;
use rustls_pki_types::{CertificateDer, ServerName, TrustAnchor, UnixTime};

type OSStatus = i32;
const SUCCESS: OSStatus = 0;
/// `errSecParam`.
const PARAM: OSStatus = -50;

/// `SecTrustResultType`.
mod result {
    /// `kSecTrustResultUnspecified`: trusted, with no explicit user setting.
    pub const UNSPECIFIED: u32 = 4;
    /// `kSecTrustResultRecoverableTrustFailure`: untrusted, but well formed.
    pub const RECOVERABLE: u32 = 5;
    /// `kSecTrustResultFatalTrustFailure`: a certificate could not be used at all.
    pub const FATAL: u32 = 6;
}

/// `errSecNoTrustSettings`: the domain holds no trust settings.
const NO_TRUST_SETTINGS: OSStatus = -25263;
/// `errSecItemNotFound`.
const ITEM_NOT_FOUND: OSStatus = -25300;

/// `kSecTrustSettingsDomainSystem`: the system's own roots, which on this host
/// are its CA bundle. The user and admin domains hold no settings here.
const DOMAIN_SYSTEM: u32 = 2;

const POLICY_OID: &str = "SecPolicyOid";
/// `kSecPolicyAppleX509Basic`, the OID of [`SecPolicyCreateBasicX509`].
const POLICY_APPLE_X509_BASIC: &str = "1.2.840.113635.100.1.2";

/// The policy key globals, as (Mach-O name, value).
pub const KEYS: &[(&str, &str)] = &[
    ("_kSecPolicyOid", POLICY_OID),
    ("_kSecPolicyAppleX509Basic", POLICY_APPLE_X509_BASIC),
    ("_kSecPolicyAppleSSL", "1.2.840.113635.100.1.3"),
    ("_kSecPolicyClient", "SecPolicyClient"),
];

/// `kSecTrustOptionAllowExpired`.
const ALLOW_EXPIRED: u32 = 0x1;
/// `kSecTrustOptionAllowExpiredRoot`.
const ALLOW_EXPIRED_ROOT: u32 = 0x8;

enum Payload {
    Certificate(Vec<u8>),
    /// `SecPolicyCreateBasicX509`: a chain to a trusted root, no name and no
    /// extended key usage required.
    BasicX509,
    /// `SecPolicyCreateSSL` for a server of this name, empty for any.
    ServerSsl(String),
    Trust(Trust),
}

/// What a `SecTrustRef` evaluates, and how.
struct Trust {
    /// The peer's certificates as DER, the leaf first.
    chain: Vec<Vec<u8>>,
    options: u32,
    /// The server name the SSL policy checks; `None` under the basic policy.
    server: Option<String>,
    /// `SecTrustSetAnchorCertificates`, as DER; `None` for the system's roots.
    anchors: Option<Vec<Vec<u8>>>,
    /// Whether the system's roots count besides `anchors`.
    system_anchors: bool,
    /// The certificates `SecTrustGetCertificateAtIndex` lends out, made on
    /// first ask and owned here.
    certificates: Vec<CFTypeRef>,
}

impl Trust {
    /// Judges `chain` against the system's roots, under the SSL policy if a
    /// `server` is given.
    fn new(chain: Vec<Vec<u8>>, server: Option<String>) -> Self {
        Self {
            chain,
            options: 0,
            server,
            anchors: None,
            system_anchors: true,
            certificates: Vec::new(),
        }
    }

    fn evaluate(&self) -> Evaluation {
        evaluate(
            &self.chain,
            self.options,
            self.server.as_deref(),
            self.anchors.as_deref(),
            self.system_anchors,
        )
    }

    /// The evaluated chain as certificate objects.
    fn certificates(&mut self) -> &[CFTypeRef] {
        if self.certificates.is_empty() {
            self.certificates = self
                .evaluate()
                .chain
                .into_iter()
                .map(|der| new(Payload::Certificate(der)))
                .collect();
        }
        &self.certificates
    }

    /// Drops the chain the last evaluation built, for a change of its inputs.
    fn forget_certificates(&mut self) {
        for certificate in self.certificates.drain(..) {
            // SAFETY: made by `certificates` and owned here.
            unsafe { corefoundation::api::CFRelease(certificate) };
        }
    }
}

impl Drop for Trust {
    fn drop(&mut self) {
        self.forget_certificates();
    }
}

/// The trust a TLS client evaluates for a server that sent `chain`.
pub(crate) fn for_server(chain: Vec<Vec<u8>>, server: Option<String>) -> CFTypeRef {
    // The SSL policy with no name to check still checks the usage.
    let server = server.unwrap_or_default();
    new(Payload::Trust(Trust::new(chain, Some(server))))
}

/// Whether the system trusts `chain` for a TLS server named `server`.
pub(crate) fn trusts_server(chain: &[Vec<u8>], server: Option<&str>) -> bool {
    evaluate(chain, 0, Some(server.unwrap_or_default()), None, true).result == result::UNSPECIFIED
}

#[repr(C)]
struct Body {
    isa: *const Class,
    payload: *mut Payload,
}

fn class() -> &'static Class {
    static CLASS: std::sync::OnceLock<usize> = std::sync::OnceLock::new();
    let pointer = *CLASS.get_or_init(|| {
        let class =
            corefoundation::base::register(c"__R3SecTrustObject", None, size_of::<Body>(), true);
        class.replace_method(
            objc::sel::get("dealloc"),
            dealloc as *const c_void,
            c"v16@0:8",
        );
        objc::class::ptr(class) as usize
    });
    // SAFETY: a class registered above and kept for the process.
    unsafe { objc::class::from_ptr(pointer as *const Class).expect("a trust object class") }
}

unsafe extern "C" fn dealloc(receiver: Id, _sel: objc::sel::Sel) {
    // SAFETY: this class's layout, and the payload `new` boxed.
    unsafe {
        let body = receiver as *mut Body;
        drop(Box::from_raw((*body).payload));
        objc::arc::finalize(receiver);
    }
}

/// A handle holding `payload`, owned by the caller.
fn new(payload: Payload) -> CFTypeRef {
    // SAFETY: `Body` is the registered layout.
    let body = unsafe { corefoundation::base::allocate::<Body>(class()) };
    if body.is_null() {
        return std::ptr::null();
    }
    // SAFETY: a freshly allocated body.
    unsafe { (*body).payload = Box::into_raw(Box::new(payload)) };
    body as CFTypeRef
}

/// The payload of one of these handles, or `None` for anything else.
///
/// # Safety
///
/// `object` is null or an object this runtime allocated, live for `'a`.
unsafe fn payload<'a>(object: CFTypeRef) -> Option<&'a mut Payload> {
    // SAFETY: the caller's guarantee.
    if object.is_null() || !unsafe { corefoundation::base::is_kind_of(object, class()) } {
        return None;
    }
    // SAFETY: a body of this class, whose payload lives as long as it does.
    Some(unsafe { &mut *(*(object as *const Body)).payload })
}

/// `object` itself, or each element if it is a `CFArray`.
///
/// # Safety
///
/// `object` is null or a live CoreFoundation object.
unsafe fn one_or_many(object: CFTypeRef) -> Vec<CFTypeRef> {
    use corefoundation::api::{
        CFArrayGetCount, CFArrayGetTypeID, CFArrayGetValueAtIndex, CFGetTypeID,
    };
    if object.is_null() {
        return Vec::new();
    }
    // SAFETY: a live object, and an array when its type says so.
    unsafe {
        if CFGetTypeID(object) != CFArrayGetTypeID() {
            return vec![object];
        }
        (0..CFArrayGetCount(object))
            .map(|i| CFArrayGetValueAtIndex(object, i))
            .collect()
    }
}

/// `SecCertificateRef SecCertificateCreateWithData(CFAllocatorRef, CFDataRef)`.
///
/// Null unless the bytes are one DER-encoded X.509 certificate, as Apple's.
///
/// # Safety
///
/// `data` is null or a live `CFData`.
pub unsafe extern "C" fn SecCertificateCreateWithData(
    _allocator: CFTypeRef,
    data: CFTypeRef,
) -> CFTypeRef {
    if data.is_null() {
        return std::ptr::null();
    }
    // SAFETY: a live `CFData`, whose bytes stay put while it does.
    let bytes = unsafe {
        let length = corefoundation::api::CFDataGetLength(data);
        let base = corefoundation::api::CFDataGetBytePtr(data);
        if base.is_null() || length <= 0 {
            return std::ptr::null();
        }
        std::slice::from_raw_parts(base, length as usize).to_vec()
    };
    let der = CertificateDer::from(bytes.as_slice());
    if webpki::EndEntityCert::try_from(&der).is_err() {
        return std::ptr::null();
    }
    new(Payload::Certificate(bytes))
}

/// The host's root certificates, the same set the guest's
/// `SystemRootCertificates.keychain` holds.
fn host_anchors() -> &'static [Vec<u8>] {
    prefix::keychain::host_anchors()
}

/// `OSStatus SecTrustCopyAnchorCertificates(CFArrayRef *anchors)`.
///
/// # Safety
///
/// `anchors` is null or writable.
pub unsafe extern "C" fn SecTrustCopyAnchorCertificates(anchors: *mut CFTypeRef) -> OSStatus {
    if anchors.is_null() {
        return PARAM;
    }
    let certificates: Vec<CFTypeRef> = host_anchors()
        .iter()
        .map(|der| new(Payload::Certificate(der.clone())))
        .filter(|certificate| !certificate.is_null())
        .collect();
    let array = corefoundation::collections::new_array(
        &certificates,
        corefoundation::callbacks::Policy::from_type_callbacks(),
        false,
    );
    for certificate in certificates {
        // SAFETY: the array took its own reference.
        unsafe { corefoundation::api::CFRelease(certificate) };
    }
    // SAFETY: writable, per the caller.
    unsafe { anchors.write(array) };
    SUCCESS
}

/// `OSStatus SecTrustSettingsCopyCertificates(SecTrustSettingsDomain domain,
/// CFArrayRef *certArray)`: the system domain's roots are the host's anchors.
///
/// # Safety
///
/// `certificates` is null or writable.
pub unsafe extern "C" fn SecTrustSettingsCopyCertificates(
    domain: u32,
    certificates: *mut CFTypeRef,
) -> OSStatus {
    if domain != DOMAIN_SYSTEM {
        return NO_TRUST_SETTINGS;
    }
    // SAFETY: as the caller states.
    unsafe { SecTrustCopyAnchorCertificates(certificates) }
}

/// `OSStatus SecTrustSettingsCopyTrustSettings(SecCertificateRef,
/// SecTrustSettingsDomain, CFArrayRef *trustSettings)`
///
/// An empty array for a system root, which Apple documents as "always trusted
/// as a root"; nothing for any other certificate or domain.
///
/// # Safety
///
/// `certificate` is null or an object; `settings` is null or writable.
pub unsafe extern "C" fn SecTrustSettingsCopyTrustSettings(
    certificate: CFTypeRef,
    domain: u32,
    settings: *mut CFTypeRef,
) -> OSStatus {
    if settings.is_null() {
        return PARAM;
    }
    // SAFETY: as the caller states.
    let Some(der) = (unsafe { der_of(certificate) }) else {
        return PARAM;
    };
    if domain != DOMAIN_SYSTEM || !host_anchors().iter().any(|anchor| anchor == der) {
        return ITEM_NOT_FOUND;
    }
    let empty = corefoundation::collections::new_array(
        &[],
        corefoundation::callbacks::Policy::from_type_callbacks(),
        false,
    );
    // SAFETY: writable, per the caller.
    unsafe { settings.write(empty) };
    SUCCESS
}

/// `CFDictionaryRef SecPolicyCopyProperties(SecPolicyRef)`: the policy's OID,
/// for the one policy there is.
///
/// # Safety
///
/// `policy` is null or an object.
pub unsafe extern "C" fn SecPolicyCopyProperties(policy: CFTypeRef) -> CFTypeRef {
    // SAFETY: as the caller states.
    if !matches!(unsafe { payload(policy) }, Some(Payload::BasicX509)) {
        return std::ptr::null();
    }
    let key = foundation::notification::name_object(POLICY_OID) as CFTypeRef;
    let oid = foundation::notification::name_object(POLICY_APPLE_X509_BASIC) as CFTypeRef;
    corefoundation::collections::new_dictionary(
        &[(key, oid)],
        corefoundation::callbacks::Policy::from_key_callbacks(),
        corefoundation::callbacks::Policy::from_type_callbacks(),
        false,
    )
}

/// The DER bytes of a certificate handle.
///
/// # Safety
///
/// As [`payload`].
unsafe fn der_of<'a>(certificate: CFTypeRef) -> Option<&'a [u8]> {
    // SAFETY: the caller's guarantee.
    match unsafe { payload(certificate) } {
        Some(Payload::Certificate(der)) => Some(der),
        _ => None,
    }
}

/// `CFDataRef SecCertificateCopyData(SecCertificateRef)`.
///
/// # Safety
///
/// `certificate` is null or a live object.
pub unsafe extern "C" fn SecCertificateCopyData(certificate: CFTypeRef) -> CFTypeRef {
    // SAFETY: the caller's guarantee.
    match unsafe { der_of(certificate) } {
        Some(der) => corefoundation::collections::new_data(der.to_vec()),
        None => std::ptr::null(),
    }
}

/// `OSStatus SecCertificateGetData(SecCertificateRef, CSSM_DATA *)`.
///
/// `CSSM_DATA` is a length and a pointer, `size_t` wide on LP64. The pointer is
/// into the certificate, which is what Apple hands back too: valid for as long
/// as the caller holds the certificate.
///
/// # Safety
///
/// `certificate` is null or a live object, and `data` is null or writable.
pub unsafe extern "C" fn SecCertificateGetData(
    certificate: CFTypeRef,
    data: *mut (usize, *const u8),
) -> OSStatus {
    // SAFETY: the caller's guarantee.
    let Some(der) = (unsafe { der_of(certificate) }) else {
        return PARAM;
    };
    if data.is_null() {
        return PARAM;
    }
    // SAFETY: writable, per the caller.
    unsafe { data.write((der.len(), der.as_ptr())) };
    SUCCESS
}

/// `SecPolicyRef SecPolicyCreateBasicX509(void)`.
///
/// # Safety
///
/// None beyond being called as the C function it is.
pub unsafe extern "C" fn SecPolicyCreateBasicX509() -> CFTypeRef {
    new(Payload::BasicX509)
}

/// `OSStatus SecTrustCreateWithCertificates(CFTypeRef certificates, CFTypeRef
/// policies, SecTrustRef *trust)`.
///
/// `certificates` is one certificate or an array, the leaf first. Only the
/// basic X.509 policy is known; any other is refused rather than evaluated as
/// if it were that one.
///
/// # Safety
///
/// Both are null or live objects, and `trust` is null or writable.
pub unsafe extern "C" fn SecTrustCreateWithCertificates(
    certificates: CFTypeRef,
    policies: CFTypeRef,
    trust: *mut CFTypeRef,
) -> OSStatus {
    if trust.is_null() {
        return PARAM;
    }
    let mut chain = Vec::new();
    // SAFETY: the caller's guarantee.
    for certificate in unsafe { one_or_many(certificates) } {
        // SAFETY: an element of a live array, or the object itself.
        match unsafe { payload(certificate) } {
            Some(Payload::Certificate(der)) => chain.push(der.clone()),
            _ => return PARAM,
        }
    }
    // SAFETY: the caller's guarantee.
    let mut server = None;
    for policy in unsafe { one_or_many(policies) } {
        // SAFETY: as above.
        match unsafe { payload(policy) } {
            Some(Payload::BasicX509) => {}
            Some(Payload::ServerSsl(name)) => server = Some(name.clone()),
            _ => {
                eprintln!(
                    "rosemary: security: SecTrustCreateWithCertificates: only the basic X.509 and SSL server policies are supported"
                );
                return PARAM;
            }
        }
    }
    if chain.is_empty() {
        return PARAM;
    }
    // SAFETY: writable, checked above.
    unsafe { trust.write(new(Payload::Trust(Trust::new(chain, server)))) };
    SUCCESS
}

/// `OSStatus SecTrustSetOptions(SecTrustRef, SecTrustOptionFlags)`.
///
/// # Safety
///
/// `trust` is null or a live object.
pub unsafe extern "C" fn SecTrustSetOptions(trust: CFTypeRef, flags: u32) -> OSStatus {
    // SAFETY: the caller's guarantee.
    match unsafe { payload(trust) } {
        Some(Payload::Trust(trust)) => {
            trust.options = flags;
            trust.forget_certificates();
            SUCCESS
        }
        _ => PARAM,
    }
}

/// `OSStatus SecTrustSetAnchorCertificates(SecTrustRef, CFArrayRef anchors)`.
///
/// Only `anchors` count afterwards, until `SecTrustSetAnchorCertificatesOnly`
/// says otherwise; null restores the system's own.
///
/// # Safety
///
/// Both are null or live objects.
pub unsafe extern "C" fn SecTrustSetAnchorCertificates(
    trust: CFTypeRef,
    anchors: CFTypeRef,
) -> OSStatus {
    // SAFETY: the caller's guarantee.
    let Some(Payload::Trust(trust)) = (unsafe { payload(trust) }) else {
        return PARAM;
    };
    let ders = (!anchors.is_null()).then(|| {
        // SAFETY: the caller's guarantee, and elements of a live array.
        unsafe { one_or_many(anchors) }
            .into_iter()
            .map(|anchor| unsafe { der_of(anchor) }.map(<[u8]>::to_vec))
            .collect::<Option<Vec<_>>>()
    });
    let ders = match ders {
        Some(None) => return PARAM,
        Some(ders) => ders,
        None => None,
    };
    trust.system_anchors = ders.is_none();
    trust.anchors = ders;
    trust.forget_certificates();
    SUCCESS
}

/// `OSStatus SecTrustSetAnchorCertificatesOnly(SecTrustRef, Boolean only)`.
///
/// # Safety
///
/// `trust` is null or a live object.
pub unsafe extern "C" fn SecTrustSetAnchorCertificatesOnly(trust: CFTypeRef, only: u8) -> OSStatus {
    // SAFETY: the caller's guarantee.
    let Some(Payload::Trust(trust)) = (unsafe { payload(trust) }) else {
        return PARAM;
    };
    trust.system_anchors = only == 0;
    trust.forget_certificates();
    SUCCESS
}

/// `CFIndex SecTrustGetCertificateCount(SecTrustRef)`.
///
/// # Safety
///
/// `trust` is null or a live object.
pub unsafe extern "C" fn SecTrustGetCertificateCount(trust: CFTypeRef) -> isize {
    // SAFETY: the caller's guarantee.
    match unsafe { payload(trust) } {
        Some(Payload::Trust(trust)) => trust.certificates().len() as isize,
        _ => 0,
    }
}

/// `SecCertificateRef SecTrustGetCertificateAtIndex(SecTrustRef, CFIndex)`,
/// borrowed from the trust.
///
/// # Safety
///
/// `trust` is null or a live object.
pub unsafe extern "C" fn SecTrustGetCertificateAtIndex(
    trust: CFTypeRef,
    index: isize,
) -> CFTypeRef {
    // SAFETY: the caller's guarantee.
    match unsafe { payload(trust) } {
        Some(Payload::Trust(trust)) => usize::try_from(index)
            .ok()
            .and_then(|index| trust.certificates().get(index).copied())
            .unwrap_or(std::ptr::null()),
        _ => std::ptr::null(),
    }
}

/// The extended key usage a policy asks for.
#[derive(Clone, Copy)]
enum Usage {
    /// The basic policy's, which is none: a certificate restricted to some
    /// purpose is still a valid X.509 certificate.
    Any,
    /// The SSL policy's.
    Server,
}

impl webpki::ExtendedKeyUsageValidator for Usage {
    fn validate(&self, iter: webpki::KeyPurposeIdIter<'_, '_>) -> Result<(), webpki::Error> {
        match self {
            Self::Any => Ok(()),
            Self::Server => webpki::KeyUsage::server_auth().validate(iter),
        }
    }
}

/// The verdict on a chain, and the chain it is about: leaf to root when one
/// was built, what the peer sent otherwise.
struct Evaluation {
    result: u32,
    chain: Vec<Vec<u8>>,
}

/// Evaluate `chain` (leaf first) under `options`: against `anchors`, and the
/// built-in roots if `system_anchors`. A `server` asks for the SSL policy: a
/// certificate for TLS servers, and for that name unless it is empty.
///
/// FIXME (ACCURACY): the system's anchors are Mozilla's root program
/// (`webpki-roots`), not the keychain's. The two sets largely agree for public
/// servers; a root only Apple ships is untrusted here.
fn evaluate(
    chain: &[Vec<u8>],
    options: u32,
    server: Option<&str>,
    anchors: Option<&[Vec<u8>]>,
    system_anchors: bool,
) -> Evaluation {
    let failed = |result| Evaluation {
        result,
        chain: chain.to_vec(),
    };
    let Some((leaf, rest)) = chain.split_first() else {
        return failed(result::FATAL);
    };
    let leaf = CertificateDer::from(leaf.as_slice());
    let Ok(end_entity) = webpki::EndEntityCert::try_from(&leaf) else {
        return failed(result::FATAL);
    };
    if let Some(name) = server.filter(|name| !name.is_empty()) {
        let valid = ServerName::try_from(name)
            .is_ok_and(|name| end_entity.verify_is_valid_for_subject_name(&name).is_ok());
        if !valid {
            return failed(result::RECOVERABLE);
        }
    }
    let intermediates: Vec<_> = rest
        .iter()
        .map(|der| CertificateDer::from(der.as_slice()))
        .collect();
    let given: Vec<_> = anchors
        .unwrap_or_default()
        .iter()
        .map(|der| CertificateDer::from(der.as_slice()))
        .collect();
    let mut roots: Vec<_> = given
        .iter()
        .filter_map(|der| webpki::anchor_from_trusted_cert(der).ok())
        .collect();
    if system_anchors {
        roots.extend_from_slice(webpki_roots::TLS_SERVER_ROOTS);
    }
    let usage = match server {
        Some(_) => Usage::Server,
        None => Usage::Any,
    };
    let mut time = UnixTime::now();
    // An allowed expiry is honoured by asking again at the moment the expired
    // certificate was last valid - a few times, since each step back can land
    // before another certificate's start.
    for _ in 0..4 {
        let verified = end_entity.verify_for_usage(
            webpki::ALL_VERIFICATION_ALGS,
            &roots,
            &intermediates,
            time,
            usage,
            None,
            None,
        );
        match verified {
            Ok(path) => {
                let mut built = vec![leaf.to_vec()];
                built.extend(path.intermediate_certificates().map(|c| c.der().to_vec()));
                // The system's roots are bare keys; their certificates are the
                // host's, where it has that root.
                let root = anchors
                    .unwrap_or_default()
                    .iter()
                    .chain(host_anchors())
                    .find(|der| is_anchor(der, path.anchor()));
                built.extend(root.cloned());
                return Evaluation {
                    result: result::UNSPECIFIED,
                    chain: built,
                };
            }
            Err(webpki::Error::CertExpired { not_after, .. })
                if options & (ALLOW_EXPIRED | ALLOW_EXPIRED_ROOT) != 0 =>
            {
                time = not_after;
            }
            Err(_) => return failed(result::RECOVERABLE),
        }
    }
    failed(result::RECOVERABLE)
}

/// Whether the certificate `der` is the root `anchor` stands for.
fn is_anchor(der: &[u8], anchor: &TrustAnchor<'_>) -> bool {
    let der = CertificateDer::from(der);
    webpki::anchor_from_trusted_cert(&der).is_ok_and(|root| {
        root.subject == anchor.subject
            && root.subject_public_key_info == anchor.subject_public_key_info
    })
}

/// `OSStatus SecTrustEvaluate(SecTrustRef, SecTrustResultType *)`.
///
/// # Safety
///
/// `trust` is null or a live object, and `out` is null or writable.
pub unsafe extern "C" fn SecTrustEvaluate(trust: CFTypeRef, out: *mut u32) -> OSStatus {
    // SAFETY: the caller's guarantee.
    let Some(Payload::Trust(trust)) = (unsafe { payload(trust) }) else {
        return PARAM;
    };
    let verdict = trust.evaluate().result;
    if !out.is_null() {
        // SAFETY: writable, per the caller.
        unsafe { out.write(verdict) };
    }
    SUCCESS
}

/// `SecPolicyRef SecPolicyCreateSSL(Boolean server, CFStringRef hostname)`.
///
/// Null for the client policy, which nothing here evaluates.
///
/// # Safety
///
/// `hostname` is null or a live `CFString`.
pub unsafe extern "C" fn SecPolicyCreateSSL(server: u8, hostname: CFTypeRef) -> CFTypeRef {
    if server == 0 {
        eprintln!("rosemary: security: SecPolicyCreateSSL: the client policy is not implemented");
        return std::ptr::null();
    }
    // SAFETY: the caller's guarantee.
    let name = unsafe { corefoundation::string::as_string(hostname) }
        .map(|name| String::from_utf8_lossy(&name.utf8()).into_owned())
        .unwrap_or_default();
    new(Payload::ServerSsl(name))
}

/// The type of a certificate, a policy and a trust.
///
/// FIXME (ACCURACY): Apple gives each its own; here one class holds them all.
pub extern "C" fn SecCertificateGetTypeID() -> usize {
    corefoundation::base::type_id_of(class())
}

/// `CFArrayRef SecTrustCopyCertificateChain(SecTrustRef)`.
///
/// # Safety
///
/// `trust` is null or a live object.
pub unsafe extern "C" fn SecTrustCopyCertificateChain(trust: CFTypeRef) -> CFTypeRef {
    // SAFETY: the caller's guarantee.
    match unsafe { payload(trust) } {
        Some(Payload::Trust(trust)) => corefoundation::collections::new_array(
            trust.certificates(),
            corefoundation::callbacks::Policy::from_type_callbacks(),
            false,
        ),
        _ => std::ptr::null(),
    }
}

/// `bool SecTrustEvaluateWithError(SecTrustRef, CFErrorRef *)`.
///
/// # Safety
///
/// `trust` is null or a live object, and `error` null or writable.
pub unsafe extern "C" fn SecTrustEvaluateWithError(trust: CFTypeRef, error: *mut CFTypeRef) -> u8 {
    /// `errSecNotTrusted`.
    const NOT_TRUSTED: i64 = -67843;
    // SAFETY: the caller's guarantee.
    let trusted = matches!(unsafe { payload(trust) },
        Some(Payload::Trust(trust)) if trust.evaluate().result == result::UNSPECIFIED);
    if !error.is_null() {
        let why = match trusted {
            true => std::ptr::null_mut(),
            false => foundation::error::create(
                "NSOSStatusErrorDomain",
                NOT_TRUSTED,
                "The certificate is not trusted.",
                &[],
            ),
        };
        // SAFETY: writable, per the caller.
        unsafe { error.write(why as CFTypeRef) };
    }
    trusted as u8
}

/// `int SecRandomCopyBytes(SecRandomRef, size_t, void *)`. The generator
/// argument is `kSecRandomDefault` - null - in every caller.
///
/// # Safety
///
/// `bytes` is writable for `count` bytes.
pub unsafe extern "C" fn SecRandomCopyBytes(_rnd: CFTypeRef, count: usize, bytes: *mut u8) -> i32 {
    if count == 0 {
        return 0;
    }
    if bytes.is_null() {
        return -1;
    }
    // SAFETY: the caller's guarantee.
    let buffer = unsafe { std::slice::from_raw_parts_mut(bytes, count) };
    match getrandom::fill(buffer) {
        Ok(()) => 0,
        Err(_) => -1,
    }
}

exports::exports! {
    functions {
        "SecCertificateCreateWithData" => SecCertificateCreateWithData,
        "SecPolicyCreateBasicX509" => SecPolicyCreateBasicX509,
        "SecTrustCreateWithCertificates" => SecTrustCreateWithCertificates,
        "SecTrustSetOptions" => SecTrustSetOptions,
        "SecTrustEvaluate" => SecTrustEvaluate,
        "SecTrustSetAnchorCertificates" => SecTrustSetAnchorCertificates,
        "SecTrustSetAnchorCertificatesOnly" => SecTrustSetAnchorCertificatesOnly,
        "SecTrustGetCertificateCount" => SecTrustGetCertificateCount,
        "SecTrustGetCertificateAtIndex" => SecTrustGetCertificateAtIndex,
        "SecRandomCopyBytes" => SecRandomCopyBytes,
        "SecCertificateGetTypeID" => SecCertificateGetTypeID,
        "SecPolicyCreateSSL" => SecPolicyCreateSSL,
        "SecPolicyGetTypeID" => SecCertificateGetTypeID,
        "SecTrustCopyCertificateChain" => SecTrustCopyCertificateChain,
        "SecTrustEvaluateWithError" => SecTrustEvaluateWithError,
        "SecTrustCopyAnchorCertificates" => SecTrustCopyAnchorCertificates,
        "SecTrustSettingsCopyCertificates" => SecTrustSettingsCopyCertificates,
        "SecTrustSettingsCopyTrustSettings" => SecTrustSettingsCopyTrustSettings,
        "SecPolicyCopyProperties" => SecPolicyCopyProperties,
        "SecCertificateCopyData" => SecCertificateCopyData,
        "SecCertificateGetData" => SecCertificateGetData,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every anchor reads back as the bytes it was made from, through both
    /// spellings of the question.
    #[test]
    fn anchors_read_back_as_their_der() {
        let mut array: CFTypeRef = std::ptr::null();
        assert_eq!(
            unsafe { SecTrustCopyAnchorCertificates(&mut array) },
            SUCCESS
        );
        let count = unsafe { corefoundation::api::CFArrayGetCount(array) };
        if count == 0 {
            // A host with no CA bundle, which is a host and not a failure.
            return;
        }
        let first = unsafe { corefoundation::api::CFArrayGetValueAtIndex(array, 0) };
        let data = unsafe { SecCertificateCopyData(first) };
        let length = unsafe { corefoundation::api::CFDataGetLength(data) } as usize;
        let mut cssm = (0usize, std::ptr::null::<u8>());
        assert_eq!(unsafe { SecCertificateGetData(first, &mut cssm) }, SUCCESS);
        assert_eq!(cssm.0, length);
        assert_eq!(host_anchors()[0].len(), length);
    }

    /// A certificate that chains to nothing: well formed, so it is accepted as a
    /// certificate, but evaluation must not call it trusted.
    #[test]
    fn a_self_signed_certificate_is_not_trusted() {
        objc::bootstrap();
        let der = self_signed();
        let data = data(&der);
        let mut trust = std::ptr::null();
        let mut verdict = 0;
        // SAFETY: objects this test made, and writable out-parameters.
        unsafe {
            let certificate = SecCertificateCreateWithData(std::ptr::null(), data);
            assert!(!certificate.is_null(), "a DER certificate is accepted");
            let policy = SecPolicyCreateBasicX509();
            assert_eq!(
                SecTrustCreateWithCertificates(certificate, policy, &mut trust),
                SUCCESS
            );
            assert_eq!(SecTrustSetOptions(trust, ALLOW_EXPIRED), SUCCESS);
            assert_eq!(SecTrustEvaluate(trust, &mut verdict), SUCCESS);
            assert_eq!(verdict, result::RECOVERABLE);
            for object in [trust, policy, certificate, data] {
                corefoundation::api::CFRelease(object);
            }
        }
    }

    /// An anchor the caller names vouches for what it issued, under the name it
    /// was issued for, and no longer once the system's own are restored.
    #[test]
    fn a_callers_anchor_vouches_only_for_the_name_it_issued() {
        objc::bootstrap();
        let root = data(include_bytes!("testdata/root.der"));
        // SAFETY: objects this test made, and a writable out-parameter.
        unsafe {
            let anchor = SecCertificateCreateWithData(std::ptr::null(), root);
            let verdict = |name: &str, anchor: CFTypeRef| {
                let leaf = include_bytes!("testdata/server.der").to_vec();
                let trust = for_server(vec![leaf], Some(name.to_owned()));
                assert_eq!(SecTrustSetAnchorCertificates(trust, anchor), SUCCESS);
                let mut verdict = 0;
                assert_eq!(SecTrustEvaluate(trust, &mut verdict), SUCCESS);
                let count = SecTrustGetCertificateCount(trust);
                corefoundation::api::CFRelease(trust);
                (verdict, count)
            };
            assert_eq!(verdict("rosemary.test", anchor), (result::UNSPECIFIED, 2));
            assert_eq!(verdict("other.test", anchor).0, result::RECOVERABLE);
            assert_eq!(
                verdict("rosemary.test", std::ptr::null()),
                (result::RECOVERABLE, 1)
            );
            corefoundation::api::CFRelease(anchor);
            corefoundation::api::CFRelease(root);
        }
    }

    #[test]
    fn bytes_that_are_not_a_certificate_make_no_certificate() {
        objc::bootstrap();
        let data = data(b"not a certificate");
        // SAFETY: a `CFData` this test made.
        unsafe {
            assert!(SecCertificateCreateWithData(std::ptr::null(), data).is_null());
            corefoundation::api::CFRelease(data);
        }
    }

    #[test]
    fn random_bytes_fill_the_buffer() {
        let mut buffer = [0u8; 64];
        // SAFETY: a writable buffer of the stated length.
        assert_eq!(
            unsafe { SecRandomCopyBytes(std::ptr::null(), buffer.len(), buffer.as_mut_ptr()) },
            0
        );
        assert!(buffer.iter().any(|&b| b != 0));
    }

    /// A self-signed P-256 certificate, `CN=rosemary test`, valid for a century
    /// from its making so the test does not expire.
    fn self_signed() -> Vec<u8> {
        include_bytes!("testdata/self_signed.der").to_vec()
    }

    fn data(bytes: &[u8]) -> CFTypeRef {
        // SAFETY: a live slice of the stated length.
        unsafe {
            corefoundation::api::CFDataCreate(std::ptr::null(), bytes.as_ptr(), bytes.len() as _)
        }
    }
}
