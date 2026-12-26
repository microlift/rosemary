//! The host's libc calls a guest of the builtin libc is not handed.
//!
//! Each takes or answers a path, or one of this crate's own objects. The
//! host's would read a guest path as a host one - under a prefix, the user's
//! own files - so an unimplemented one is unbound instead.

/// Exact names, without the leading underscore.
pub const REFUSED: &[&str] = &[
    // An ACL, a `filesec_t` or a directory stream of this crate's.
    "acl_copy_ext",
    "acl_copy_ext_native",
    "acl_copy_int",
    "acl_copy_int_native",
    "mkdirx_np",
    "mkfifox_np",
    "openx_np",
    "umaskx_np",
    "__opendir2",
    "fts_open_b",
    "scandir_b",
    // A path.
    "acct",
    "chroot",
    "dbm_open",
    "dbopen",
    "exchangedata",
    "execvP",
    "fchflagsat",
    "fsgetpath",
    "ftw",
    "guarded_open_dprotected_np",
    "guarded_open_np",
    "mkstemp_dprotected_np",
    "mkstempsat_np",
    "mount",
    "nftw",
    "openat_dprotected_np",
    "pthread_chdir_np",
    "quotactl",
    "removefile",
    "removefileat",
    "revoke",
    "searchfs",
    "setattrlistat",
    "tempnam",
    "tmpnam",
    "unmount",
    "wordexp",
];

pub fn refuses(name: &str) -> bool {
    crate::libc_backend::using_builtin() && REFUSED.contains(&name)
}
