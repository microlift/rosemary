//! `sdk <directory>`: lay the generated libraries and stubs over the base SDK
//! in `<directory>`, and have its libSystem re-export the members they add.

use std::collections::BTreeMap;
use std::io::ErrorKind;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

fn main() -> ExitCode {
    let Some(root) = std::env::args_os().nth(1).map(PathBuf::from) else {
        eprintln!("usage: sdk <base SDK directory>");
        return ExitCode::FAILURE;
    };
    match write(&root) {
        Ok(()) => ExitCode::SUCCESS,
        Err(error) => {
            eprintln!("sdk: {error}");
            ExitCode::FAILURE
        }
    }
}

fn write(root: &Path) -> Result<(), Box<dyn std::error::Error>> {
    let libsystem_path = root.join(sdk::LIBSYSTEM_STUB);
    let libsystem = std::fs::read_to_string(&libsystem_path).map_err(|error| {
        format!(
            "{}: {error}; the directory must hold a base SDK",
            libsystem_path.display()
        )
    })?;
    let members = sdk::libsystem_members();
    let libsystem = sdk::reexport(&libsystem, &members)?;

    let mut files = BTreeMap::new();
    for library in sdk::libraries() {
        files.extend(library.files()?);
    }
    for stub in sdk::stubs::STUBS {
        files.insert(PathBuf::from(stub.path), stub.render());
    }

    for path in sdk::SUPERSEDED {
        match std::fs::remove_file(root.join(path)) {
            Err(error) if error.kind() == ErrorKind::NotFound => {}
            result => result?,
        }
    }
    let exists = |path: &Path| root.join(path).symlink_metadata().is_ok();
    if let Some(shadow) = members
        .iter()
        .filter_map(|m| sdk::shadow_of(m))
        .find(|p| exists(p))
    {
        return Err(format!(
            "the base SDK's {} would stand in for a libSystem member of that name",
            shadow.display()
        )
        .into());
    }
    // A base that has grown its own copy should be the one used, which takes
    // removing it here.
    if let Some(path) = files.keys().find(|path| exists(path)) {
        return Err(format!("the base SDK already has {}", path.display()).into());
    }

    for (path, text) in files {
        let path = root.join(path);
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::write(path, text)?;
    }
    std::fs::write(libsystem_path, libsystem)?;
    Ok(())
}
