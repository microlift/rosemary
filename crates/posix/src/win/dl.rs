//! Dynamic libraries.

use std::cell::RefCell;
use std::ffi::{CStr, CString};
use std::ops::Range;

use windows_sys::Win32::Foundation::{FreeLibrary, HMODULE};
use windows_sys::Win32::System::LibraryLoader::{
    GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS, GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT,
    GetModuleFileNameW, GetModuleHandleExW, GetModuleHandleW, GetProcAddress, LoadLibraryW,
};
use windows_sys::Win32::System::ProcessStatus::{GetModuleInformation, MODULEINFO};
use windows_sys::Win32::System::Threading::GetCurrentProcess;

use super::lock::Mutex;
use super::path::{from_wide, to_posix, wide};
use super::*;

pub const RTLD_DEFAULT: *mut c_void = std::ptr::null_mut();
pub const RTLD_NEXT: *mut c_void = !0usize as *mut c_void;

/// Libraries whose names `dlsym(RTLD_DEFAULT)` also finds, as handles.
static GLOBAL: Mutex<Vec<usize>> = Mutex::new(Vec::new());

thread_local! {
    static ERROR: RefCell<Option<CString>> = const { RefCell::new(None) };
    /// What `dlerror` last handed out, which stays valid until it is asked again.
    static SHOWN: RefCell<Option<CString>> = const { RefCell::new(None) };
}

fn fail(what: String) {
    ERROR.set(CString::new(what).ok());
}

/// The Win32 calls' own account of what went wrong.
fn failed(what: &str) {
    fail(format!("{what}: {}", std::io::Error::last_os_error()));
}

pub unsafe extern "C" fn dlopen(path: *const c_char, flags: c_int) -> *mut c_void {
    if path.is_null() {
        // SAFETY: null names the program.
        return unsafe { GetModuleHandleW(std::ptr::null()) };
    }
    // SAFETY: the caller's string.
    let path = match unsafe { super::path::from_c(path) } {
        Ok(path) => path,
        Err(errno) => {
            fail(errno::message(errno).to_string_lossy().into_owned());
            return std::ptr::null_mut();
        }
    };
    let name = wide(&path);
    // SAFETY: a NUL-terminated name.
    let module = unsafe {
        match flags & RTLD_NOLOAD {
            0 => LoadLibraryW(name.as_ptr()),
            _ => {
                let mut module = std::ptr::null_mut();
                GetModuleHandleExW(0, name.as_ptr(), &mut module);
                module
            }
        }
    };
    if module.is_null() {
        failed(&path.to_string_lossy());
    } else if flags & RTLD_GLOBAL != 0 {
        let mut global = GLOBAL.lock();
        if !global.contains(&(module as usize)) {
            global.push(module as usize);
        }
    }
    module
}

pub unsafe extern "C" fn dlclose(handle: *mut c_void) -> c_int {
    // SAFETY: a handle `dlopen` returned; the program's own is not counted.
    unsafe {
        if handle == GetModuleHandleW(std::ptr::null()) {
            return 0;
        }
        match FreeLibrary(handle) {
            0 => {
                failed("dlclose");
                -1
            }
            _ => 0,
        }
    }
}

pub unsafe extern "C" fn dlerror() -> *mut c_char {
    let error = ERROR.take();
    SHOWN.with_borrow_mut(|shown| {
        *shown = error;
        shown
            .as_ref()
            .map_or(std::ptr::null_mut(), |text| text.as_ptr().cast_mut())
    })
}

pub unsafe extern "C" fn dlsym(handle: *mut c_void, name: *const c_char) -> *mut c_void {
    // SAFETY: the caller's string; a null handle names nothing.
    let (text, program) = unsafe {
        (
            CStr::from_ptr(name).to_bytes(),
            GetModuleHandleW(std::ptr::null()),
        )
    };
    let look_in = |module: HMODULE| -> *mut c_void {
        // SAFETY: a loaded library's handle.
        unsafe { GetProcAddress(module, name.cast()) }
            .map_or(std::ptr::null_mut(), |found| found as *mut c_void)
    };
    let found = if handle == RTLD_DEFAULT || handle == program {
        let known = known(text);
        match known.is_null() {
            true => GLOBAL
                .lock()
                .iter()
                .map(|&module| look_in(module as HMODULE))
                .find(|found| !found.is_null())
                .unwrap_or(std::ptr::null_mut()),
            false => known,
        }
    } else if handle == RTLD_NEXT {
        std::ptr::null_mut()
    } else {
        look_in(handle)
    };
    if found.is_null() {
        fail(format!(
            "undefined symbol: {}",
            String::from_utf8_lossy(text)
        ));
    }
    found
}

pub unsafe extern "C" fn dladdr(address: *const c_void, out: *mut Dl_info) -> c_int {
    const FLAGS: u32 =
        GET_MODULE_HANDLE_EX_FLAG_FROM_ADDRESS | GET_MODULE_HANDLE_EX_FLAG_UNCHANGED_REFCOUNT;
    /// Names handed out, one for each library ever asked about.
    static NAMES: Mutex<Vec<(usize, CString)>> = Mutex::new(Vec::new());
    let mut module: HMODULE = std::ptr::null_mut();
    // SAFETY: an address that is only looked up.
    if unsafe { GetModuleHandleExW(FLAGS, address.cast(), &mut module) } == 0 {
        return 0;
    }
    let mut names = NAMES.lock();
    let at = match names
        .iter()
        .position(|(known, _)| *known == module as usize)
    {
        Some(at) => at,
        None => {
            let mut buffer = [0u16; 1024];
            // SAFETY: a buffer with its length.
            unsafe { GetModuleFileNameW(module, buffer.as_mut_ptr(), buffer.len() as u32) };
            let name = CString::new(to_posix(&from_wide(&buffer))).unwrap_or_default();
            names.push((module as usize, name));
            names.len() - 1
        }
    };
    // SAFETY: the caller's object. The names are never removed, and moving a `CString`
    // leaves its text in place.
    unsafe {
        out.write(Dl_info {
            dli_fname: names[at].1.as_ptr(),
            dli_fbase: module,
            dli_sname: std::ptr::null(),
            dli_saddr: std::ptr::null_mut(),
        });
    }
    1
}

