//! AMFI's dyld policy (`amfi_check_dyld_policy_self`): which of dyld's
//! features a process may use. AMFI answers for the calling process, which
//! here is always the companion, so the answer is worked out from the guest's
//! own code signature with AMFI's rules, as measured on the host.
//!
//! Only states those rules were measured for are answered: a platform
//! binary, or a host whose AMFI answers the companion differently from the
//! rules, gets the call refused, and dyld then takes its strictest policy.

use std::ffi::{c_char, c_int, c_void};

use static_init::dynamic;

const CSMAGIC_EMBEDDED_SIGNATURE: u32 = 0xfade_0cc0;
const CSMAGIC_CODEDIRECTORY: u32 = 0xfade_0c02;
const CSMAGIC_EMBEDDED_ENTITLEMENTS: u32 = 0xfade_7171;
const CSMAGIC_EMBEDDED_DER_ENTITLEMENTS: u32 = 0xfade_7172;
const CSSLOT_CODEDIRECTORY: u32 = 0;
const CSSLOT_ENTITLEMENTS: u32 = 5;
const CSSLOT_DER_ENTITLEMENTS: u32 = 7;
/// A blob's magic and length precede its contents.
const BLOB_HEADER_SIZE: usize = 8;
const SUPERBLOB_COUNT: usize = 8;
const SUPERBLOB_INDEX: usize = 12;
const SUPERBLOB_INDEX_ENTRY_SIZE: usize = 8;
const CODEDIRECTORY_FLAGS: usize = 12;
const CODEDIRECTORY_PLATFORM: usize = 38;

const CS_RESTRICT: u32 = 0x800;
const CS_REQUIRE_LV: u32 = 0x2000;
const CS_RUNTIME: u32 = 0x10000;

const GET_TASK_ALLOW: &str = "com.apple.security.get-task-allow";
const ALLOW_DYLD_ENVIRONMENT_VARIABLES: &str =
    "com.apple.security.cs.allow-dyld-environment-variables";
const DISABLE_LIBRARY_VALIDATION: &str = "com.apple.security.cs.disable-library-validation";

/// dyld's `AMFI_DYLD_INPUT_*`: what it found in the main executable.
const INPUT_PROC_IN_SIMULATOR: u64 = 1 << 0;
const INPUT_PROC_HAS_RESTRICT_SEG: u64 = 1 << 1;
const INPUT_PROC_IS_ENCRYPTED: u64 = 1 << 2;

/// dyld's `AMFI_DYLD_OUTPUT_*`.
const ALLOW_AT_PATH: u64 = 1 << 0;
const ALLOW_PATH_VARS: u64 = 1 << 1;
const ALLOW_CUSTOM_SHARED_CACHE: u64 = 1 << 2;
const ALLOW_FALLBACK_PATHS: u64 = 1 << 3;
const ALLOW_PRINT_VARS: u64 = 1 << 4;
const ALLOW_FAILED_LIBRARY_INSERTION: u64 = 1 << 5;
const ALLOW_LIBRARY_INTERPOSING: u64 = 1 << 6;
const ALLOW_EMBEDDED_VARS: u64 = 1 << 7;
/// Set for every process the rules were measured on, under a name not known here.
const ALLOW_BIT_8: u64 = 1 << 8;

/// The inputs whose effect on the answer was measured.
const INPUTS_MODELED: u64 =
    INPUT_PROC_IN_SIMULATOR | INPUT_PROC_HAS_RESTRICT_SEG | INPUT_PROC_IS_ENCRYPTED;

/// What AMFI's dyld policy depends on in a process's code signature.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct CodeIdentity {
    /// CodeDirectory flags (`CS_*`).
    flags: u32,
    platform: bool,
    get_task_allow: bool,
    allow_dyld_environment_variables: bool,
    disable_library_validation: bool,
}

impl CodeIdentity {
    /// Read the signature of the arm64 slice of executable file `file`.
    pub fn of_executable(file: &[u8]) -> Option<Self> {
        use machish::image::{LoadCommand, MachObject};
        let spec = machish::spec::NativelyExecutable(machish::spec::arch::Arm64);
        let slice = machish::fat::select(file, &spec).ok()?;
        let obj = MachObject::parse(slice, spec).ok()?;
        let signature = obj.commands.iter().find_map(|cmd| match cmd {
            LoadCommand::CodeSignature(data) => data.range(),
            _ => None,
        })?;
        Self::from_signature(slice, signature)
    }

