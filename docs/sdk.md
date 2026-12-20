# The Rosemary SDK

The headers and link stubs a Darwin program is compiled against, with no Apple
SDK involved. It is [MiniDarwin](https://github.com/microlift/minidarwin)'s SDK,
which describes the base system Rosemary ships, with what Rosemary supplies at
run time laid over it by the `sdk` tool (`crates/sdk`):

```sh
nix build .#rosemary-sdk-aarch64-darwin   # or rosemary-sdk-x86_64-darwin
```

Each architecture has its own, laid over MiniDarwin's SDK for it.

Rosemary's own macOS build is compiled against it, so the SDK is exercised on
every release.

## What the tool adds

MiniDarwin's SDK describes only what MiniDarwin builds. Its libSystem
re-exports eleven libraries; macOS's re-exports more, and Rosemary answers for
the rest at run time. The tool adds three kinds of file:

- **Generated libraries**, from the declarations the frameworks' own crates make
  with `exports::c_types!`, `c_functions!` and the rest. Each gets headers and a
  stub listing every symbol its crate exports: CoreFoundation as a framework,
  CommonCrypto as a libSystem member (headers in `usr/include/CommonCrypto`).
  A declaration the crate does not export is refused.
- **Stub-only libraries** (`crates/sdk/src/stubs.rs`): libSystem members such as
  `libsystem_m` and `libdyld`, and host frameworks Rosemary's macOS build links,
  such as Hypervisor.framework. Nothing here declares their API, so they have no
  headers, and each list holds only the symbols known to be needed.
- **libSystem's stub**, rewritten to re-export every member the tool adds.

A linker looks up a re-exported library by its file name in the library search
path before its install name, so a base stub such as MiniDarwin's
`usr/lib/libcopyfile.tbd` (`/usr/lib/libcopyfile.dylib`, which macOS does not
have) would stand in for libSystem's `libcopyfile`. The tool removes the ones it
knows of (`sdk::SUPERSEDED`) and refuses to run if another appears. It also
refuses to overwrite any file the base already has: once MiniDarwin ships one,
the copy here should be removed.

## Building Rosemary for macOS

On a Linux host:

```sh
nix build .#rosemary-aarch64-darwin           # Apple silicon: bin/rosemary, bin/rosemary-hv
nix build .#rosemary-x86_64-darwin            # Intel: bin/rosemary
nix build .#rosemary-aarch64-darwin-archive   # a release archive (x86_64 likewise)
```

This cross-compiles with clang and `ld64.lld` against the SDK for that
architecture. `rosemary-hv` drives Hypervisor.framework's arm64 API, so only
the Apple silicon build has it. The build fails unless every binary is of its
architecture, validly signed, and links nothing outside `/usr/lib` and
`/System/Library`. They are signed ad hoc with `rcodesign`, after the build has
rewritten their store paths; `rosemary-hv` carries the hypervisor entitlement.
The `macos` workflow runs the same builds on a Linux runner.

The SDK is built from the workspace, so a change to any crate rebuilds it, and
with it the macOS build's third-party dependencies, which compile against it.

## When a link fails

`ld64.lld: error: undefined symbol: _foo` means no stub lists `_foo`. Find the
library that exports it on macOS, for example by looking for it in the
library's `.tbd` in an Xcode or Command Line Tools SDK, and add it to that
library's list in `stubs.rs`, or add the library. A symbol Rosemary implements
and attributes to a library (`darwin::library_of`) is checked against the stub
that lists it by `crates/sdk/tests/stubs.rs`.

A framework or library Rosemary implements with declarations should instead
become a generated library: declare its API in its crate and add it to
`sdk::libraries()`.

## Updating MiniDarwin

`nix/minidarwin-sdk.nix` pins the SDK from the same MiniDarwin release as the
rootfs specs in `crates/prefix/src/specs`, and refuses to evaluate once the
rootfs pin moves. Update its `release` and `sha256` (the artifact hash in that
release's `minidarwin-sdk-<arch>-rN.spec.yaml`, one per architecture)
together with the specs.
