use std::process::Command;

#[test]
fn every_commoncrypto_declaration_is_exported() {
    if let Err(error) = sdk::commoncrypto().files() {
        panic!("{error}");
    }
}

#[test]
fn commoncrypto_is_a_libsystem_member() {
    let files = sdk::commoncrypto().files().unwrap();
    let stub = &files[std::path::Path::new("usr/lib/system/libcommonCrypto.tbd")];
    assert!(stub.contains("umbrella: System"));
    assert!(stub.contains("'_CCRandomGenerateBytes'"));
    assert!(sdk::libsystem_members().contains("/usr/lib/system/libcommonCrypto.dylib"));
}

/// Needs a clang that targets Darwin. Without one this test checks nothing,
/// and says so.
#[test]
fn commoncrypto_headers_compile_for_both_architectures() {
    if Command::new("clang").arg("--version").output().is_err() {
        eprintln!("skipped: no clang on PATH");
        return;
    }
    let root = std::env::temp_dir().join(format!("rosemary-sdk-cc-{}", std::process::id()));
    for (path, text) in sdk::commoncrypto().files().unwrap() {
        let path = root.join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }
    let source = root.join("use.c");
    std::fs::write(
        &source,
        "#include <CommonCrypto/CommonCrypto.h>\n\
         int fill(unsigned char *bytes) { return CCRandomGenerateBytes(bytes, 16) == kCCSuccess; }\n",
    )
    .unwrap();

    for arch in ["x86_64", "arm64"] {
        let output = Command::new("clang")
            .args(["-target", &format!("{arch}-apple-macos26.0"), "-isysroot"])
            .arg(&root)
            .args(["-fsyntax-only", "-Wall", "-Wextra", "-Werror", "-std=c99"])
            .arg(&source)
            .output()
            .unwrap();
        assert!(
            output.status.success(),
            "{arch}: {}",
            String::from_utf8_lossy(&output.stderr)
        );
    }
    std::fs::remove_dir_all(root).unwrap();
}
