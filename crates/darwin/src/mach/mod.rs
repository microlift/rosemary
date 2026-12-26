use std::ffi::c_void;

pub mod bootstrap;
pub mod clock;
pub mod control;
pub mod entry;
pub(crate) mod fileport;
pub(crate) mod handoff;
pub mod info;
pub mod kern;
pub mod local;
pub mod msg;
mod ool;
pub mod remote;
pub mod senders;
pub mod service;
pub mod space;
pub mod sync;
pub mod task;
pub mod tasks;
pub mod thread;
pub mod vm;
pub mod wire;

/// `mach_timebase_info_data_t`: the ratio from ticks to nanoseconds.
#[repr(C)]
struct TimebaseInfo {
    numer: u32,
    denom: u32,
}

/// Nanoseconds from `clock`, or zero if the host declines to say.
fn nanoseconds(clock: libc::clockid_t) -> u64 {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `clock_gettime` writes the `timespec` it is given and nothing else.
    if unsafe { crate::syscall::clock_gettime(clock, &mut ts) } != 0 {
        return 0;
    }
    (ts.tv_sec as u64)
        .wrapping_mul(1_000_000_000)
        .wrapping_add(ts.tv_nsec as u64)
}

/// The guest's `mach_absolute_time`: nanoseconds, given the 1/1 timebase [`timebase_info`] reports.
pub fn absolute_time_nanos() -> u64 {
    nanoseconds(crate::clock::ABSOLUTE_TIME)
}

unsafe extern "C" fn absolute_time() -> u64 {
    absolute_time_nanos()
}

/// `kern_return_t mach_wait_until(uint64_t deadline)`: sleep until
/// `mach_absolute_time` reaches `deadline`. A signal ends the wait early with
/// `KERN_ABORTED`, as xnu's abort-safe wait does.
pub unsafe extern "C" fn wait_until(deadline: u64) -> i32 {
    const NANOS_PER_SEC: u64 = 1_000_000_000;
    crate::idle::reached(crate::idle::Idle::Wait);
    let deadline = libc::timespec {
        tv_sec: (deadline / NANOS_PER_SEC).min(libc::time_t::MAX as u64) as libc::time_t,
        tv_nsec: (deadline % NANOS_PER_SEC) as _,
    };
    match clock::sleep_until(crate::clock::ABSOLUTE_TIME, &deadline) {
        Ok(()) => kern::KERN_SUCCESS,
        Err(clock::Woken::Interrupted) => kern::KERN_ABORTED,
        Err(clock::Woken::Failed) => kern::KERN_FAILURE,
    }
}

/// Ticks including time the machine spent asleep.
unsafe extern "C" fn continuous_time() -> u64 {
    nanoseconds(crate::clock::CONTINUOUS_TIME)
}

/// `kern_return_t mach_timebase_info(mach_timebase_info_t)`.
unsafe extern "C" fn timebase_info(info: *mut c_void) -> i32 {
    if info.is_null() {
        // `KERN_INVALID_ARGUMENT`.
        return 4;
    }
    // SAFETY: the caller passes a `mach_timebase_info_data_t` to fill in, which
    // is the two words written here.
    unsafe {
        *(info as *mut TimebaseInfo) = TimebaseInfo { numer: 1, denom: 1 };
    }
    0
}

/// Host time in seconds on the same timeline as guest `mach_absolute_time`.
pub fn media_time() -> f64 {
    absolute_time_nanos() as f64 / 1e9
}

/// `CACurrentMediaTime`, which is `mach_absolute_time` in seconds.
///
/// Not Mach's, but the same clock read through a different framework, and a
/// guest that mixes the two must see one timeline.
unsafe extern "C" fn current_media_time() -> f64 {
    media_time()
}

