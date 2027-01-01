//! WebKit on a macOS host, by way of the host's own.
//!
//! The guest's runtime and the host's are separate, and an object of one means
//! nothing to the other. Each WebKit object the guest holds stands for one of
//! the host's ([`proxy`]); Foundation's objects are copied across ([`value`]);
//! and the host calls the guest's delegates through objects that stand for
//! them in turn ([`wrapper`]).

mod block;
mod call;
mod data_store;
mod encoding;
mod host;
mod proxy;
mod value;
mod view;
mod wrapper;

pub fn install() {
    if !host::load() {
        crate::guest::warn_once("the host has no WebKit, so nothing of it works");
    }
    proxy::install();
    view::install();
    data_store::install();
}

/// The classes a guest can link against.
pub fn classes() -> impl Iterator<Item = &'static std::ffi::CStr> {
    proxy::classes()
}

/// The string constants a guest can link against. Their text is the host's,
/// which is not always their name.
const CONSTANTS: &[&str] = &[
    "WKErrorDomain",
    "WKWebsiteDataTypeCookies",
    "WKWebsiteDataTypeDiskCache",
    "WKWebsiteDataTypeFetchCache",
    "WKWebsiteDataTypeFileSystem",
    "WKWebsiteDataTypeHashSalt",
    "WKWebsiteDataTypeIndexedDBDatabases",
    "WKWebsiteDataTypeLocalStorage",
    "WKWebsiteDataTypeMediaKeys",
    "WKWebsiteDataTypeMemoryCache",
    "WKWebsiteDataTypeOfflineWebApplicationCache",
    "WKWebsiteDataTypeSearchFieldRecentSearches",
    "WKWebsiteDataTypeServiceWorkerRegistrations",
    "WKWebsiteDataTypeSessionStorage",
    "WKWebsiteDataTypeWebSQLDatabases",
    "WebKitErrorDomain",
    "WebKitErrorMIMETypeKey",
    "WebKitErrorPlugInNameKey",
    "WebKitErrorPlugInPageURLStringKey",
    "WebActionButtonKey",
    "WebActionElementKey",
    "WebActionModifierFlagsKey",
    "WebActionNavigationTypeKey",
    "WebActionOriginalURLKey",
];

pub fn data_symbols() -> Vec<(String, u64)> {
    static SYMBOLS: std::sync::OnceLock<Vec<(String, u64)>> = std::sync::OnceLock::new();
    SYMBOLS.get_or_init(constants).clone()
}

fn constants() -> Vec<(String, u64)> {
    CONSTANTS
        .iter()
        .chain(view::NOTIFICATIONS)
        .filter_map(|name| {
            let text = value::host_constant(name)?;
            let symbol = format!("_{name}");
            let value = corefoundation::base::interned_name(&text);
            let cell = corefoundation::base::global_cell(&symbol, value);
            Some((symbol, cell))
        })
        .collect()
}
