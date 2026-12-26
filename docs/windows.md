# Rosemary on Windows

Rosemary builds for x86-64 Windows as `x86_64-pc-windows-msvc`. So far it has only been run under Wine (CrossOver's,
on an Apple silicon Mac); a real Windows installation is untested. Expect it to be behind the Linux port.

## Building

From macOS or Linux, [`cargo-xwin`](https://github.com/rust-cross/cargo-xwin) supplies Microsoft's headers and
import libraries:

```sh
rustup target add x86_64-pc-windows-msvc
cargo xwin build --target x86_64-pc-windows-msvc --release
```

The result is `target/x86_64-pc-windows-msvc/release/rosemary.exe`. These libraries are looked for at run time, beside
the executable and then on `PATH`:

| Library | Needed for |
| --- | --- |
| `SDL3.dll` (3.4.0 or newer) | Windows, input and sound. Command-line programs run without it. |
| `vulkan-1.dll` | Metal. Comes with the graphics driver, and with Wine. |
| `libcurl.dll` | Guests that import libcurl. |

## Running

```sh
rosemary.exe run C:\path\to\App.app
```

Under CrossOver on macOS, name a bottle of its own with `WINEPREFIX`:

```sh
WINEPREFIX=~/rosemary-bottle /Applications/CrossOver.app/Contents/SharedSupport/CrossOver/bin/wineloader \
    target/x86_64-pc-windows-msvc/release/rosemary.exe run /path/to/App.app
```

The default prefix is `.local\share\rosemary\prefixes\default` in the user's profile (`HOME` overrides
`USERPROFILE`), and caches are in `.cache\rosemary` there. The rest of [usage.md](usage.md) applies.

A guest sees each drive as a directory of `/Volumes/Host`: `C:\Games` is `/Volumes/Host/C/Games`.

## How it works

* `crates/posix` is the workspace's `libc`. On Unix it is the `libc` crate; on Windows it implements the same names
  over Win32, with Linux's x86-64 values and structure layouts, so the paths that translate Darwin to Linux are used
  unchanged. `libc::os` stands in for the parts of `std` that exist only on Unix. Use its `fs` functions, not
  `std::fs`, where a guest sees the path or the error.
* Guests are always emulated. Their calling convention is System V's and the host's is not, so there is no native
  backend, and host functions are entered through trampolines or marshalling.
* A signal for another thread is delivered by suspending that thread and moving it onto the handler. One that is in
  a system call is left until it returns.
* The executable is linked with `/OPT:NOICF`. Folding identical functions gives different methods one address, and
  the Objective-C runtime then takes an override for the default.

## Limitations

Processes:

* There is no `fork`. `posix_spawn` and `execve` work, so a shell runs builtins and `exec`, but not other programs,
  pipelines or subshells. MiniDarwin's `launchd` forks for each job, so a prefix does not start it.
* `execve` starts a new process, and the old one waits for it.
* Another process can be terminated but not sent a signal its handler would see.
* There are no process groups, sessions, pseudo-terminals, FIFOs or System V semaphores, and `ITIMER_REAL` is the
  only interval timer.
* Descriptors and Mach messages cannot be sent to another process.
* Priorities can only be lowered, to one of a few levels, and only the caller's own.
* A cancelled thread stops only at `pthread_testcancel`, not in the calls POSIX makes cancellation points. A stack given for a new thread is ignored.

Files:

* Only the owner's write permission is kept of a file's mode. There are no extended attributes, so an owner given
  with `chown` in a prefix is not remembered.
* `MAP_FIXED` over a shared mapping unmaps it first. If another thread takes the address in between, it fails with
  `ENOMEM`.
* A file that is mapped cannot be replaced or removed.
* A process's standard output opened for appending cannot be made to stop, or be used to truncate the file.
* A lock from `fcntl` belongs to its descriptor: two of one process conflict, and closing one leaves the other's.
* `\` separates paths and cannot be part of a name.
* Making a symbolic link needs Developer Mode or the privilege for it on Windows itself.
* `kqueue` watches files by looking every 50 ms. Under Wine only a file's first rename is reported.

Memory:

* Windows promises memory for all that is mapped writable. What it refuses is committed as it is touched, so a guest
  can map more than there is, but such pages cannot be a thread's stack.

Other:

* `TZ` is read in its POSIX form (`EST5EDT,M3.2.0,M11.1.0`). A name such as `Europe/Paris` is taken for UTC. Without
  `TZ` the zone is Windows' own.
* Only the `C` and `C.UTF-8` locales exist.
* OpenGL drawn before its window is first shown is lost.
* The host's Steam client cannot be reached.

Under Wine:

* A pipe on standard error stays open until the prefix's server exits, about five seconds after its last guest, since
  Wine leaves every process it starts the Unix descriptor. Standard output is not affected.
* On macOS, OpenGL is limited to the 2.1 compatibility context Wine offers.

## Testing

```sh
cargo xwin test --release --target x86_64-pc-windows-msvc --workspace --no-run
```

builds the tests, and each executable is then run on Windows or under Wine from its crate's directory. Fixtures are
Mach-O, so tests that compile them need a `cc` on `PATH` that targets macOS, and skip or fail without one.
Tests of what Windows lacks are ignored there, each with its reason.
