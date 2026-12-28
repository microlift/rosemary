//! What this runtime needs of the host inside a guest's sandbox.
//!
//! A guest's profile says nothing about the runtime under it: where its server
//! listens, or that a Mach port is a socket. These rules come after the
//! guest's. They open only what the runtime uses, and stand in for the
//! resources that a Mac's kernel guards and that are files here.

use std::path::{Path, PathBuf};

use super::names::Filter;

/// The operations on a file that read it, each by its own name: the kernel
/// asks a rule for one of these before any for the group it is in.
const READ: &str = "file-read-data file-read-metadata file-read-xattr file-test-existence";
/// Those that see only that it is there and what it is.
const LOOK: &str = "file-read-metadata file-test-existence";
/// Those that change it.
const WRITE: &str = "file-write-create file-write-data file-write-unlink file-write-flags \
    file-write-mode file-write-owner file-write-setugid file-write-times file-write-xattr \
    file-write-acl file-clone file-link";
/// Those that take a socket in the file system.
const SOCKET: &str = "network-bind network-outbound";

/// The host's own code, which its loader maps for the runtime.
const HOST_CODE: [&str; 6] = [
    "/usr/lib",
    "/System/Library",
    "/System/iOSSupport/System/Library",
    "/System/Cryptexes",
    "/System/Volumes/Preboot/Cryptexes",
    "/Library/Apple",
];
/// Where the host's package managers put libraries, for those that are loaded
/// when first needed, as the Vulkan driver is with the files that describe it.
const PACKAGES: [&str; 2] = ["/opt/homebrew", "/usr/local"];
const PACKAGE_CODE: [&str; 5] = ["lib", "opt", "Cellar", "etc/vulkan", "share/vulkan"];
/// The guest's own system libraries. A Mac has them mapped into every process,
/// so no profile has to allow them.
const GUEST_CODE: [&str; 2] = ["/usr/lib", "/System/Library"];
/// The host's time zones, which the C library reads local time from.
const HOST_TIME_ZONES: [&str; 2] = ["/private/var/db/timezone", "/usr/share/zoneinfo"];
/// The host's fonts, which text is drawn with.
const HOST_FONTS: &str = "/Library/Fonts";

/// What the runtime and the host's libraries ask the kernel about the machine as
/// they start, or to answer a Mach call, which no profile is asked about. The
/// page size is one: without it there are no threads.
///
/// FIXME (ACCURACY): the guest can read these too, whatever its own rules say.
const SYSCTLS: [&str; 10] = [
    "hw.activecpu",
    "hw.logicalcpu",
    "hw.memsize",
    "hw.ncpu",
    "hw.pagesize",
    "hw.pagesize_compat",
    "hw.physicalcpu",
    "kern.iossupportversion",
    "kern.osproductversion",
    "machdep.cpu.brand_string",
];
/// Before the names of the processor's optional features.
const FEATURES: &str = "hw.optional.";

/// Paths of the host that the runtime's rules name.
pub struct Runtime {
    /// The directory of everything Rosemary's processes share.
    directory: PathBuf,
    /// Where services are registered by name.
    pub services: PathBuf,
    /// Where the guest's preferences are.
    pub preferences: PathBuf,
    /// The server's socket.
    server: PathBuf,
    /// The prefix, and what it keeps about itself.
    prefix: Option<(PathBuf, PathBuf)>,
    /// The guest's system libraries.
    guest_code: Vec<PathBuf>,
    /// The runtime's own libraries, from wherever the host has them.
    libraries: Vec<PathBuf>,
    /// This runtime, which every program that the guest starts is started with.
    executable: Option<PathBuf>,
    /// What earlier runs compiled.
    cache: PathBuf,
}

impl Runtime {
    pub fn current() -> Runtime {
        let canonical = |path: PathBuf| std::fs::canonicalize(&path).unwrap_or(path);
        let cache = match std::env::var_os("XDG_CACHE_HOME") {
            Some(cache) if !cache.is_empty() => PathBuf::from(cache),
            _ => PathBuf::from(prefix::ns::host_home_directory()).join(".cache"),
        };
        let runtime = canonical(server::location::runtime_directory());
        let domain = prefix::ns::current().map(|prefix| prefix.directory());
        let server = server::location::directory_for(domain);
        let server = server.file_name().unwrap_or_default();
        Runtime {
            services: runtime.join(server::location::SERVICES),
            server: server::location::socket_in(&runtime.join(server)),
            directory: runtime,
            preferences: canonical(prefix::ns::host_path(&format!(
                "{}/Library/Preferences",
                prefix::ns::home()
            ))),
            prefix: prefix::ns::current().map(|prefix| {
                (
                    canonical(prefix.directory().to_path_buf()),
                    canonical(prefix.control()),
                )
            }),
            guest_code: GUEST_CODE
                .map(|path| canonical(prefix::ns::host_path(path)))
                .to_vec(),
            libraries: starnix::sandbox::libraries(),
            executable: crate::exe::current().ok().map(canonical),
            cache: canonical(cache.join("rosemary")),
        }
    }

