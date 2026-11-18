use super::*;

/// A page-backed snapshot of out-of-line message bytes.
pub(crate) struct Snapshot {
    object: Arc<Object>,
    pub offset: u64,
    pub size: u64,
}

impl Snapshot {
    pub fn fd(&self) -> libc::c_int {
        self.object.fd()
    }
}

fn snapshot_length(offset: u64, size: u64) -> Option<u64> {
    let page = super::super::info::page_size();
    offset
        .checked_add(size)?
        .checked_add(page - 1)
        .map(|end| end & !(page - 1))
}

/// Copy the sender's exact range into zero-filled page-backed storage.
pub(crate) fn snapshot(address: u64, size: u64) -> Result<Snapshot, i32> {
    if size == 0 {
        return Err(KERN_INVALID_ARGUMENT);
    }
    let page = super::super::info::page_size();
    let offset = address & (page - 1);
    let length = snapshot_length(offset, size).ok_or(KERN_INVALID_ADDRESS)?;
    let object = Object::new(length)?;
    let view = View::new(&object, 0, length, libc::PROT_READ | libc::PROT_WRITE)?;
    let start = usize::try_from(offset).map_err(|_| KERN_INVALID_ADDRESS)?;
    let size = usize::try_from(size).map_err(|_| KERN_INVALID_ADDRESS)?;
    let into = unsafe { std::slice::from_raw_parts_mut(view.at.add(start), size) };
    local::read(address, into)?;
    drop(view);
    Ok(Snapshot {
        object,
        offset,
        size: size as u64,
    })
}

/// Map a received snapshot and return the descriptor's offset address.
pub(crate) fn map_snapshot(fd: OwnedFd, offset: u64, size: u64) -> Result<u64, i32> {
    if size == 0 {
        return Ok(0);
    }
    let page = super::super::info::page_size();
    if offset >= page {
        return Err(MACH_RCV_BODY_ERROR);
    }
    let length = snapshot_length(offset, size).ok_or(MACH_RCV_BODY_ERROR)?;
    let object = Arc::new(Object { fd });
    let mut stat: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(object.fd(), &mut stat) } != 0
        || stat.st_mode & libc::S_IFMT != libc::S_IFREG
        || stat.st_size < 0
        || length > stat.st_size as u64
    {
        return Err(MACH_RCV_BODY_ERROR);
    }
    let access = unsafe { libc::fcntl(object.fd(), libc::F_GETFL) };
    if access < 0 || access & libc::O_ACCMODE != libc::O_RDWR {
        return Err(MACH_RCV_BODY_ERROR);
    }
    let mapped = local::place(
        0,
        length,
        0,
        local::VM_FLAGS_ANYWHERE,
        local::Backing::Object {
            fd: object.fd(),
            offset: 0,
        },
        libc::PROT_READ | libc::PROT_WRITE,
    )?;
    super::record(mapped, length, object, 0);
    Ok(mapped + offset)
}

impl Entry {
    pub(crate) fn is_copy(&self) -> bool {
        self.is_copy
    }

    pub(crate) fn same_capability(&self, other: &Self) -> bool {
        self.identity == other.identity
            && self.offset == other.offset
            && self.size == other.size
            && self.protection == other.protection
            && self.is_copy == other.is_copy
            && file_identity(self.object.fd())
                .zip(file_identity(other.object.fd()))
                .is_some_and(|(left, right)| left == right)
    }
}

fn file_identity(fd: libc::c_int) -> Option<(libc::dev_t, libc::ino_t)> {
    let _host = crate::syscall::ScopedHostSyscallContext::new();
    let mut stat: libc::stat = unsafe { std::mem::zeroed() };
    (unsafe { libc::fstat(fd, &mut stat) } == 0).then_some((stat.st_dev, stat.st_ino))
}

pub(crate) fn adopt(
    identity: u64,
    fd: OwnedFd,
    offset: u64,
    size: u64,
    protection: i32,
    is_copy: bool,
) -> Result<Arc<Entry>, i32> {
    let _host = crate::syscall::ScopedHostSyscallContext::new();
    let page = super::super::info::page_size();
    if identity == 0
        || size == 0
        || !offset.is_multiple_of(page)
        || !size.is_multiple_of(page)
        || protection & !VM_PROT_ALL != 0
    {
        return Err(MACH_RCV_BODY_ERROR);
    }
    let mut stat: libc::stat = unsafe { std::mem::zeroed() };
    if unsafe { libc::fstat(fd.as_raw_fd(), &mut stat) } != 0
        || stat.st_mode & libc::S_IFMT != libc::S_IFREG
        || stat.st_size < 0
        || offset
            .checked_add(size)
            .is_none_or(|end| end > stat.st_size as u64)
    {
        return Err(MACH_RCV_BODY_ERROR);
    }
    let access = unsafe { libc::fcntl(fd.as_raw_fd(), libc::F_GETFL) };
    if access < 0
        || access & libc::O_ACCMODE == libc::O_WRONLY
        || (protection & VM_PROT_WRITE != 0 && access & libc::O_ACCMODE == libc::O_RDONLY)
    {
        return Err(MACH_RCV_BODY_ERROR);
    }
    Ok(Arc::new(Entry {
        identity,
        object: Arc::new(Object { fd }),
        offset,
        size,
        protection,
        is_copy,
    }))
}