exports::exports! {
    functions in crate::library::SYSTEM_KERNEL {
        "mach_absolute_time" => absolute_time,
        "mach_continuous_time" => continuous_time,
        "mach_timebase_info" => timebase_info,
        "mach_wait_until" => wait_until,

        "mach_error" => kern::mach_error,
        "mach_error_string" => kern::mach_error_string,

        "task_self_trap" | "mach_task_self" => task::mach_task_self,
        "mach_host_self" => task::mach_host_self,
        "mach_thread_self" => task::mach_thread_self,
        "task_info" => info::task_info,
        "host_page_size" => info::host_page_size,
        "host_statistics" => info::host_statistics,
        "host_statistics64" => info::host_statistics64,
        "host_processor_info" => info::host_processor_info,
        "host_info" => info::host_info,
        "host_get_clock_service" => clock::host_get_clock_service,
        "clock_get_time" => clock::clock_get_time,
        "clock_sleep" => clock::clock_sleep,
        "task_get_special_port" => task::task_get_special_port,

        // Other tasks, by way of the process server. Every flavour of task
        // port is the same port here; see `tasks::processor_set_tasks_with_flavor`.
        "task_for_pid"
            | "task_name_for_pid"
            | "task_read_for_pid"
            | "task_inspect_for_pid" => tasks::task_for_pid,
        "pid_for_task" => tasks::pid_for_task,
        "host_processor_sets" => tasks::host_processor_sets,
        "processor_set_default" => tasks::processor_set_default,
        "host_processor_set_priv" => tasks::host_processor_set_priv,
        "processor_set_tasks" => tasks::processor_set_tasks,
        "processor_set_tasks_with_flavor" => tasks::processor_set_tasks_with_flavor,
        "task_threads" => tasks::task_threads,
        "thread_info" => tasks::thread_info,
        "thread_suspend" => thread::thread_suspend,
        "thread_resume" => thread::thread_resume,
        "thread_get_state" => thread::thread_get_state,
        "thread_get_register_pointer_values" => thread::thread_get_register_pointer_values,
        "thread_set_state" => thread::thread_set_state,
        "thread_abort" | "thread_abort_safely" => thread::thread_abort,
        "thread_switch" => thread::thread_switch,
        "thread_policy_set" => thread::thread_policy_set,
        "thread_policy_get" => thread::thread_policy_get,
        "mach_port_space_basic_info" => tasks::mach_port_space_basic_info,
        "task_policy_get" => tasks::task_policy_get,
        "task_policy_set" => tasks::task_policy_set,
        "task_create_identity_token" => tasks::task_create_identity_token,
        "task_suspend" => tasks::task_suspend,
        "task_resume" => tasks::task_resume,
        "task_set_special_port" => task::task_set_special_port,

        // The exception-port family. `task`, `host` and `thread` are the same
        // three calls with a different first argument, and nothing here
        // delivers from any of them, so one implementation answers all three.
        "task_set_exception_ports" => task::task_set_exception_ports,
        "thread_set_exception_ports" => task::thread_set_exception_ports,
        "host_set_exception_ports" => task::host_set_exception_ports,
        "task_get_exception_ports"
            | "host_get_exception_ports"
            | "thread_get_exception_ports" => task::task_get_exception_ports,
        "task_swap_exception_ports"
            | "host_swap_exception_ports"
            | "thread_swap_exception_ports" => task::task_swap_exception_ports,

        "mach_port_allocate" => space::mach_port_allocate,
        "mach_port_construct" => space::mach_port_construct,
        "mach_port_destruct" => space::mach_port_destruct,
        "mach_port_peek" => space::mach_port_peek,
        "mach_port_deallocate" => space::mach_port_deallocate,
        "mach_port_destroy" => space::mach_port_destroy,
        "mach_port_mod_refs" => space::mach_port_mod_refs,
        "mach_port_get_refs" => space::mach_port_get_refs,
        "mach_port_insert_right" => space::mach_port_insert_right,
        "mach_port_extract_right" => space::mach_port_extract_right,
        "mach_port_type" => space::mach_port_type,
        "mach_port_insert_member" => space::mach_port_insert_member,
        "mach_port_move_member" => space::mach_port_move_member,
        "mach_port_set_attributes" => space::mach_port_set_attributes,
        "mach_port_request_notification" => space::mach_port_request_notification,

        "vm_region_64" => vm::vm_region_64,
        "vm_region_recurse_64" | "mach_vm_region_recurse" => vm::vm_region_recurse_64,
        "vm_allocate" | "mach_vm_allocate" => vm::vm_allocate,
        "vm_deallocate" | "mach_vm_deallocate" => vm::vm_deallocate,
        "mach_vm_region" => vm::vm_region_64,
        "vm_read_overwrite" | "mach_vm_read_overwrite" => vm::vm_read_overwrite,
        "vm_read" | "mach_vm_read" => vm::vm_read,
        "vm_write" | "mach_vm_write" => vm::vm_write,
        "vm_protect" | "mach_vm_protect" => vm::vm_protect,
        "vm_map" | "vm_map_64" | "mach_vm_map" => vm::mach_vm_map,
        "vm_remap" | "mach_vm_remap" => vm::mach_vm_remap,
        "mach_make_memory_entry" | "mach_make_memory_entry_64" => entry::mach_make_memory_entry_64,
        "vm_purgable_control" | "mach_vm_purgable_control" => vm::vm_purgable_control,
        "vm_copy" | "mach_vm_copy" => vm::vm_copy,

        "voucher_mach_msg_set" => msg::voucher_mach_msg_set,
        "mach_msg" => msg::mach_msg,
        "mach_msg_send" => msg::mach_msg_send,
        "mach_msg_receive" => msg::mach_msg_receive,
        "mach_msg_overwrite" => msg::mach_msg_overwrite,
        "mach_msg_destroy" => msg::mach_msg_destroy,
        "mig_get_reply_port" => msg::mig_get_reply_port,
        "mig_put_reply_port" => msg::mig_put_reply_port,
        "mig_dealloc_reply_port" => msg::mig_dealloc_reply_port,

        "semaphore_create" => sync::semaphore_create,
        "semaphore_destroy" => sync::semaphore_destroy,
        "semaphore_signal" => sync::semaphore_signal,
        "semaphore_signal_all" => sync::semaphore_signal_all,
        "semaphore_signal_thread" => sync::semaphore_signal_thread,
        "semaphore_wait" => sync::semaphore_wait,
        "semaphore_timedwait" => sync::semaphore_timedwait,
    }
    functions {
        "CACurrentMediaTime" => current_media_time,
    }
    functions in crate::library::XPC {
        "bootstrap_strerror" => kern::bootstrap_strerror,

        "bootstrap_check_in" => bootstrap::bootstrap_check_in,
        "bootstrap_look_up" => bootstrap::bootstrap_look_up,
        "bootstrap_look_up2" => bootstrap::bootstrap_look_up2,
        "bootstrap_register" => bootstrap::bootstrap_register,
        "bootstrap_register2" => bootstrap::bootstrap_register2,
        "bootstrap_parent" => bootstrap::bootstrap_parent,
    }
    // Unlike a function, an unbound data import is not refused at the call - it
    // binds to zero and the guest's next instruction dereferences it, which is a
    // segfault at address zero with no symbol anywhere near it. These are the
    // reason this module has to exist at all rather than leaving the family
    // denied.
    data {
        "_mach_task_self_" => &raw const task::TASK_SELF_PORT as usize as u64,
        "_bootstrap_port" => &raw const bootstrap::BOOTSTRAP_PORT as usize as u64,
        "_NDR_record" => (&raw const task::NDR_RECORD).cast::<u8>() as usize as u64,
        "_vm_page_size" => vm_page_size(),
        // The kernel's page size, which on every host this runs on is the
        // page size a process sees.
        "_vm_kernel_page_size" => vm_page_size(),
        "_vm_page_mask" => vm_page_mask(),
        "_vm_page_shift" => vm_page_shift(),
    }
}