    /// The rules, as the prologue's `finalizing` runs them.
    pub fn rules(&self) -> Vec<u8> {
        let mut out = Rules(Vec::new());
        let everything = subpath(&self.directory);
        out.rule("deny", &[READ, WRITE, SOCKET], &everything);

        let read_all = "file-read-data file-read-metadata file-test-existence";
        let services = subpath(&self.services);
        out.follow("mach-lookup", &["mach*"], read_all, &services);
        let register = "file-write-create file-write-data file-write-unlink";
        out.follow("mach-register", &["mach*"], register, &services);
        let preferences = subpath(&self.preferences);
        let group = ["user-preference*"];
        out.follow("user-preference-read", &group, read_all, &preferences);
        let replace = "file-write-create file-write-data file-write-unlink";
        out.follow("user-preference-write", &group, replace, &preferences);
        let controls = subpath(&self.directory.join(server::location::CONTROL_PORTS));
        let group = ["mach-priv*", "mach*"];
        out.follow("mach-priv-task-port", &group, "network-outbound", &controls);

        // A port is a socket whose name only those it was handed to know, as
        // the directory cannot be listed.
        let ports = self.directory.join(server::location::PORTS);
        let bind = "file-write-create file-write-unlink";
        out.rule("allow", &[LOOK, bind, SOCKET], &within(&ports));
        out.rule("allow", &["network-outbound"], &literal(&self.server));
        out.0
            .extend(b"(host-allow system-socket (socket-domain AF_UNIX))");
        // They tell a process where the directory is, and who its user.
        for service in [
            "com.apple.bsd.dirhelper",
            "com.apple.system.opendirectoryd.libinfo",
        ] {
            let filter = Filter::Of("global-name", service.as_bytes().to_vec());
            out.rule("allow", &["mach-lookup"], &filter);
        }
        let mut machine: Vec<Filter> = SYSCTLS
            .iter()
            .map(|name| Filter::Of("sysctl-name", name.as_bytes().to_vec()))
            .collect();
        machine.push(Filter::Of(
            "sysctl-name-prefix",
            FEATURES.as_bytes().to_vec(),
        ));
        out.rule("allow", &["sysctl-read"], &Filter::Any(machine));
        for path in [&ports, &self.services, &self.server] {
            out.ancestors(path);
        }

        let host_code = HOST_CODE.iter().chain([&HOST_FONTS]).map(PathBuf::from);
        let packages = PACKAGES
            .iter()
            .flat_map(|root| PACKAGE_CODE.map(|directory| Path::new(root).join(directory)));
        for path in host_code.chain(packages).chain(self.guest_code.clone()) {
            out.rule("allow", &[READ, "file-map-executable"], &subpath(&path));
            out.ancestors(&path);
        }
        for path in HOST_TIME_ZONES.map(Path::new) {
            out.rule("allow", &[READ], &subpath(path));
            out.ancestors(path);
        }
        for library in &self.libraries {
            for path in [
                library.clone(),
                std::fs::canonicalize(library).unwrap_or_default(),
            ] {
                out.rule("allow", &[READ, "file-map-executable"], &literal(&path));
                out.ancestors(&path);
            }
        }
        if let Some((directory, control)) = &self.prefix {
            out.rule("allow", &[READ], &subpath(control));
            out.ancestors(directory);
        }
        if let Some(executable) = &self.executable {
            out.rule(
                "allow",
                &[READ, "file-map-executable"],
                &literal(executable),
            );
            out.ancestors(executable);
            // The runtime itself asks whether the guest may run the program
            // it is started for.
            let run = "process-exec*";
            out.0
                .extend(format!("(if (sbpl-operation-can-return? {run} 'allow) ").bytes());
            out.rule("allow", &[run], &literal(executable));
            out.0.push(b')');
            // The host's loader opens it as it starts a program.
            out.rule("allow", &["file-read-data"], &literal(Path::new("/")));
        }
        // Never written: what is compiled there runs outside the sandbox.
        out.rule("allow", &[READ], &subpath(&self.cache));
        out.ancestors(&self.cache);
        out.rule(
            "allow",
            &["ipc-posix-shm-read-data ipc-posix-shm-write-create \
               ipc-posix-shm-write-data ipc-posix-shm-write-unlink"],
            &Filter::Of(
                "ipc-posix-name-prefix",
                starnix::memory::OBJECT_PREFIX.as_bytes().to_vec(),
            ),
        );
        out.0
    }
}

/// Text of the host's profile language, in the names of the prologue.
struct Rules(Vec<u8>);

impl Rules {
    fn rule(&mut self, action: &str, operations: &[&str], filter: &Filter) {
        self.0
            .extend(format!("(host-{action} {} ", operations.join(" ")).bytes());
        filter.write(&mut self.0);
        self.0.push(b')');
    }

    /// Give `operations` on the files of `whole` the rules the guest has for
    /// `operation`, one of `groups`.
    fn follow(&mut self, operation: &str, groups: &[&str], operations: &str, whole: &Filter) {
        let groups: String = groups.iter().map(|group| format!(" \"{group}\"")).collect();
        self.0.extend(
            format!("(follow '(\"{operation}\"{groups} \"default\") (list {operations}) ").bytes(),
        );
        whole.write(&mut self.0);
        self.0.push(b')');
    }

    /// Let `path` and the directories on the way to it be looked at, also under
    /// the names that lead to them by a symlink.
    fn ancestors(&mut self, path: &Path) {
        let mut filters: Vec<Filter> = path.ancestors().map(literal).collect();
        if let Ok(rest) = path.strip_prefix("/private") {
            filters.extend(
                rest.components()
                    .next()
                    .map(|top| literal(&Path::new("/").join(top))),
            );
        }
        self.rule("allow", &[LOOK], &Filter::Any(filters));
    }
}

fn literal(path: &Path) -> Filter {
    Filter::path("literal", path)
}

fn subpath(path: &Path) -> Filter {
    Filter::path("subpath", path)
}

/// Everything in `directory`, and not the directory.
fn within(directory: &Path) -> Filter {
    Filter::path("prefix", &directory.join(""))
}
