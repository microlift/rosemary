//! Which of the host's website data stores a guest's pages keep their data in.

use std::sync::OnceLock;

use sha2::{Digest, Sha256};

use super::host::{self, HostId, Retained, host_send};
use super::{proxy, value};
use objc::object::Id;
use objc::sel::Sel;

const UUID_BYTES: usize = 16;

/// The guest's default store.
///
/// WebKit's own is named after the running program, which is Rosemary for
/// every guest. Each guest has a store of its own instead, named after where
/// WebKit would have kept it: one prefix's program is another's stranger.
fn default_store() -> HostId {
    static STORE: OnceLock<usize> = OnceLock::new();
    *STORE.get_or_init(|| {
        let bundle = foundation::bundle::main();
        let name = bundle.and_then(|b| b.identifier()).unwrap_or("rosemary");
        let directory = foundation::host_home_directory()
            .join("Library/WebKit")
            .join(name);
        let digest = Sha256::digest(directory.as_os_str().as_encoded_bytes());
        // SAFETY: the host's own classes, and as many bytes as a UUID has.
        unsafe {
            let class = host::class(c"WKWebsiteDataStore");
            let selector = host::selector(c"dataStoreForIdentifier:");
            // Before macOS 14 stores have no names.
            if host::instance_method(host::class_of(class), selector).is_null() {
                let store = host_send!(class, c"defaultDataStore"; HostId);
                return Retained::new(store).into_raw() as usize;
            }
            let uuid = host_send!(host::class(c"NSUUID"), c"alloc"; HostId);
            let uuid = Retained::owned(host_send!(uuid, c"initWithUUIDBytes:",
                digest[..UUID_BYTES].as_ptr() => *const u8; HostId));
            let store = host_send!(class, c"dataStoreForIdentifier:",
                uuid.get() => HostId; HostId);
            Retained::new(store).into_raw() as usize
        }
    }) as HostId
}

/// Have a new configuration of the host's use the guest's default store.
pub fn use_in(configuration: HostId) {
    if !configuration.is_null() {
        // SAFETY: a live configuration.
        unsafe {
            host_send!(configuration, c"setWebsiteDataStore:", default_store() => HostId; ())
        };
    }
}

unsafe extern "C" fn default_data_store(_class: Id, _sel: Sel) -> Id {
    let _pool = host::Pool::new();
    value::to_guest(default_store()).unwrap_or(std::ptr::null_mut())
}

unsafe extern "C" fn init_configuration(receiver: Id, _sel: Sel) -> Id {
    let _pool = host::Pool::new();
    // SAFETY: a class of the host's.
    let made = Retained::owned(unsafe {
        host_send!(host::class(c"WKWebViewConfiguration"), c"new"; HostId)
    });
    use_in(made.get());
    proxy::initialized(receiver, made)
}

pub fn install() {
    let store = objc::class::lookup(c"WKWebsiteDataStore").expect("registered by `proxy`");
    crate::class_methods!(store, {
        "defaultDataStore" => default_data_store, c"@16@0:8";
    });
    let configuration =
        objc::class::lookup(c"WKWebViewConfiguration").expect("registered by `proxy`");
    crate::methods!(configuration, {
        "init" => init_configuration, c"@16@0:8";
    });
}