    /// Read the signature of the Mach-O `image`, whose `LC_CODE_SIGNATURE`
    /// names `signature` within it. `None` if it cannot be read in full.
    pub fn from_signature(image: &[u8], signature: core::ops::Range<usize>) -> Option<Self> {
        let superblob = image.get(signature)?;
        if be32(superblob, 0)? != CSMAGIC_EMBEDDED_SIGNATURE {
            return None;
        }
        let directory = blob_in_slot(superblob, CSSLOT_CODEDIRECTORY, CSMAGIC_CODEDIRECTORY)?;
        let mut identity = CodeIdentity {
            flags: be32(directory, CODEDIRECTORY_FLAGS)?,
            platform: *directory.get(CODEDIRECTORY_PLATFORM)? != 0,
            ..Default::default()
        };
        match blob_in_slot(
            superblob,
            CSSLOT_ENTITLEMENTS,
            CSMAGIC_EMBEDDED_ENTITLEMENTS,
        ) {
            Some(xml) => {
                let entitled = entitlements(&xml[BLOB_HEADER_SIZE..])?;
                identity.get_task_allow = entitled(GET_TASK_ALLOW);
                identity.allow_dyld_environment_variables =
                    entitled(ALLOW_DYLD_ENVIRONMENT_VARIABLES);
                identity.disable_library_validation = entitled(DISABLE_LIBRARY_VALIDATION);
            }
            // DER alone is not read here, so its entitlements are unknown.
            None if blob_in_slot(
                superblob,
                CSSLOT_DER_ENTITLEMENTS,
                CSMAGIC_EMBEDDED_DER_ENTITLEMENTS,
            )
            .is_some() =>
            {
                return None;
            }
            None => {}
        }
        Some(identity)
    }

    fn library_validation(&self) -> bool {
        self.flags & CS_REQUIRE_LV != 0
            || (self.flags & CS_RUNTIME != 0 && !self.disable_library_validation)
    }
}

/// AMFI's answer to `amfi_check_dyld_policy_self(input)` for a process of
/// `identity`, or `None` where its rules are unknown.
pub fn policy(identity: &CodeIdentity, input: u64, setugid: bool) -> Option<u64> {
    if identity.platform || input & !INPUTS_MODELED != 0 {
        return None;
    }
    let lv = identity.library_validation();
    let always = ALLOW_LIBRARY_INTERPOSING | ALLOW_BIT_8;
    let failed_insertion = if lv {
        ALLOW_FAILED_LIBRARY_INSERTION
    } else {
        0
    };
    if input & INPUT_PROC_IN_SIMULATOR != 0 {
        return Some(
            always
                | failed_insertion
                | ALLOW_AT_PATH
                | ALLOW_PATH_VARS
                | ALLOW_CUSTOM_SHARED_CACHE
                | ALLOW_FALLBACK_PATHS
                | ALLOW_PRINT_VARS
                | ALLOW_EMBEDDED_VARS,
        );
    }
    let runtime = identity.flags & CS_RUNTIME != 0;
    let restricted =
        setugid || identity.flags & CS_RESTRICT != 0 || input & INPUT_PROC_HAS_RESTRICT_SEG != 0;
    // Library validation keeps what a restricted process loads signed, so
    // only then may it still search paths.
    let paths = !restricted || lv;
    let vars =
        paths && (!runtime || identity.allow_dyld_environment_variables || identity.get_task_allow);
    let mut out = always | failed_insertion;
    if paths {
        out |= ALLOW_AT_PATH | ALLOW_EMBEDDED_VARS;
    }
    if vars {
        out |= ALLOW_PATH_VARS | ALLOW_PRINT_VARS;
    }
    if vars && !lv && !restricted {
        out |= ALLOW_CUSTOM_SHARED_CACHE;
    }
    if identity.get_task_allow || (!runtime && !restricted) {
        out |= ALLOW_FALLBACK_PATHS;
    }
    Some(out)
}

/// The guest's answer, if this host's AMFI follows the rules [`policy`] has.
pub fn guest_policy(identity: Option<&CodeIdentity>, input: u64) -> Option<u64> {
    if !*HOST_FOLLOWS_RULES {
        return None;
    }
    // SAFETY: no arguments.
    policy(identity?, input, unsafe { libc::issetugid() } != 0)
}

/// Whether the host's AMFI answers the companion itself as [`policy`] does,
/// for every input. A host with other rules (SIP off, AMFI boot arguments)
/// is not modeled.
#[dynamic(lazy)]
static HOST_FOLLOWS_RULES: bool = {
    let own = std::env::current_exe()
        .ok()
        .and_then(|path| std::fs::read(path).ok())
        .and_then(|bytes| CodeIdentity::of_executable(&bytes));
    let follows = own.is_some_and(|own| {
        // SAFETY: no arguments.
        let setugid = unsafe { libc::issetugid() } != 0;
        [
            0,
            INPUT_PROC_IN_SIMULATOR,
            INPUT_PROC_HAS_RESTRICT_SEG,
            INPUT_PROC_IS_ENCRYPTED,
        ]
        .into_iter()
        .all(|input| {
            host_policy(input).is_some() && host_policy(input) == policy(&own, input, setugid)
        })
    });
    if !follows {
        eprintln!(
            "[hv] AMFI's dyld policy on this host is not the one modeled; dyld gets its strictest"
        );
    }
    follows
};

