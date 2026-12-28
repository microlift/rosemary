//! Certificates, the basic X.509 policy, and trust evaluation.
//!
//! A program that runs its own TLS stack hands the server's chain to
//! `SecTrustEvaluate` and connects only if it is trusted. The chain is checked
//! for real - signatures, validity dates, and a path to a root - because an
//! answer of "trusted" for anything would turn every such program into one that
//! accepts any server.

#![allow(non_snake_case)]

use std::ffi::c_void;
use std::time::Duration;

use corefoundation::base::CFTypeRef;
use objc::class::Class;
use objc::object::Id;
use rustls_pki_types::{CertificateDer, ServerName, TrustAnchor, UnixTime};

type OSStatus = i32;
const SUCCESS: OSStatus = 0;
/// `errSecUnimplemented`.
const UNIMPLEMENTED: OSStatus = -4;
/// `errSecParam`.
const PARAM: OSStatus = -50;
/// `errSecDecode`.
const DECODE: OSStatus = -26275;
/// `errSecHostNameMismatch`.
const HOSTNAME_MISMATCH: OSStatus = -67602;
/// `errSecInvalidExtendedKeyUsage`.
const INVALID_EKU: OSStatus = -67609;
/// `errSecCertificateExpired`.
const CERTIFICATE_EXPIRED: OSStatus = -67818;
/// `errSecNotTrusted`.
const NOT_TRUSTED: OSStatus = -67843;

const OSSTATUS_ERROR_DOMAIN: &str = "NSOSStatusErrorDomain";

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
/// `kSecPolicyAppleSSL`, the OID of [`SecPolicyCreateSSL`].
const POLICY_APPLE_SSL: &str = "1.2.840.113635.100.1.3";
const POLICY_CLIENT: &str = "SecPolicyClient";
const POLICY_NAME: &str = "SecPolicyName";

/// The policy key globals, as (Mach-O name, value).
pub const KEYS: &[(&str, &str)] = &[
    ("_kSecPolicyOid", POLICY_OID),
    ("_kSecPolicyAppleX509Basic", POLICY_APPLE_X509_BASIC),
    ("_kSecPolicyAppleSSL", POLICY_APPLE_SSL),
    ("_kSecPolicyClient", POLICY_CLIENT),
    ("_kSecPolicyName", POLICY_NAME),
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
    /// `SecPolicyCreateSSL`: TLS server or client policy, optionally pinned to
    /// a hostname.
    Ssl {
        server: bool,
        hostname: Option<String>,
    },
    Trust(Trust),
}

/// What a `SecTrustRef` evaluates, and how.
struct Trust {
    /// The peer's certificates as DER, the leaf first.
    chain: Vec<Vec<u8>>,
    options: u32,
    /// The extended key usage policy to enforce.
    usage: Usage,
    /// Every SSL policy must match the same leaf.
    names: Vec<String>,
    /// `SecTrustSetAnchorCertificates`, as DER; `None` for the system's roots.
    anchors: Option<Vec<Vec<u8>>>,
    /// Whether the system's roots count besides `anchors`.
    system_anchors: bool,
    /// `SecTrustSetVerifyDate`, or `None` for the current wall clock.
    verify_time: Option<UnixTime>,
    /// The certificates `SecTrustGetCertificateAtIndex` lends out, made on
    /// first ask and owned here.
    certificates: Vec<CFTypeRef>,
}

impl Trust {
    fn new(chain: Vec<Vec<u8>>, usage: Usage, names: Vec<String>) -> Self {
        Self {
            chain,
            options: 0,
            usage,
            names,
            anchors: None,
            system_anchors: true,
            verify_time: None,
            certificates: Vec::new(),
        }
    }

