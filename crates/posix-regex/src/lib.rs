#![cfg_attr(all(feature = "bench", test), feature(test))]
#![cfg_attr(feature = "no_std", no_std)]

extern crate alloc;

#[cfg(all(feature = "bench", test))]
extern crate test;

pub mod compile;
pub mod ctype;
pub mod immut_vec;
pub mod matcher;
pub mod tree;

#[cfg(all(feature = "bench", test))]
mod bench;

pub use compile::PosixRegexBuilder;
pub use matcher::PosixRegex;