unsafe extern "C" {
    fn amfi_check_dyld_policy_self(input: u64, output: *mut u64) -> c_int;
}

/// The host's answer for the companion.
fn host_policy(input: u64) -> Option<u64> {
    let mut output = 0;
    // SAFETY: `output` is a valid out pointer.
    (unsafe { amfi_check_dyld_policy_self(input, &mut output) } == 0).then_some(output)
}

fn be32(bytes: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_be_bytes(bytes.get(at..at + 4)?.try_into().ok()?))
}

/// The blob in `slot` of `superblob`, if it has `magic`, with its header.
fn blob_in_slot(superblob: &[u8], slot: u32, magic: u32) -> Option<&[u8]> {
    let count = be32(superblob, SUPERBLOB_COUNT)? as usize;
    let offset = (0..count).find_map(|i| {
        let entry = SUPERBLOB_INDEX + i * SUPERBLOB_INDEX_ENTRY_SIZE;
        (be32(superblob, entry)? == slot).then(|| be32(superblob, entry + 4))?
    })? as usize;
    let blob = superblob.get(offset..)?;
    let len = be32(blob, 4)? as usize;
    (be32(blob, 0)? == magic && len >= BLOB_HEADER_SIZE).then(|| blob.get(..len))?
}

type CFTypeRef = *const c_void;

#[link(name = "CoreFoundation", kind = "framework")]
unsafe extern "C" {
    static kCFBooleanTrue: CFTypeRef;
    fn CFDataCreate(allocator: CFTypeRef, bytes: *const u8, len: isize) -> CFTypeRef;
    fn CFPropertyListCreateWithData(
        allocator: CFTypeRef,
        data: CFTypeRef,
        options: usize,
        format: *mut isize,
        error: *mut CFTypeRef,
    ) -> CFTypeRef;
    fn CFStringCreateWithCString(
        allocator: CFTypeRef,
        s: *const c_char,
        encoding: u32,
    ) -> CFTypeRef;
    fn CFGetTypeID(object: CFTypeRef) -> usize;
    fn CFDictionaryGetTypeID() -> usize;
    fn CFDictionaryGetValue(dict: CFTypeRef, key: CFTypeRef) -> CFTypeRef;
    fn CFRelease(object: CFTypeRef);
}

const K_CF_STRING_ENCODING_UTF8: u32 = 0x0800_0100;
const K_CF_PROPERTY_LIST_IMMUTABLE: usize = 0;

