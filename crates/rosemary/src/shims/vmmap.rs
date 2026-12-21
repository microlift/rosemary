use static_init::dynamic;

/// Whether `ROSEMARY_TRACE_VM` asked for the guest's use of memory to be reported:
///
/// Read once and cached, because some of its callers sit on the path taken for
/// every generated region and a `getenv` each time would be a cost paid by runs
/// that never look at the output.
#[inline(always)]
pub fn tracing() -> bool {
    #[dynamic]
    static ON: bool = std::env::var_os("ROSEMARY_TRACE_VM").is_some();
    *ON
}
