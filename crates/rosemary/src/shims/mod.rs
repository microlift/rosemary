pub(crate) mod fill;
/// Not gated: `NSLog`'s two complications are a variadic tail and an `NSString`
/// format, and both are this runtime's problem on either host. What it reaches
/// for - CoreFoundation, and Foundation's own `NSLog` - it reaches by `dlsym`
/// and does without when there is none. See [`nslog::native`].
pub mod nslog;
pub(crate) mod openat;
pub mod runtime;
pub mod variadic;
pub mod vmmap;