/// Parse an entitlements plist; the result says whether a key is `true` in it.
fn entitlements(xml: &[u8]) -> Option<impl Fn(&str) -> bool> {
    struct Owned(CFTypeRef);
    impl Drop for Owned {
        fn drop(&mut self) {
            // SAFETY: a non-null object this module created.
            unsafe { CFRelease(self.0) };
        }
    }
    let owned = |object: CFTypeRef| (!object.is_null()).then_some(Owned(object));
    // SAFETY: CoreFoundation calls on objects owned above; a null error out
    // pointer is allowed.
    unsafe {
        let data = owned(CFDataCreate(
            core::ptr::null(),
            xml.as_ptr(),
            xml.len() as isize,
        ))?;
        let dict = owned(CFPropertyListCreateWithData(
            core::ptr::null(),
            data.0,
            K_CF_PROPERTY_LIST_IMMUTABLE,
            core::ptr::null_mut(),
            core::ptr::null_mut(),
        ))?;
        if CFGetTypeID(dict.0) != CFDictionaryGetTypeID() {
            return None;
        }
        Some(move |key: &str| {
            // Captures the owner, not only the pointer, so the dictionary lives.
            let dict = &dict;
            let Ok(key) = std::ffi::CString::new(key) else {
                return false;
            };
            let Some(key) = owned(CFStringCreateWithCString(
                core::ptr::null(),
                key.as_ptr(),
                K_CF_STRING_ENCODING_UTF8,
            )) else {
                return false;
            };
            CFDictionaryGetValue(dict.0, key.0) == kCFBooleanTrue
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn identity(flags: u32, entitlements: &str) -> CodeIdentity {
        CodeIdentity {
            flags,
            platform: false,
            get_task_allow: entitlements.contains('g'),
            allow_dyld_environment_variables: entitlements.contains('e'),
            disable_library_validation: entitlements.contains('d'),
        }
    }

    /// Answers of this host's AMFI (macOS 27, SIP on) to probes signed so.
    #[test]
    fn matches_the_measured_policy() {
        const RT: u32 = CS_RUNTIME;
        const LV: u32 = CS_REQUIRE_LV;
        const R: u32 = CS_RESTRICT;
        #[rustfmt::skip]
        let measured: &[(u32, &str, [u64; 4])] = &[
            (0, "", [0x1df, 0x1df, 0x140, 0x1df]),
            (0, "g", [0x1df, 0x1df, 0x148, 0x1df]),
            (0, "e", [0x1df, 0x1df, 0x140, 0x1df]),
            (0, "d", [0x1df, 0x1df, 0x140, 0x1df]),
            (R, "", [0x140, 0x1df, 0x140, 0x140]),
            (LV, "", [0x1fb, 0x1ff, 0x1f3, 0x1fb]),
            (LV, "g", [0x1fb, 0x1ff, 0x1fb, 0x1fb]),
            (LV, "d", [0x1fb, 0x1ff, 0x1f3, 0x1fb]),
            (LV, "e", [0x1fb, 0x1ff, 0x1f3, 0x1fb]),
            (LV | R, "", [0x1f3, 0x1ff, 0x1f3, 0x1f3]),
            (RT, "", [0x1e1, 0x1ff, 0x1e1, 0x1e1]),
            (RT, "e", [0x1f3, 0x1ff, 0x1f3, 0x1f3]),
            (RT, "d", [0x1c1, 0x1df, 0x140, 0x1c1]),
            (RT, "g", [0x1fb, 0x1ff, 0x1fb, 0x1fb]),
            (RT, "dg", [0x1df, 0x1df, 0x148, 0x1df]),
            (RT, "ed", [0x1d7, 0x1df, 0x140, 0x1d7]),
            (RT, "eg", [0x1fb, 0x1ff, 0x1fb, 0x1fb]),
            (RT, "edg", [0x1df, 0x1df, 0x148, 0x1df]),
            (RT | R, "", [0x1e1, 0x1ff, 0x1e1, 0x1e1]),
            (RT | R, "e", [0x1f3, 0x1ff, 0x1f3, 0x1f3]),
            (RT | R, "g", [0x1fb, 0x1ff, 0x1fb, 0x1fb]),
        ];
        for &(flags, entitled, answers) in measured {
            let id = identity(flags, entitled);
            for (input, expected) in [0, 1, 2, 4].into_iter().zip(answers) {
                assert_eq!(
                    policy(&id, input, false),
                    Some(expected),
                    "flags {flags:#x}, entitlements {entitled:?}, input {input:#x}"
                );
            }
        }
    }

    #[test]
    fn a_platform_binary_is_not_answered() {
        let id = CodeIdentity {
            platform: true,
            ..identity(CS_RUNTIME, "")
        };
        assert_eq!(policy(&id, 0, false), None);
    }

    #[test]
    fn reads_flags_and_entitlements_from_a_signature() {
        let xml = br#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0"><dict>
<key>com.apple.security.cs.disable-library-validation</key><true/>
<key>com.apple.security.get-task-allow</key><false/>
</dict></plist>"#;
        let mut directory = vec![0u8; 44];
        directory[..4].copy_from_slice(&CSMAGIC_CODEDIRECTORY.to_be_bytes());
        let len = directory.len() as u32;
        directory[4..8].copy_from_slice(&len.to_be_bytes());
        directory[CODEDIRECTORY_FLAGS..CODEDIRECTORY_FLAGS + 4]
            .copy_from_slice(&CS_RUNTIME.to_be_bytes());
        let mut entitlements = CSMAGIC_EMBEDDED_ENTITLEMENTS.to_be_bytes().to_vec();
        entitlements.extend(((xml.len() + BLOB_HEADER_SIZE) as u32).to_be_bytes());
        entitlements.extend(xml);
        let header = SUPERBLOB_INDEX + 2 * SUPERBLOB_INDEX_ENTRY_SIZE;
        let mut blob = CSMAGIC_EMBEDDED_SIGNATURE.to_be_bytes().to_vec();
        let total = header + directory.len() + entitlements.len();
        blob.extend((total as u32).to_be_bytes());
        blob.extend(2u32.to_be_bytes());
        for (slot, offset) in [
            (CSSLOT_CODEDIRECTORY, header),
            (CSSLOT_ENTITLEMENTS, header + directory.len()),
        ] {
            blob.extend(slot.to_be_bytes());
            blob.extend((offset as u32).to_be_bytes());
        }
        blob.extend(directory);
        blob.extend(entitlements);
        let id = CodeIdentity::from_signature(&blob, 0..blob.len()).unwrap();
        assert_eq!(id, identity(CS_RUNTIME, "d"));
    }
}
