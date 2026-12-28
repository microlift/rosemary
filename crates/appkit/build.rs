fn main() {
    println!("cargo::rerun-if-changed=build.rs");
    if std::env::var("CARGO_CFG_TARGET_ENV").as_deref() == Ok("msvc") {
        // As in the `rosemary` crate's: this one compares methods by address.
        println!("cargo::rustc-link-arg=/OPT:NOICF");
    }
}