/// The addresses a loaded library has.
pub(crate) fn module_range(name: &str) -> Option<Range<u64>> {
    let name = wide(name.as_ref());
    // SAFETY: a NUL-terminated name, and a structure with its size.
    unsafe {
        let module = GetModuleHandleW(name.as_ptr());
        if module.is_null() {
            return None;
        }
        let mut info = MODULEINFO::default();
        let size = size_of::<MODULEINFO>() as u32;
        let ok = GetModuleInformation(GetCurrentProcess(), module, &mut info, size);
        let start = info.lpBaseOfDll as u64;
        (ok != 0).then(|| start..start + u64::from(info.SizeOfImage))
    }
}

/// The C library by name, which on Windows no library exports: what is here means and
/// is laid out as it is on Linux. The C runtime's own functions are left out where they
/// are not, rather than found by looking there.
fn known(name: &[u8]) -> *mut c_void {
    extern "C" fn __stack_chk_fail() -> ! {
        eprintln!("*** stack smashing detected ***: terminated");
        // SAFETY: it asks nothing of its caller.
        unsafe { abort() }
    }
    macro_rules! table {
        ($($name:ident $(= $target:expr)?;)*) => {
            match name {
                $(_ if name == stringify!($name).as_bytes() => {
                    table!(@ $name $($target)?) as *const c_void
                })*
                _ => std::ptr::null(),
            }
        };
        (@ $name:ident) => { $name };
        (@ $name:ident $target:expr) => { $target };
    }
    macro_rules! names {
        ($($name:ident)*) => { table! { $($name;)* } };
    }
    let aliases = table! {
        _Exit = _exit;
        strtoimax = strtoll;
        strtoumax = strtoull;
        strtoq = strtoll;
        strtouq = strtoull;
        timezone = &raw const timezone;
        tzname = &raw const tzname;
        if_nameindex = if_nameindex;
    };
    if !aliases.is_null() {
        return aliases.cast_mut();
    }
    let found = names! {
        memchr memcmp memcpy memmem memmove memset strcasecmp strcasestr strcat strchr
        strcmp strcoll strcpy strcspn strdup strlcat strlcpy strlen strncasecmp
        strncasecmp_l strncat strncmp strncpy strndup strnlen strpbrk strrchr strsep
        strspn strstr strtok strtok_r strxfrm stpcpy swab bcmp bcopy index rindex
        __stpcpy_chk __strncat_chk basename dirname
        abort calloc div free malloc rand rand_r random realloc srand srandom strtol
        strtoll strtoul strtoull posix_memalign qsort bsearch getentropy
        arc4random_uniform tsearch tfind tdelete twalk hcreate hdestroy hsearch
        isalnum isalpha isascii isblank iscntrl isdigit isgraph islower isprint ispunct
        isspace isupper isxdigit tolower toupper iswalnum iswalpha iswblank iswcntrl
        iswdigit iswgraph iswlower iswprint iswpunct iswspace iswupper iswxdigit
        towlower towupper
        btowc mblen mbrlen mbrtowc mbsinit mbsnrtowcs mbsrtowcs mbstowcs mbtowc wcrtomb
        wcscat wcschr wcscmp wcscoll wcscoll_l wcscpy wcscspn wcsdup wcsftime wcslen
        wcsncat wcsncmp wcsncpy wcsnlen wcsnrtombs wcspbrk wcsrchr wcsrtombs wcsspn
        wcsstr wcstod wcstof wcstok wcstol wcstoll wcstombs wcstoul wcstoull wcswidth
        wcsxfrm wcsxfrm_l wctob wctomb wcwidth wmemchr wmemcmp wmemcpy wmemmove wmemset
        localeconv uselocale
        _exit __stack_chk_fail alarm setitimer pause fsync ftruncate isatty pipe pipe2
        pread pwrite read readv write close sync getpid fchdir fchmod flock umask
        dirfd lockf creat mkostemp mkfifo mkfifoat mknod mknodat chroot ftok rewinddir
        seekdir telldir
        getpgid getpgrp getpriority getsid setpgid setpriority setsid nice getpagesize
        getdtablesize getloadavg getlogin getlogin_r getpwent setpwent endpwent getgrent
        setgrent endgrent getusershell setusershell endusershell openlog closelog
        tcdrain tcflow tcflush tcgetpgrp tcsendbreak tcsetpgrp ttyname ttyname_r
        gethostname listen shutdown inet_addr inet_aton inet_ntoa if_freenameindex
        endservent getservent setservent
        sem_close sem_open sem_post sem_trywait sem_unlink sem_wait
        asctime asctime_r ctime ctime_r difftime localtime localtime_r mktime strftime
        strptime timegm times tzset
        mlock munlock mincore dlsym dlopen dlclose dlerror
    };
    match found.is_null() {
        true => super::math::known(name),
        false => found,
    }
    .cast_mut()
}
