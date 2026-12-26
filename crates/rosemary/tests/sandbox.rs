//! A guest's own Seatbelt profile, under a prefix.
#![cfg(target_os = "macos")]

mod common;

use std::path::PathBuf;

struct Prefix(PathBuf);

impl Prefix {
    fn new(name: &str) -> Prefix {
        let directory =
            std::env::temp_dir().join(format!("rosemary-{name}-{}", std::process::id()));
        prefix::layout::create(&directory).unwrap();
        Prefix(directory)
    }

    /// Run `guest`, which exits with the line of the first check that fails.
    fn run(&self, guest: &str) -> (Option<i32>, String) {
        let output = common::driver_command()
            .env("ROSEMARY_PREFIX", &self.0)
            .env("ROSEMARY_PREFIX_HOME", "prefix")
            .env("ROSEMARY_OBJC", "builtin")
            .env("ROSEMARY_LIBC", "builtin")
            .args(["run", "--emulated", guest])
            .output()
            .unwrap();
        let said = [output.stdout, output.stderr].concat();
        (output.status.code(), String::from_utf8_lossy(&said).into())
    }
}

impl Drop for Prefix {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

const COMMON: &str = r#"
#include <errno.h>
#include <fcntl.h>
#include <servers/bootstrap.h>
#include <spawn.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/stat.h>
#include <sys/wait.h>
#include <unistd.h>

int sandbox_init(const char *, uint64_t, char **);
int sandbox_init_with_parameters(const char *, uint64_t, const char *const[], char **);
int sandbox_check(pid_t, const char *, int, ...);
extern char **environ;

#define CHECK(test) do { if (!(test)) { fprintf(stderr, "failed: %s (%d)\n", #test, errno); return 1; } } while (0)

static int opens(const char *path, int flags) {
    int fd = open(path, flags, 0600);
    if (fd < 0) return errno;
    close(fd);
    return 0;
}
"#;

fn check(name: &str, body: &str) {
    let Some(guest) = common::build_x86_64(name, &format!("{COMMON}{body}"), &[]) else {
        skip!("cannot build x86_64 fixtures");
    };
    let (status, said) = Prefix::new(name).run(&guest);
    assert_eq!(status, Some(0), "{said}");
}

#[test]
fn file_rules_name_the_guests_files() {
    check(
        "sandbox_files",
        r##"
int main(void) {
    CHECK(mkdir("/private/tmp/open", 0700) == 0);
    CHECK(opens("/private/tmp/open/file", O_CREAT | O_RDWR) == 0);
    CHECK(opens("/private/tmp/closed", O_CREAT | O_RDWR) == 0);
    const char *profile = "(version 1) (deny default)"
        "(allow file-read* file-write* (subpath (param \"OPEN\")))"
        "(allow file-read* (regex #\"^/private/tmp/[a-z]+[.]txt$\"))";
    const char *parameters[] = {"OPEN", "/private/tmp/open", NULL};
    CHECK(opens("/private/tmp/some.txt", O_CREAT | O_RDWR) == 0);
    CHECK(sandbox_check(getpid(), NULL, 0) == 0);
    CHECK(sandbox_init_with_parameters(profile, 0, parameters, NULL) == 0);
    CHECK(sandbox_check(getpid(), NULL, 0) == 1);
    CHECK(opens("/private/tmp/open/file", O_RDWR) == 0);
    CHECK(opens("/private/tmp/open/new", O_CREAT | O_RDWR) == 0);
    CHECK(opens("/private/tmp/some.txt", O_RDONLY) == 0);
    CHECK(opens("/private/tmp/some.txt", O_RDWR) == EPERM);
    CHECK(opens("/private/tmp/closed", O_RDONLY) == EPERM);
    CHECK(opens("/Volumes/Host/private/etc/hosts", O_RDONLY) == EPERM);
    CHECK(sandbox_check(getpid(), "file-read-data", 1, "/private/tmp/open/file") == 0);
    CHECK(sandbox_check(getpid(), "file-read-data", 1, "/private/tmp/closed") == 1);
    return 0;
}
"##,
    );
}

#[test]
fn service_rules_name_the_guests_services() {
    check(
        "sandbox_services",
        r#"
int main(void) {
    mach_port_t port, found;
    CHECK(bootstrap_check_in(bootstrap_port, "org.rosemary.open", &port) == 0);
    CHECK(bootstrap_check_in(bootstrap_port, "org.rosemary.closed", &port) == 0);
    const char *profile = "(version 1) (deny default)"
        "(allow mach-lookup (global-name \"org.rosemary.open\"))";
    CHECK(sandbox_init_with_parameters(profile, 0, NULL, NULL) == 0);
    CHECK(bootstrap_look_up(bootstrap_port, "org.rosemary.open", &found) == 0);
    CHECK(bootstrap_look_up(bootstrap_port, "org.rosemary.closed", &found) == BOOTSTRAP_NOT_PRIVILEGED);
    CHECK(bootstrap_check_in(bootstrap_port, "org.rosemary.new", &port) == BOOTSTRAP_NOT_PRIVILEGED);
    return 0;
}
"#,
    );
}

#[test]
fn a_started_program_is_confined_too() {
    check(
        "sandbox_spawn",
        r#"
static int starts(const char *path) {
    char *arguments[] = {(char *)path, "child", NULL};
    pid_t child;
    int status = 0, error = posix_spawn(&child, path, NULL, NULL, arguments, environ);
    if (error) return error;
    waitpid(child, &status, 0);
    return WIFEXITED(status) && WEXITSTATUS(status) == 0 ? 0 : -1;
}

static int copies(const char *from, const char *to) {
    static char buffer[1 << 20];
    int in = open(from, O_RDONLY), out = open(to, O_CREAT | O_WRONLY, 0700);
    ssize_t size;
    while ((size = read(in, buffer, sizeof buffer)) > 0)
        if (write(out, buffer, size) != size) return -1;
    return (int)size | close(in) | close(out);
}

int main(int argc, char **argv) {
    if (argc > 1) {
        CHECK(sandbox_check(getpid(), NULL, 0) == 1);
        CHECK(opens("/private/tmp/closed", O_RDONLY) == EPERM);
        return 0;
    }
    char self[1024], other[] = "/private/tmp/other";
    CHECK(realpath(argv[0], self) != NULL);
    CHECK(opens("/private/tmp/closed", O_CREAT | O_RDWR) == 0);
    CHECK(copies(self, other) == 0);
    const char *profile = "(version 1) (deny default) (allow process-fork)"
        "(allow file-read* process-exec (literal (param \"SELF\")))";
    const char *parameters[] = {"SELF", self, NULL};
    CHECK(sandbox_init_with_parameters(profile, 0, parameters, NULL) == 0);
    CHECK(starts(self) == 0);
    CHECK(starts(other) == EPERM);
    return 0;
}
"#,
    );
}

#[test]
fn a_profile_that_does_not_compile_leaves_the_guest_unconfined() {
    check(
        "sandbox_errors",
        r#"
int main(void) {
    char *error = NULL;
    CHECK(sandbox_init("(version 1) (allow no-such-operation)", 0, &error) == -1);
    CHECK(error != NULL && strstr(error, "no-such-operation") != NULL);
    CHECK(sandbox_check(getpid(), NULL, 0) == 0);
    return 0;
}
"#,
    );
}