    fn evaluate(&self) -> Evaluation {
        evaluate(
            &self.chain,
            self.options,
            self.usage,
            self.names.iter().map(String::as_str),
            self.anchors.as_deref(),
            self.system_anchors,
            self.verify_time,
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
    new(Payload::Trust(Trust::new(
        chain,
        Usage::Server,
        server.into_iter().collect(),
    )))
}

/// Whether the system trusts `chain` for a TLS server named `server`.
pub(crate) fn trusts_server(chain: &[Vec<u8>], server: Option<&str>) -> bool {
    evaluate(chain, 0, Usage::Server, server, None, true, None).result == result::UNSPECIFIED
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

/// `CFDictionaryRef SecPolicyCopyProperties(SecPolicyRef)`: the policy's OID
/// and any SSL parameters.
///
/// # Safety
///
/// `policy` is null or an object.
pub unsafe extern "C" fn SecPolicyCopyProperties(policy: CFTypeRef) -> CFTypeRef {
    let key = foundation::notification::name_object(POLICY_OID) as CFTypeRef;
    let mut entries: Vec<(CFTypeRef, CFTypeRef)> = Vec::new();
    let mut owned: Vec<CFTypeRef> = Vec::new();
    // SAFETY: as the caller states.
    match unsafe { payload(policy) } {
        Some(Payload::BasicX509) => {
            let oid = foundation::notification::name_object(POLICY_APPLE_X509_BASIC) as CFTypeRef;
            entries.push((key, oid));
        }
        Some(Payload::Ssl { server, hostname }) => {
            let oid = foundation::notification::name_object(POLICY_APPLE_SSL) as CFTypeRef;
            entries.push((key, oid));
            if !*server {
                let client_key = foundation::notification::name_object(POLICY_CLIENT) as CFTypeRef;
                entries.push((client_key, corefoundation::collections::boolean(true)));
            }
            if let Some(name) = hostname {
                let name_key = foundation::notification::name_object(POLICY_NAME) as CFTypeRef;
                let value = corefoundation::string::from_bytes(name.as_bytes(), false);
                entries.push((name_key, value));
                owned.push(value);
            }
        }
        _ => return std::ptr::null(),
    }
    let dict = corefoundation::collections::new_dictionary(
        &entries,
        corefoundation::callbacks::Policy::from_key_callbacks(),
        corefoundation::callbacks::Policy::from_type_callbacks(),
        false,
    );
    for value in owned {
        // SAFETY: retained by the dictionary above.
        unsafe { corefoundation::api::CFRelease(value) };
    }
    dict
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

/// `CFStringRef SecCertificateCopySubjectSummary(SecCertificateRef)`.
///
/// Returns the subject Common Name (CN), falling back to Organization (O) or
/// Organizational Unit (OU), or an empty string if none is present.
///
/// # Safety
///
/// `certificate` is null or a live object.
pub unsafe extern "C" fn SecCertificateCopySubjectSummary(certificate: CFTypeRef) -> CFTypeRef {
    // SAFETY: the caller's guarantee.
    let Some(der) = (unsafe { der_of(certificate) }) else {
        return std::ptr::null();
    };
    let summary = certificate_subject_summary(der).unwrap_or_default();
    corefoundation::string::from_bytes(summary.as_bytes(), false)
}

/// `SecPolicyRef SecPolicyCreateBasicX509(void)`.
///
/// # Safety
///
/// None beyond being called as the C function it is.
pub unsafe extern "C" fn SecPolicyCreateBasicX509() -> CFTypeRef {
    new(Payload::BasicX509)
}

/// `SecPolicyRef SecPolicyCreateSSL(Boolean server, CFStringRef hostname)`.
///
/// # Safety
///
/// `hostname` is null or a live `CFString`.
pub unsafe extern "C" fn SecPolicyCreateSSL(server: u8, hostname: CFTypeRef) -> CFTypeRef {
    let hostname = if hostname.is_null() {
        None
    } else {
        // SAFETY: the caller's guarantee.
        let Some(string) = (unsafe { corefoundation::string::as_string(hostname) }) else {
            return std::ptr::null();
        };
        String::from_utf8(string.utf8()).ok()
    };
    new(Payload::Ssl {
        server: server != 0,
        hostname,
    })
}

/// `OSStatus SecTrustCreateWithCertificates(CFTypeRef certificates, CFTypeRef
/// policies, SecTrustRef *trust)`.
///
/// `certificates` is one certificate or an array, the leaf first. Basic X.509
/// and SSL policies are supported; any other is refused rather than evaluated
/// as if it were one of those.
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
    let mut usage = Usage::Any;
    let mut names = Vec::new();
    // SAFETY: the caller's guarantee.
    for policy in unsafe { one_or_many(policies) } {
        // SAFETY: as above.
        match unsafe { payload(policy) } {
            Some(Payload::BasicX509) => {}
            Some(Payload::Ssl { server, hostname }) => {
                let required = if *server {
                    Usage::Server
                } else {
                    Usage::Client
                };
                if usage != Usage::Any && usage != required {
                    // webpki must validate both purposes on the same path.
                    return UNIMPLEMENTED;
                }
                usage = required;
                if let Some(name) = hostname {
                    names.push(name.clone());
                }
            }
            _ => {
                eprintln!("rosemary: security: SecTrustCreateWithCertificates: unsupported policy");
                return PARAM;
            }
        }
    }
    if chain.is_empty() {
        return PARAM;
    }
    // SAFETY: writable, checked above.
    unsafe { trust.write(new(Payload::Trust(Trust::new(chain, usage, names)))) };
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

/// `OSStatus SecTrustSetVerifyDate(SecTrustRef, CFDateRef verifyDate)`.
///
/// Null resets the verification time to the current clock.
///
/// # Safety
///
/// Both are null or live objects.
pub unsafe extern "C" fn SecTrustSetVerifyDate(
    trust: CFTypeRef,
    verify_date: CFTypeRef,
) -> OSStatus {
    // SAFETY: the caller's guarantee.
    let Some(Payload::Trust(trust)) = (unsafe { payload(trust) }) else {
        return PARAM;
    };
    if verify_date.is_null() {
        trust.verify_time = None;
    } else {
        let Some(secs) = foundation::timer::interval_since_1970(verify_date as Id) else {
            return PARAM;
        };
        if !secs.is_finite() {
            return PARAM;
        }
        let secs = secs.max(0.0) as u64;
        trust.verify_time = Some(UnixTime::since_unix_epoch(Duration::from_secs(secs)));
    }
    trust.forget_certificates();
    SUCCESS
}

/// `OSStatus SecTrustSetOCSPResponse(SecTrustRef, CFTypeRef responseData)`.
///
/// Reject stapled responses until the verifier can use them.
///
/// # Safety
///
/// Both are null or live objects.
pub unsafe extern "C" fn SecTrustSetOCSPResponse(
    trust: CFTypeRef,
    response_data: CFTypeRef,
) -> OSStatus {
    // SAFETY: the caller's guarantee.
    let Some(Payload::Trust(_)) = (unsafe { payload(trust) }) else {
        return PARAM;
    };
    if !response_data.is_null() {
        // SAFETY: `CFDataGetTypeID` returns a constant type id.
        let data_type = unsafe { corefoundation::api::CFDataGetTypeID() };
        // SAFETY: the caller's guarantee.
        let responses = unsafe { one_or_many(response_data) };
        for &item in &responses {
            // SAFETY: live object from `one_or_many`.
            if item.is_null() || unsafe { corefoundation::api::CFGetTypeID(item) } != data_type {
                return PARAM;
            }
        }
        if !responses.is_empty() {
            return UNIMPLEMENTED;
        }
    }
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
#[derive(Clone, Copy, PartialEq, Eq)]
enum Usage {
    /// The basic policy's, which is none: a certificate restricted to some
    /// purpose is still a valid X.509 certificate.
    Any,
    /// The SSL server policy's.
    Server,
    /// The SSL client policy's.
    Client,
}

impl webpki::ExtendedKeyUsageValidator for Usage {
    fn validate(&self, iter: webpki::KeyPurposeIdIter<'_, '_>) -> Result<(), webpki::Error> {
        match self {
            Self::Any => Ok(()),
            Self::Server => webpki::KeyUsage::server_auth().validate(iter),
            Self::Client => webpki::KeyUsage::client_auth().validate(iter),
        }
    }
}

/// The verdict on a chain, the failure status/message if untrusted, and the
/// chain it is about: leaf to root when one was built, what the peer sent
/// otherwise.
struct Evaluation {
    result: u32,
    failure: Option<(OSStatus, &'static str)>,
    chain: Vec<Vec<u8>>,
}

/// Evaluate `chain` (leaf first) under `options`: against `anchors`, and the
/// built-in roots if `system_anchors`. `usage` selects the EKU policy and
/// every supplied hostname must match the leaf.
///
/// FIXME (ACCURACY): the system's anchors are Mozilla's root program
/// (`webpki-roots`), not the keychain's. The two sets largely agree for public
/// servers; a root only Apple ships is untrusted here.
fn evaluate<'a>(
    chain: &[Vec<u8>],
    options: u32,
    usage: Usage,
    names: impl IntoIterator<Item = &'a str>,
    anchors: Option<&[Vec<u8>]>,
    system_anchors: bool,
    verify_time: Option<UnixTime>,
) -> Evaluation {
    let failed = |result, status, message| Evaluation {
        result,
        failure: Some((status, message)),
        chain: chain.to_vec(),
    };
    let Some((leaf, rest)) = chain.split_first() else {
        return failed(result::FATAL, DECODE, "empty certificate chain");
    };
    let leaf = CertificateDer::from(leaf.as_slice());
    let Ok(end_entity) = webpki::EndEntityCert::try_from(&leaf) else {
        return failed(result::FATAL, DECODE, "invalid certificate data");
    };
    for name in names {
        let valid = ServerName::try_from(name)
            .is_ok_and(|name| end_entity.verify_is_valid_for_subject_name(&name).is_ok());
        if !valid {
            return failed(
                result::RECOVERABLE,
                HOSTNAME_MISMATCH,
                "certificate hostname mismatch",
            );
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
    let mut time = verify_time.unwrap_or_else(UnixTime::now);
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
                    failure: None,
                    chain: built,
                };
            }
            Err(webpki::Error::CertExpired { not_after, .. })
                if options & (ALLOW_EXPIRED | ALLOW_EXPIRED_ROOT) != 0 =>
            {
                time = not_after;
            }
            Err(webpki::Error::CertExpired { .. } | webpki::Error::CertNotValidYet { .. }) => {
                return failed(
                    result::RECOVERABLE,
                    CERTIFICATE_EXPIRED,
                    "certificate expired or not yet valid",
                );
            }
            Err(webpki::Error::RequiredEkuNotFoundContext(_)) => {
                return failed(
                    result::RECOVERABLE,
                    INVALID_EKU,
                    "certificate has invalid extended key usage",
                );
            }
            Err(_) => {
                return failed(
                    result::RECOVERABLE,
                    NOT_TRUSTED,
                    "certificate is not trusted",
                );
            }
        }
    }
    failed(
        result::RECOVERABLE,
        CERTIFICATE_EXPIRED,
        "certificate expired or not yet valid",
    )
}

/// Read one DER TLV `(tag, value, rest)`.
fn der_tlv(input: &[u8]) -> Option<(u8, &[u8], &[u8])> {
    let (&tag, rest) = input.split_first()?;
    let (&len_byte, rest) = rest.split_first()?;
    let (len, rest) = if len_byte & 0x80 == 0 {
        (len_byte as usize, rest)
    } else {
        let count = (len_byte & 0x7f) as usize;
        if count == 0 || count > 4 || rest.len() < count {
            return None;
        }
        let mut len = 0usize;
        for &b in &rest[..count] {
            len = (len << 8) | (b as usize);
        }
        (len, &rest[count..])
    };
    if rest.len() < len {
        return None;
    }
    let (value, tail) = rest.split_at(len);
    Some((tag, value, tail))
}

/// Extract a human-readable subject summary (CN, falling back to O or OU) from
/// a DER-encoded X.509 certificate.
fn certificate_subject_summary(der: &[u8]) -> Option<String> {
    const OID_CN: &[u8] = &[0x55, 0x04, 0x03];
    const OID_O: &[u8] = &[0x55, 0x04, 0x0a];
    const OID_OU: &[u8] = &[0x55, 0x04, 0x0b];

    let (0x30, cert_body, _) = der_tlv(der)? else {
        return None;
    };
    let (0x30, mut tbs, _) = der_tlv(cert_body)? else {
        return None;
    };
    // Optional explicit [0] version.
    if tbs.first() == Some(&0xa0) {
        let (_, _, next) = der_tlv(tbs)?;
        tbs = next;
    }
    // Skip serialNumber, signature, issuer, validity.
    for _ in 0..4 {
        let (_, _, next) = der_tlv(tbs)?;
        tbs = next;
    }
    let (0x30, mut subject, _) = der_tlv(tbs)? else {
        return None;
    };

    let mut cn = None;
    let mut org = None;
    let mut ou = None;

    while !subject.is_empty() {
        let (0x31, mut rdn, next_rdn) = der_tlv(subject)? else {
            break;
        };
        subject = next_rdn;
        while !rdn.is_empty() {
            let (0x30, atv, next_atv) = der_tlv(rdn)? else {
                break;
            };
            rdn = next_atv;
            let (0x06, oid, val_rest) = der_tlv(atv)? else {
                continue;
            };
            let (val_tag, val_bytes, _) = der_tlv(val_rest)?;
            let text = if val_tag == 0x1e {
                // BMPString (UTF-16BE).
                let units: Vec<u16> = val_bytes
                    .as_chunks::<2>()
                    .0
                    .iter()
                    .map(|&c| u16::from_be_bytes(c))
                    .collect();
                String::from_utf16(&units).ok()?
            } else {
                String::from_utf8_lossy(val_bytes).into_owned()
            };
            if oid == OID_CN && cn.is_none() {
                cn = Some(text);
            } else if oid == OID_O && org.is_none() {
                org = Some(text);
            } else if oid == OID_OU && ou.is_none() {
                ou = Some(text);
            }
        }
    }

    cn.or(org).or(ou)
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
/// Returns `1` (trusted) and clears `*error`, or `0` (untrusted / invalid) and
/// writes a retained `CFErrorRef` into `*error` when requested.
///
/// # Safety
///
/// `trust` is null or a live object, and `error` is null or writable.
pub unsafe extern "C" fn SecTrustEvaluateWithError(trust: CFTypeRef, error: *mut CFTypeRef) -> u8 {
    if !error.is_null() {
        // SAFETY: writable, per the caller.
        unsafe { error.write(std::ptr::null()) };
    }
    // SAFETY: the caller's guarantee.
    let Some(Payload::Trust(trust)) = (unsafe { payload(trust) }) else {
        if !error.is_null() {
            let err = foundation::error::create(
                OSSTATUS_ERROR_DOMAIN,
                i64::from(PARAM),
                "invalid trust object",
                &[],
            );
            // SAFETY: writable, per the caller.
            unsafe { error.write(err as CFTypeRef) };
        }
        return 0;
    };
    let evaluation = trust.evaluate();
    if evaluation.result == result::UNSPECIFIED {
        return 1;
    }
    if !error.is_null() {
        let (code, message) = evaluation
            .failure
            .unwrap_or((NOT_TRUSTED, "certificate is not trusted"));
        let err = foundation::error::create(OSSTATUS_ERROR_DOMAIN, i64::from(code), message, &[]);
        // SAFETY: writable, per the caller.
        unsafe { error.write(err as CFTypeRef) };
    }
    0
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
        "SecCertificateGetTypeID" => SecCertificateGetTypeID,
        "SecPolicyGetTypeID" => SecCertificateGetTypeID,
        "SecTrustCopyCertificateChain" => SecTrustCopyCertificateChain,
        "SecCertificateCreateWithData" => SecCertificateCreateWithData,
        "SecCertificateCopySubjectSummary" => SecCertificateCopySubjectSummary,
        "SecPolicyCreateBasicX509" => SecPolicyCreateBasicX509,
        "SecPolicyCreateSSL" => SecPolicyCreateSSL,
        "SecTrustCreateWithCertificates" => SecTrustCreateWithCertificates,
        "SecTrustSetOptions" => SecTrustSetOptions,
        "SecTrustEvaluate" => SecTrustEvaluate,
        "SecTrustEvaluateWithError" => SecTrustEvaluateWithError,
        "SecTrustSetAnchorCertificates" => SecTrustSetAnchorCertificates,
        "SecTrustSetAnchorCertificatesOnly" => SecTrustSetAnchorCertificatesOnly,
        "SecTrustSetVerifyDate" => SecTrustSetVerifyDate,
        "SecTrustSetOCSPResponse" => SecTrustSetOCSPResponse,
        "SecTrustGetCertificateCount" => SecTrustGetCertificateCount,
        "SecTrustGetCertificateAtIndex" => SecTrustGetCertificateAtIndex,
        "SecRandomCopyBytes" => SecRandomCopyBytes,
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

    #[test]
    fn subject_summary_extracts_common_name() {
        foundation::bootstrap();
        let raw = data(&self_signed());
        // SAFETY: objects made by this test.
        unsafe {
            let cert = SecCertificateCreateWithData(std::ptr::null(), raw);
            let summary = SecCertificateCopySubjectSummary(cert);
            assert!(!summary.is_null());
            let text = corefoundation::string::as_string(summary)
                .expect("CFString")
                .utf8();
            assert_eq!(String::from_utf8(text).unwrap(), "rosetta3 test");
            assert!(SecCertificateCopySubjectSummary(std::ptr::null()).is_null());
            for obj in [summary, cert, raw] {
                corefoundation::api::CFRelease(obj);
            }
        }
    }

    // 2027-01-15 UTC, within the 90-day test leaf's validity period.
    const SSL_TEST_TIME: f64 = 1_800_000_000.0;

    fn with_ssl_trust(policies: &[(bool, &str)], check: impl FnOnce(OSStatus, CFTypeRef)) {
        foundation::bootstrap();
        let root_data = data(include_bytes!("testdata/ssl-root.der"));
        let leaf_data = data(include_bytes!("testdata/ssl-server.der"));
        // SAFETY: live test objects and a writable trust output.
        unsafe {
            let root = SecCertificateCreateWithData(std::ptr::null(), root_data);
            let leaf = SecCertificateCreateWithData(std::ptr::null(), leaf_data);
            let policies: Vec<_> = policies
                .iter()
                .map(|&(server, name)| {
                    let host = corefoundation::string::from_bytes(name.as_bytes(), false);
                    let policy = SecPolicyCreateSSL(server.into(), host);
                    corefoundation::api::CFRelease(host);
                    policy
                })
                .collect();
            let array = corefoundation::collections::new_array(
                &policies,
                corefoundation::callbacks::Policy::from_type_callbacks(),
                false,
            );
            let mut trust = std::ptr::null();
            let status = SecTrustCreateWithCertificates(leaf, array, &mut trust);
            if status == SUCCESS {
                assert_eq!(SecTrustSetAnchorCertificates(trust, root), SUCCESS);
                let date = foundation::timer::date_since_1970(SSL_TEST_TIME) as CFTypeRef;
                assert_eq!(SecTrustSetVerifyDate(trust, date), SUCCESS);
            }
            check(status, trust);
            if !trust.is_null() {
                corefoundation::api::CFRelease(trust);
            }
            for obj in policies
                .into_iter()
                .chain([array, root, leaf, root_data, leaf_data])
            {
                corefoundation::api::CFRelease(obj);
            }
        }
    }

    const SERVER: (bool, &str) = (true, "rosemary.test");

    #[test]
    fn every_ssl_hostname_must_match_in_either_order() {
        let wrong = (true, "other.test");
        for policies in [[wrong, SERVER], [SERVER, wrong]] {
            with_ssl_trust(&policies, |status, trust| {
                assert_eq!(status, SUCCESS);
                let mut error = std::ptr::null();
                // SAFETY: the helper owns the trust for this call.
                unsafe {
                    assert_eq!(SecTrustEvaluateWithError(trust, &mut error), 0);
                    assert!(!error.is_null());
                    corefoundation::api::CFRelease(error);
                }
            });
        }
    }

    #[test]
    fn mixed_ssl_purposes_are_not_silently_reduced_to_one() {
        let client = (false, "rosemary.test");
        for policies in [[client, SERVER], [SERVER, client]] {
            with_ssl_trust(&policies, |status, _| assert_eq!(status, UNIMPLEMENTED));
        }
    }

    #[test]
    fn unsupported_ocsp_responses_are_rejected() {
        with_ssl_trust(&[SERVER], |status, trust| {
            assert_eq!(status, SUCCESS);
            let response = data(b"response");
            // SAFETY: the helper owns the trust and the test owns the data.
            unsafe {
                assert_eq!(SecTrustSetOCSPResponse(trust, response), UNIMPLEMENTED);
                assert_eq!(SecTrustSetOCSPResponse(trust, std::ptr::null()), SUCCESS);
                corefoundation::api::CFRelease(response);
            }
        });
    }

    #[test]
    fn ssl_evaluation_uses_the_selected_date() {
        with_ssl_trust(&[SERVER], |status, trust| {
            assert_eq!(status, SUCCESS);
            let mut error = std::ptr::dangling();
            // SAFETY: live objects and a writable error output.
            unsafe {
                assert_eq!(SecTrustEvaluateWithError(trust, &mut error), 1);
                assert!(error.is_null());
                let ancient = foundation::timer::date_since_1970(86_400.0) as CFTypeRef;
                assert_eq!(SecTrustSetVerifyDate(trust, ancient), SUCCESS);
                assert_eq!(SecTrustEvaluateWithError(trust, &mut error), 0);
                assert!(!error.is_null());
                corefoundation::api::CFRelease(error);
                assert_eq!(SecTrustSetVerifyDate(trust, std::ptr::null()), SUCCESS);
                assert!(
                    matches!(payload(trust), Some(Payload::Trust(t)) if t.verify_time.is_none())
                );
            }
        });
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
