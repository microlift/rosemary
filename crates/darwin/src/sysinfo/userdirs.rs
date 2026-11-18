use std::ffi::{CStr, CString};
use std::fs::File;
use std::os::fd::{AsRawFd, FromRawFd};
use std::os::unix::fs::MetadataExt;
use std::sync::Mutex;

mod name;
use name::{BASE, CACHE, SUBDIRECTORIES, TEMPORARY, TOP, TRANSLOCATION, USER};

const PATH_MAX: usize = crate::stat::DARWIN_PATH_MAX;
const SF_NOUNLINK: u32 = 0x0010_0000;
static ROOT: Mutex<Option<(u32, CString)>> = Mutex::new(None);
static PROVISION: Mutex<()> = Mutex::new(());

fn environment(name: &CStr) -> Option<CString> {
    // SAFETY: getenv's result is a live C string or null.
    let value = unsafe { crate::env::getenv(name.as_ptr()) };
    (!value.is_null()).then(|| unsafe { CStr::from_ptr(value).to_owned() })
}

fn exists(path: &CStr) -> bool {
    // SAFETY: a live path and POSIX F_OK.
    unsafe { crate::stat::access(path.as_ptr(), libc::F_OK) == 0 }
}

fn open_at(parent: &File, name: &CStr) -> Result<File, i32> {
    // No privileged service operation follows a guest-supplied symlink.
    let fd = unsafe {
        libc::openat(
            parent.as_raw_fd(),
            name.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(crate::errno::get());
    }
    // SAFETY: openat returned a new owned descriptor.
    Ok(unsafe { File::from_raw_fd(fd) })
}

fn create_at(
    parent: &File,
    name: &CStr,
    mode: u32,
    owner: (u32, u32),
) -> Result<(File, bool), i32> {
    let created =
        unsafe { libc::mkdirat(parent.as_raw_fd(), name.as_ptr(), mode as libc::mode_t) } == 0;
    if !created && crate::errno::get() != libc::EEXIST {
        return Err(crate::errno::get());
    }
    let file = open_at(parent, name)?;
    if created {
        // The daemon's umask is independent of the calling application's.
        if unsafe { libc::fchmod(file.as_raw_fd(), mode as libc::mode_t) } != 0 {
            return Err(crate::errno::get());
        }
        let metadata = file
            .metadata()
            .map_err(|error| error.raw_os_error().unwrap_or(libc::EIO))?;
        prefix::ownership::record(
            prefix::ownership::Found::Fd(file.as_raw_fd()),
            metadata.dev(),
            Some(owner),
        )
        .map_err(|error| error.raw_os_error().unwrap_or(libc::EIO))?;
    }
    Ok((file, created))
}

fn provision(uid: u32, gid: u32, root: &CStr) -> Result<(), i32> {
    let _serial = PROVISION.lock().unwrap_or_else(|error| error.into_inner());
    let host = prefix::ns::to_host(c"/var/folders");
    let fd = unsafe {
        libc::open(
            host.as_ptr(),
            libc::O_RDONLY | libc::O_DIRECTORY | libc::O_NOFOLLOW | libc::O_CLOEXEC,
        )
    };
    if fd < 0 {
        return Err(crate::errno::get());
    }
    // SAFETY: a new descriptor from open above.
    let folders = unsafe { File::from_raw_fd(fd) };
    let metadata = folders
        .metadata()
        .map_err(|error| error.raw_os_error().unwrap_or(libc::EIO))?;
    if !prefix::ownership::inside(
        prefix::ownership::Found::Fd(folders.as_raw_fd()),
        metadata.dev(),
    ) {
        return Err(libc::EPERM);
    }
    let mut parts = root.to_bytes()[BASE.len()..].split(|byte| *byte == b'/');
    let bucket = CString::new(parts.next().unwrap()).unwrap();
    let user = CString::new(parts.next().unwrap()).unwrap();
    // FIXME (ACCURACY): SIP/rootless no-unlink flags need a namespace policy owner.
    let (bucket, _) = create_at(&folders, &bucket, 0o755, (0, 0))?;
    let (user, created) = create_at(&bucket, &user, 0o755, (uid, gid))?;
    if created {
        for which in [USER, CACHE, TEMPORARY, TRANSLOCATION] {
            let (component, mode) = SUBDIRECTORIES[which as usize];
            create_at(&user, component, mode, (uid, gid))?;
        }
    }
    Ok(())
}

fn user_root(uid: u32) -> Result<CString, i32> {
    let cached = ROOT
        .lock()
        .unwrap_or_else(|error| error.into_inner())
        .as_ref()
        .filter(|(owner, _)| *owner == uid)
        .map(|(_, path)| path.clone());
    if let Some(cached) = cached
        && exists(&cached)
    {
        return Ok(cached);
    }
    let mut uuid = [0; 16];
    // Allocation callbacks may reenter, so no cache or provision lock is held.
    let status = unsafe { crate::acl::mbr_uid_to_uuid(uid, uuid.as_mut_ptr()) };
    if status != 0 {
        return Err(status);
    }
    let root = name::local_name(uid, &uuid, TOP).unwrap();
    if !exists(&root) {
        if prefix::ns::current().is_none() {
            return Err(libc::EPERM);
        }
        let gid = crate::passwd::primary_group(uid).unwrap_or(0);
        // Native create_user_local logs failures; its caller checks the resulting path.
        let _ = provision(uid, gid, &root);
        if !exists(&root) {
            return Err(libc::EPERM);
        }
    }
    *ROOT.lock().unwrap_or_else(|error| error.into_inner()) = Some((uid, root.clone()));
    Ok(root)
}

fn make_client_directory(path: &CStr, mode: u32) -> Result<(), i32> {
    if unsafe { crate::fs::mkdir(path.as_ptr(), mode as libc::mode_t) } != 0 {
        return if crate::errno::get() == libc::EEXIST {
            Ok(())
        } else {
            Err(crate::errno::get())
        };
    }
    let credentials = crate::credentials::current();
    let chown_failed =
        unsafe { crate::fs::lchown(path.as_ptr(), credentials.euid, credentials.egid) } != 0;
    let mut stat = std::mem::MaybeUninit::<crate::stat::Stat>::uninit();
    if unsafe { crate::stat::lstat(path.as_ptr(), stat.as_mut_ptr()) } == 0 {
        let stat = unsafe { stat.assume_init() };
        if u32::from(stat.mode) & 0o777 != mode && stat.flags & SF_NOUNLINK == 0 {
            // Native makeDirectory logs chmod failures without changing its return status.
            unsafe { crate::fs::chmod(path.as_ptr(), mode as libc::mode_t) };
        }
    }
    if chown_failed {
        Err(crate::errno::get())
    } else {
        Ok(())
    }
}

pub(super) fn directory(which: u32) -> Result<CString, i32> {
    if which >= SUBDIRECTORIES.len() as u32 {
        return Err(libc::EINVAL);
    }
    #[cfg(target_os = "macos")]
    if prefix::ns::current().is_none() {
        unsafe extern "C" {
            #[link_name = "_dirhelper"]
            fn native(which: i32, out: *mut libc::c_char, len: usize) -> *mut libc::c_char;
        }
        let mut buffer = [0; PATH_MAX];
        let output = unsafe { native(which as i32, buffer.as_mut_ptr(), buffer.len()) };
        return if output.is_null() {
            Err(crate::errno::get())
        } else {
            Ok(unsafe { CStr::from_ptr(output).to_owned() })
        };
    }
    // FIXME (ACCURACY): App Sandbox containers and restricted-process suffixes remain.
    let suffix = if which == TRANSLOCATION {
        None
    } else {
        environment(c"DIRHELPER_USER_DIR_SUFFIX")
    };
    let invalid_suffix = suffix
        .as_ref()
        .is_some_and(|value| !name::valid_suffix(value.to_bytes()));
    // The native fast/service path ignores the suffix getter's failure.
    let suffix = suffix.filter(|value| name::valid_suffix(value.to_bytes()));
    let root = user_root(crate::credentials::current().euid)?;
    let (component, mode) = SUBDIRECTORIES[which as usize];
    let mut path = root.to_bytes().to_vec();
    path.extend_from_slice(component.to_bytes());
    path.push(b'/');
    let parent = CString::new(path.clone()).unwrap();
    if let Some(suffix) = suffix.as_ref().filter(|value| !value.to_bytes().is_empty()) {
        path.extend_from_slice(suffix.to_bytes());
        path.push(b'/');
    }
    if path.len() >= PATH_MAX {
        return Err(libc::EINVAL);
    }
    let path = CString::new(path).unwrap();
    if exists(&path) {
        return Ok(path);
    }
    make_client_directory(&parent, mode)?;
    if invalid_suffix && prefix::ns::current().is_none() {
        return Err(crate::errno::get());
    }
    if path != parent {
        make_client_directory(&path, mode)?;
    }
    if which == TEMPORARY && environment(c"TMPDIR").as_deref() != Some(&path) {
        unsafe { crate::env::setenv(c"TMPDIR".as_ptr(), path.as_ptr(), 1) };
    }
    Ok(path)
}
