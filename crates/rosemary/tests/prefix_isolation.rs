//! What a guest under a prefix shares with the host and with other prefixes.
#![cfg(target_os = "macos")]

mod common;

use std::path::{Path, PathBuf};

struct Prefix(PathBuf);

impl Prefix {
    fn new(name: &str) -> Prefix {
        let directory =
            std::env::temp_dir().join(format!("rosemary-{name}-{}", std::process::id()));
        prefix::layout::create(&directory).unwrap();
        Prefix(directory)
    }
}

impl Drop for Prefix {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Run `guest` under `prefix`; its exit status, with its output for a failure.
fn run(prefix: &Path, guest: &str, action: &str) -> (Option<i32>, String) {
    let output = common::driver_command()
        .env("ROSEMARY_PREFIX", prefix)
        .env("ROSEMARY_PREFIX_HOME", "prefix")
        .env("ROSEMARY_OBJC", "builtin")
        .env("ROSEMARY_LIBC", "builtin")
        .env("ROSEMARY_SERVER", "off")
        .args(["run", "--emulated", guest, action])
        .output()
        .unwrap();
    let said = [output.stdout, output.stderr].concat();
    (output.status.code(), String::from_utf8_lossy(&said).into())
}

const NAMES: &str = r#"
#include <fcntl.h>
#include <semaphore.h>
#include <string.h>
#include <sys/mman.h>
#include <sys/sem.h>

int main(int argc, char **argv) {
    const char *name = "/rosemary-isolation";
    const key_t key = 0x52534d59;
    if (strcmp(argv[1], "make") == 0) {
        if (sem_open(name, O_CREAT, 0600, 1) == SEM_FAILED) return 1;
        if (shm_open(name, O_CREAT | O_RDWR, 0600) < 0) return 2;
        return semget(key, 1, IPC_CREAT | 0600) < 0 ? 3 : 0;
    }
    if (strcmp(argv[1], "remove") == 0) {
        int set = semget(key, 1, 0600);
        return sem_unlink(name) | shm_unlink(name) | semctl(set, 0, IPC_RMID);
    }
    // A bit for each object found.
    return (sem_open(name, 0) != SEM_FAILED) | (shm_open(name, O_RDWR) >= 0) << 1
        | (semget(key, 1, 0600) >= 0) << 2;
}
"#;

#[test]
fn ipc_names_are_shared_within_a_prefix_only() {
    let Some(guest) = common::build_x86_64("ipc_names", NAMES, &[]) else {
        skip!("cannot build x86_64 fixtures");
    };
    let (one, two) = (Prefix::new("ipc-one"), Prefix::new("ipc-two"));
    let made = run(&one.0, &guest, "make");
    let (same, other) = (run(&one.0, &guest, "look"), run(&two.0, &guest, "look"));
    let removed = run(&one.0, &guest, "remove");
    assert_eq!(made.0, Some(0), "{}", made.1);
    assert_eq!(same.0, Some(0b111), "{}", same.1);
    assert_eq!(other.0, Some(0), "{}", other.1);
    assert_eq!(removed.0, Some(0), "{}", removed.1);
}
