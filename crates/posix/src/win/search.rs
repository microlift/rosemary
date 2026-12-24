//! `search.h`: a binary tree whose nodes begin with their key, and one hash table.

use std::collections::HashMap;
use std::ffi::{CStr, CString};

use super::errno::returning;
use super::lock::Mutex;
use super::*;

type Compare = unsafe extern "C" fn(*const c_void, *const c_void) -> c_int;
type Visit = unsafe extern "C" fn(*const c_void, c_uint, c_int);

#[repr(C)]
struct Node {
    /// First, because a caller reads its key through the node.
    key: *const c_void,
    children: [*mut Node; 2],
}

const PREORDER: c_uint = 0;
const POSTORDER: c_uint = 1;
const ENDORDER: c_uint = 2;
const LEAF: c_uint = 3;

/// The link that holds `key`, or the null one where it belongs, and the node above it.
///
/// # Safety
/// `root` must be a tree these functions made, ordered by `compare`.
unsafe fn find(
    key: *const c_void,
    root: *mut *mut Node,
    compare: Compare,
) -> (*mut *mut Node, *mut Node) {
    let (mut link, mut above) = (root, std::ptr::null_mut());
    // SAFETY: the caller's tree and comparison.
    unsafe {
        while let Some(node) = (*link).as_mut() {
            let order = compare(key, node.key);
            if order == 0 {
                break;
            }
            above = node;
            link = &mut node.children[usize::from(order > 0)];
        }
    }
    (link, above)
}

pub unsafe extern "C" fn tsearch(
    key: *const c_void,
    root: *mut *mut c_void,
    compare: Compare,
) -> *mut c_void {
    if root.is_null() {
        return std::ptr::null_mut();
    }
    // SAFETY: the caller's tree.
    unsafe {
        let (link, _) = find(key, root.cast(), compare);
        if (*link).is_null() {
            *link = Box::into_raw(Box::new(Node {
                key,
                children: [std::ptr::null_mut(); 2],
            }));
        }
        (*link).cast()
    }
}

pub unsafe extern "C" fn tfind(
    key: *const c_void,
    root: *const *mut c_void,
    compare: Compare,
) -> *mut c_void {
    match root.is_null() {
        true => std::ptr::null_mut(),
        // SAFETY: the caller's tree, which finding does not change.
        false => unsafe { *find(key, root.cast_mut().cast(), compare).0 }.cast(),
    }
}

pub unsafe extern "C" fn tdelete(
    key: *const c_void,
    root: *mut *mut c_void,
    compare: Compare,
) -> *mut c_void {
    if root.is_null() {
        return std::ptr::null_mut();
    }
    // SAFETY: the caller's tree, whose node is taken out before it is freed.
    unsafe {
        let (link, above) = find(key, root.cast(), compare);
        let node = *link;
        if node.is_null() {
            return std::ptr::null_mut();
        }
        let [left, right] = (*node).children;
        *link = match (left.is_null(), right.is_null()) {
            (true, _) => right,
            (_, true) => left,
            _ => {
                // The next in order takes its place.
                let mut next: *mut *mut Node = &mut (*node).children[1];
                while !(**next).children[0].is_null() {
                    next = &mut (**next).children[0];
                }
                let heir = *next;
                *next = (*heir).children[1];
                (*heir).children = (*node).children;
                heir
            }
        };
        drop(Box::from_raw(node));
        // Without a node above, anything that is not null: the root has gone.
        match above.is_null() {
            true => root.cast(),
            false => above.cast(),
        }
    }
}

pub unsafe extern "C" fn twalk(root: *const c_void, visit: Visit) {
    unsafe fn walk(node: *const Node, visit: Visit, depth: c_int) {
        // SAFETY: a node of the caller's tree, given to its function.
        unsafe {
            let [left, right] = (*node).children;
            let at = |order| visit(node.cast(), order, depth);
            if left.is_null() && right.is_null() {
                return at(LEAF);
            }
            at(PREORDER);
            if !left.is_null() {
                walk(left, visit, depth + 1);
            }
            at(POSTORDER);
            if !right.is_null() {
                walk(right, visit, depth + 1);
            }
            at(ENDORDER);
        }
    }
    if !root.is_null() {
        // SAFETY: the caller's tree.
        unsafe { walk(root.cast(), visit, 0) };
    }
}

#[repr(C)]
#[derive(Clone, Copy)]
pub struct ENTRY {
    pub key: *mut c_char,
    pub data: *mut c_void,
}

struct Table {
    entries: HashMap<CString, Box<ENTRY>>,
    most: usize,
}

// SAFETY: the pointers are the caller's, and are only handed back.
unsafe impl Send for Table {}

static TABLE: Mutex<Option<Table>> = Mutex::new(None);

const ENTER: c_int = 1;

pub unsafe extern "C" fn hcreate(most: size_t) -> c_int {
    let mut table = TABLE.lock();
    if table.is_some() {
        return 0;
    }
    *table = Some(Table {
        entries: HashMap::new(),
        most,
    });
    1
}

pub unsafe extern "C" fn hdestroy() {
    *TABLE.lock() = None;
}

pub unsafe extern "C" fn hsearch(item: ENTRY, action: c_int) -> *mut ENTRY {
    let mut table = TABLE.lock();
    let Some(table) = table.as_mut() else {
        return returning(Err(ESRCH), std::ptr::null_mut());
    };
    // SAFETY: the caller's NUL-terminated key.
    let key = unsafe { CStr::from_ptr(item.key) };
    if let Some(found) = table.entries.get_mut(key) {
        return &mut **found;
    }
    let result = match action {
        ENTER if table.entries.len() < table.most => Ok(()),
        ENTER => Err(ENOMEM),
        _ => Err(ESRCH),
    };
    returning(
        result.map(|()| {
            let entry = table.entries.entry(key.to_owned());
            std::ptr::from_mut(&mut **entry.or_insert(Box::new(item)))
        }),
        std::ptr::null_mut(),
    )
}
