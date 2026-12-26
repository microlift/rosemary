#![allow(
    clippy::missing_safety_doc,
    clippy::not_unsafe_ptr_arg_deref,
    non_snake_case
)]

pub mod collator;
pub mod events;
pub mod files;
pub mod fixmath;
pub mod icons;
pub mod launch;
pub mod multiprocessing;
pub mod process;
pub mod resources;
pub mod textencoding;
pub mod uti;
pub mod uttype;

exports::group! {
    collator,
    events,
    files,
    fixmath,
    icons,
    launch,
    multiprocessing,
    process,
    resources,
    textencoding,
    uti,
}