/// Where each page-size global lives, with the three filled before any is
/// handed out.
///
/// The loader binds the address and the guest reads the word through it, so the
/// value has to be there before the symbol is published rather than before it is
/// read. `publish_page_size` is idempotent, so asking three times is free.
fn vm_page_size() -> u64 {
    info::publish_page_size();
    &raw const info::VM_PAGE_SIZE as usize as u64
}

fn vm_page_mask() -> u64 {
    info::publish_page_size();
    &raw const info::VM_PAGE_MASK as usize as u64
}

fn vm_page_shift() -> u64 {
    info::publish_page_size();
    &raw const info::VM_PAGE_SHIFT as usize as u64
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wait_until_sleeps_to_an_absolute_deadline() {
        const WAIT: u64 = 20_000_000;
        // SAFETY: none of these touches memory.
        unsafe {
            assert_eq!(wait_until(0), kern::KERN_SUCCESS, "a past deadline");
            let deadline = absolute_time() + WAIT;
            assert_eq!(wait_until(deadline), kern::KERN_SUCCESS);
            assert!(absolute_time() >= deadline);
        }
    }

    #[test]
    fn the_clock_moves_forward_and_the_timebase_is_nanoseconds() {
        // SAFETY: neither takes an argument, and `timebase_info` is given a
        // real `mach_timebase_info_data_t`.
        unsafe {
            let first = absolute_time();
            let second = absolute_time();
            assert!(second >= first, "the monotonic clock went backwards");

            let mut info = TimebaseInfo { numer: 0, denom: 0 };
            assert_eq!(timebase_info(&mut info as *mut _ as *mut c_void), 0);
            assert_eq!((info.numer, info.denom), (1, 1));
            assert_eq!(timebase_info(std::ptr::null_mut()), 4);
        }
    }

    /// The host's frameworks, and a guest its libSystem answers, read the
    /// host's own Mach clocks, so these must be the same timelines.
    #[test]
    #[cfg(target_os = "macos")]
    fn mach_times_are_the_host_s_on_a_darwin_host() {
        unsafe extern "C" {
            fn mach_absolute_time() -> u64;
            fn mach_continuous_time() -> u64;
            fn mach_timebase_info(info: *mut TimebaseInfo) -> i32;
        }
        type Clock = unsafe extern "C" fn() -> u64;
        let mut host = TimebaseInfo { numer: 0, denom: 0 };
        // SAFETY: a real `mach_timebase_info_data_t`.
        assert_eq!(unsafe { mach_timebase_info(&mut host) }, 0);
        let nanos = |ticks: u64| {
            (u128::from(ticks) * u128::from(host.numer) / u128::from(host.denom)) as u64
        };
        for (name, host_clock, ours) in [
            (
                "absolute",
                mach_absolute_time as Clock,
                absolute_time as Clock,
            ),
            ("continuous", mach_continuous_time, continuous_time),
        ] {
            // SAFETY: none of these takes an argument.
            let (before, read, after) =
                unsafe { (nanos(host_clock()), ours(), nanos(host_clock())) };
            assert!(
                before <= read && read <= after,
                "{name}: {before} <= {read} <= {after}"
            );
        }
        let before = nanos(unsafe { mach_absolute_time() }) as f64 / 1e9;
        let media = media_time();
        let after = nanos(unsafe { mach_absolute_time() }) as f64 / 1e9;
        assert!(
            before <= media && media <= after,
            "{before} <= {media} <= {after}"
        );
    }
}
