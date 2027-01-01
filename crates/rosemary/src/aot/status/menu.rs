//! Native AppKit, confined to the helper's main thread. The timer also runs
//! during menu tracking so progress changes while the menu is open.

use std::cell::RefCell;
use std::ptr::{null, null_mut};

use crate::objc::host;
use crate::objc::send::{
    Id, Sel, class, class_method, ns_string, pool_pop, pool_push, responds, sel, send0, send1,
    send2, send3, send4, send5,
};

use super::{INTERVAL, Monitor, NORMAL, STOP};

const ACCESSORY: isize = 1;
const VARIABLE_LENGTH: f64 = -1.0;
const TITLE: &str = "Rosemary AOT Compilation";

thread_local! {
    static MENU: RefCell<Option<Menu>> = const { RefCell::new(None) };
}

struct Menu {
    monitor: Monitor,
    item: Id,
    menu: Id,
    normal: Id,
    stop: Id,
    rows: Vec<(Id, String)>,
}

extern "C" fn action(_: Id, selector: Sel, _: Id) {
    MENU.with_borrow_mut(|slot| {
        if let Some(menu) = slot {
            menu.monitor.send(if selector == sel("normal:") {
                NORMAL
            } else {
                STOP
            });
        }
    });
}

extern "C" fn tick(_: Id, _: Sel, _: Id) {
    MENU.with_borrow_mut(|slot| {
        let Some(menu) = slot else { return };
        if !menu.monitor.refresh() {
            // SAFETY: the status bar created this item on this thread.
            unsafe {
                let bar = class_method("NSStatusBar", "systemStatusBar");
                send1::<(), _>(bar, sel("removeStatusItem:"), menu.item);
            }
            std::process::exit(0);
        }
        menu.update();
    });
}

impl Menu {
    fn update(&mut self) {
        let tasks = &self.monitor.tasks;
        // SAFETY: the menu owns these items until removal. Index zero is the
        // heading, followed by one disabled row per task and the actions.
        unsafe {
            while self.rows.len() > tasks.len() {
                let (row, _) = self.rows.pop().unwrap();
                send1::<(), _>(self.menu, sel("removeItem:"), row);
            }
            for (index, task) in tasks.iter().enumerate() {
                if index == self.rows.len() {
                    let row: Id = send4(
                        self.menu,
                        sel("insertItemWithTitle:action:keyEquivalent:atIndex:"),
                        ns_string(""),
                        null::<std::ffi::c_void>(),
                        ns_string(""),
                        (index + 1) as isize,
                    );
                    send1::<(), _>(row, sel("setEnabled:"), false);
                    self.rows.push((row, String::new()));
                }
                let (row, title) = &mut self.rows[index];
                if *title != task.title {
                    send1::<(), _>(*row, sel("setTitle:"), ns_string(&task.title));
                    title.clone_from(&task.title);
                }
            }
            send1::<(), _>(
                self.normal,
                sel("setEnabled:"),
                tasks.iter().any(|t| t.state != NORMAL && t.state != STOP),
            );
            send1::<(), _>(
                self.stop,
                sel("setEnabled:"),
                tasks.iter().any(|t| t.state != STOP),
            );
        }
    }
}

pub(super) fn run(monitor: Monitor) {
    if host::backend() != host::Backend::Native {
        return;
    }
    // SAFETY: load AppKit only here. The framework and controller live for
    // the entire event loop, and all sends match the native method prototypes.
    unsafe {
        let appkit = libc::dlopen(
            c"/System/Library/Frameworks/AppKit.framework/AppKit".as_ptr(),
            libc::RTLD_NOW,
        );
        if appkit.is_null() {
            return;
        }
        let modes = libc::dlsym(appkit, c"NSRunLoopCommonModes".as_ptr()).cast::<Id>();
        if modes.is_null() {
            return;
        }
        let pool = pool_push();
        let app = class_method("NSApplication", "sharedApplication");
        send1::<bool, _>(app, sel("setActivationPolicy:"), ACCESSORY);
        let controller =
            host::objc_allocateClassPair(class("NSObject"), c"RosemaryAotMenu".as_ptr(), 0);
        for (name, imp) in [
            ("tick:", tick as host::Imp),
            ("normal:", action as host::Imp),
            ("stop:", action as host::Imp),
        ] {
            host::class_addMethod(controller, sel(name), imp, c"v@:@".as_ptr());
        }
        host::objc_registerClassPair(controller);
        let target: Id = send0(controller, sel("new"));

        let bar = class_method("NSStatusBar", "systemStatusBar");
        let item: Id = send1(bar, sel("statusItemWithLength:"), VARIABLE_LENGTH);
        let button: Id = send0(item, sel("button"));
        let symbol = sel("imageWithSystemSymbolName:accessibilityDescription:");
        let image: Id = if responds(class("NSImage"), symbol) {
            send2(class("NSImage"), symbol, ns_string("cpu"), ns_string(TITLE))
        } else {
            null_mut()
        };
        if image.is_null() {
            send1::<(), _>(button, sel("setTitle:"), ns_string("AOT"));
        } else {
            send1::<(), _>(button, sel("setImage:"), image);
        }
        send1::<(), _>(button, sel("setToolTip:"), ns_string(TITLE));

        let menu = class_method("NSMenu", "new");
        send1::<(), _>(menu, sel("setAutoenablesItems:"), false);
        let add = |title: &str, action: Sel| -> Id {
            let row: Id = send3(
                menu,
                sel("addItemWithTitle:action:keyEquivalent:"),
                ns_string(title),
                action,
                ns_string(""),
            );
            send1::<(), _>(row, sel("setTarget:"), target);
            row
        };
        let section = sel("sectionHeaderWithTitle:");
        if responds(class("NSMenuItem"), section) {
            let header: Id = send1(class("NSMenuItem"), section, ns_string(TITLE));
            send1::<(), _>(menu, sel("addItem:"), header);
        } else {
            let header = add(TITLE, null());
            send1::<(), _>(header, sel("setEnabled:"), false);
        }
        send1::<(), _>(
            menu,
            sel("addItem:"),
            class_method("NSMenuItem", "separatorItem"),
        );
        let normal = add("Use Normal Priority for All", sel("normal:"));
        let stop = add("Stop All Builds", sel("stop:"));
        let mut state = Menu {
            monitor,
            item,
            menu,
            normal,
            stop,
            rows: Vec::new(),
        };
        state.update();
        MENU.set(Some(state));
        send1::<(), _>(item, sel("setMenu:"), menu);

        let timer: Id = send5(
            class("NSTimer"),
            sel("timerWithTimeInterval:target:selector:userInfo:repeats:"),
            INTERVAL.as_secs_f64(),
            target,
            sel("tick:"),
            null_mut::<std::ffi::c_void>(),
            true,
        );
        let run_loop = class_method("NSRunLoop", "mainRunLoop");
        send2::<(), _, _>(run_loop, sel("addTimer:forMode:"), timer, *modes);
        send0::<()>(app, sel("run"));
        pool_pop(pool);
    }
}
