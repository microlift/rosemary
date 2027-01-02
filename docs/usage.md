# Rosemary CLI Reference

## Running applications

Pass an app bundle or a Mach-O executable to `run`:

```sh
rosemary /some/app.app
rosemary --emulated "/some/My App.app" [args...]
rosemary /some/app.app/Contents/MacOS/App [args...]
```

For a bundle, Rosemary reads `Contents/Info.plist` (XML or binary) and runs
the executable named by `CFBundleExecutable` in `Contents/MacOS`. An empty
or missing name falls back to `NSExecutable`, then the bundle's name without
`.app`. Arguments go to that executable, and the usual backend selection and
bundle resource lookup apply. Invalid bundles report an error.

Binaries and apps installed in the prefix take priority over host filesystem paths. Think of this as a sort of "overlay" - if `/Applications/MyApp.app` is present in your prefix, Rosemary prioritizes the prefix first. If not, it will search the host filesystem for that directory.

## Compiling ahead of time

The `emulated` backend keeps an on-disk cache of guest code compiled ahead of time
(see `docs/aot.md`). Cached code runs straight from the cache files' own pages, so it
takes no memory of the process's own, and a region is published only when the run
first reaches it. A run that finds an image of its program uncached, or that earlier
runs have since compiled much uncached code for, starts a build in the background, at
the lowest priority (in the background band on macOS), and does not wait for it.

On macOS, click the CPU icon in the menu bar to see the progress of all
background builds, including those started with `rosemary aot --detach`.
**Use Normal Priority for All** takes the current builds out of the background
band. **Stop All Builds** cancels them and keeps cache files already published.
The icon disappears when the last build exits. To prevent future automatic
builds, set `ROSEMARY_AOT_BACKGROUND=0`.

To build or rebuild the cache yourself, which also takes in the code earlier runs
had to compile on the fly:

```sh
rosemary aot /some/app.app
rosemary aot --deadline 300 --threads 4 /some/app.app/Contents/MacOS/App
```

What earlier runs executed and what start-up needs is compiled first, into a file of
its own that is usable as soon as it is written; everything else follows, compiled
cheaply (a run recompiles what it actually uses, as it does its own code).
`--deadline` stops starting work after that many seconds and writes what finished;
`--hot-only` compiles only that first part; `--only-missing` leaves images that
already have a cache file alone; `--refresh` builds images with no cache file and
rebuilds the first part of those whose runs have outgrown it, which is what a
background build does. A universal binary's x86-64 slice is compiled unless
`--emulated=arm64` asks for the other.

On a terminal, `rosemary aot` draws a live panel on standard error: each image's
progress (start-up regions in orange, the rest in blue), the entry points still
being discovered, what each compiler thread is lifting or compiling and how its
time is split, and an estimate of the time left. Its last frame stays as a
summary. `--no-progress` turns it off; it is never drawn when standard error is
not a terminal, under `--detach`, or with `TERM=dumb`, and `NO_COLOR` drops
its colours.

## Entering a shell

Rosemary ships a full MiniDarwin base system, including basic utilities like `bash` and `zsh`.

To enter a shell in the Rosemary prefix, first create one with `rosemary prefix create`, then simply run either:

```sh
rosemary /bin/bash
```

or

```sh
rosemary /bin/zsh
```

depending on your preference.

## The process server

On non-macOS, every guest is a host process of its own and none can see the
others by itself. A per-prefix **process server** tracks resources that `top`,
`ps` and `task_for_pid` read. It starts on demand and exits when idle. It can
also be run or stopped by hand:

```sh
rosemary server --foreground   # run this prefix's server in the terminal
rosemary server --stop         # ask this prefix's server to exit
```

## The virtual desktop

With `ROSEMARY_DESKTOP` set, the windows of every guest in a prefix are drawn
into one host window, the way a Mac's window server draws every program's. The
desktop is a process of its own, `rosemary desktop`, which the first guest to
make a window starts with that guest's `ROSEMARY_DESKTOP` size; later guests
join it whatever size they ask for. It exits a few seconds after the last guest
has gone. It can also be run by hand, keeping its diagnostics in the terminal:

```sh
ROSEMARY_DESKTOP=1600x900 rosemary desktop --foreground
```

## Environment variables


| Key | Default | Description |
| --- | ------- | ----------- |
| `ROSEMARY_OBJC` | `native` (macOS), `builtin` (other) | Set the Objective-C runtime implementation to use. On Linux, there is only `builtin`. On macOS, `native` uses the real Objective-C, and `builtin` uses the compatibility implementation which can only talk to cross platform reimplementations. `native` yields better compatibility and performance, so use it if you can. It is only recommended you use `builtin` if you are differentially testing, or working upon the compatibility layer from a real macOS system. Make sure that if you're on macOS you also set `ROSEMARY_BUNDLED=1`. |
| `ROSEMARY_BUNDLED` | `0` | (macOS only) - determines if Rosemary should re-execute from a virtual repackage of the application. Makes the real Objective-C runtime recognize plist registrations, unnecessary with `builtin` (and possibly problematic). |
| `ROSEMARY_GUI` | `0` | (macOS only) Turn on the built in GUI and its hotkeys. See the GUI section. `ROSEMARY_GUI_OPEN=1` also shows it from the first frame. |
| `ROSEMARY_FPS` | unset | (macOS only) Print the guest's frame rate every this many seconds. Unlike `ROSEMARY_PROFILE`, it never suspends a thread, so it also works under `rosemary-hv`. |
| `ROSEMARY_PROFILE_MAP` | unset | (emulated) Write which guest code each translation is to this path, for reading an external profiler's samples. On macOS, each `ROSEMARY_PROFILE` report writes it. Elsewhere, every guest process rewrites its own `<path>.<pid>` every 20 seconds; that slows the guest, so take timings without it. |
| `ROSEMARY_PROFILE_MAP_INSTRUCTIONS` | `0` | Also map each guest instruction in `ROSEMARY_PROFILE_MAP`. |
| `ROSEMARY_HV_16K_PAGES` | `0` | (`rosemary-hv`) Use a 16 KiB translation granule. The default is 4 KiB. |
| `ROSEMARY_HV_BACKTRACE` | unset | (`rosemary-hv`) Print the guest frame chain each time it makes the named BSD syscall or Mach trap. |
| `ROSEMARY_HV_GPU_MEMORY` | `0` | (`rosemary-hv`) Allow adoption of host GPU driver memory tagged `VM_MEMORY_IOACCELERATOR`. |
| `ROSEMARY_HV_PROBE` | unset | (`rosemary-hv`) Print guest registers and a backtrace when execution reaches any of the comma-separated shared-cache addresses. |
| `ROSEMARY_HV_SHARED_FILES` | `0` | (`rosemary-hv`) Allow writable `MAP_SHARED` mappings of regular files through host-backed shared memory. |
| `ROSEMARY_HV_STACKS` | unset | (`rosemary-hv`) After the specified number of seconds, print guest threads' pending syscalls and frame chains. |
| `ROSEMARY_HV_STATS` | unset | (`rosemary-hv`) Print hypervisor counters at the specified interval in seconds. |
| `ROSEMARY_HV_VCPUS` | host limit | (`rosemary-hv`) Cap the number of pooled vCPUs at this positive integer, up to the host limit. |
| `ROSEMARY_LIBC` | `native` (macOS), `builtin` (other) | Select the libc shim implementation for guest imports. Guest-aware default modules remain active in both modes. |
| `ROSEMARY_DEAD_FLAGS` | `0` | Enable Microlift's dead flag elimination pass. Improves performance in some applications, but not by a wide enough margin. **May have semantic accuracy bugs, use with extreme caution**. |
| `ROSEMARY_TSO` | `1` (non-x86 hosts), `0` (x86 hosts) | Fence guest memory accesses so an AArch64 host keeps x86's total store order. Without it, lock-free guest code that publishes data with plain stores (Mono's class setup, for one) can see another thread's writes out of order; Subnautica aborts in Mono on `ac->rank` while loading the world. Where the host can run a thread under total store order in hardware (Apple silicon on an Asahi Linux kernel with `PR_SET_MEM_MODEL`), every guest thread does so and no fences are emitted; otherwise Rosemary uses acquire loads and release stores, with a barrier instead for a misaligned access, a 16-byte store and the few loops where a barrier is cheaper. macOS offers no way to ask for the hardware mode outside Rosetta, except under the `rosemary-hv` hypervisor companion, whose `rosemary.hv.tso` sysctl Rosemary uses the same way (see `docs/design/hypervisor-companion.md`). `ROSEMARY_STATS` reports which memory model a run used. |
| `ROSEMARY_CPU_PROFILE` | `safe` | (emulated) `performance` selects `ROSEMARY_FP_ENVIRONMENT=afp` where supported and `ROSEMARY_UNSAFE_SKIP_FP_RESET=mxcsr,afp`. **Unsafe.** Guest floating-point modes can change host calculations. Each explicit setting overrides its profile default. Set `ROSEMARY_UNSAFE_SKIP_FP_RESET=""` to restore both resets. |
| `ROSEMARY_FP_ENVIRONMENT` | `native` (AArch64 hosts), `emulated` (other) | (emulated) Who provides `MXCSR` to guest SSE. `native` runs guest code with its rounding and flush modes in the host's `FPCR`, and collects its exception flags from `FPSR`. `afp` also uses FEAT_AFP, on a CPU that has it (Apple M4, for one), which gives the host x86's NaNs, denormal handling and `min`/`max`: scalar SSE gets faster and the last inaccuracies go away, but every call into a host library costs about 20 ns more, and exits from translated code cost more too. `emulated` applies the rounding mode to conversions only, and never flushes denormals or sets a flag. With resets enabled, host code keeps its own modes in all three. Expect a separate code cache for each. |
| `ROSEMARY_UNSAFE_SKIP_FP_RESET` | unset | **Unsafe.** (emulated, `native` or `afp` only) Leave guest floating-point modes in place when host code runs, to save resetting them. A comma-separated list of `mxcsr` (the rounding and flush modes and the exception flags, so a host `libm` rounds as the guest asked, but so does everything else on the thread) and `afp` (FEAT_AFP's modes, under which host scalar code computes different upper vector elements and NaNs). |
| `ROSEMARY_PROC_TRANSLATED` | `1` | (emulated) Tell an x86-64 guest it runs under Rosetta 2, as on an Apple silicon Mac: `sysctl.proc_translated` reads 1, and the commpage and the process's `P_TRANSLATED` flag say so too. Set to `0` to hide all three, as on an Intel Mac. A program that chooses what to download by architecture, such as Roblox's installer, otherwise fetches an arm64-only build, which an x86-64 host cannot run. |
| `ROSEMARY_CALL_RETURN` | `0` | Enable Microlift native call return support. Can improve performance in some applications - disabled by default as measurements were inconclusive and it is additional, complex code surface. |
| `ROSEMARY_SIDE_STACK` | `0` | (emulated, AArch64 hosts) Predict guest returns with the CPU's own return predictor: each guest call is a host `bl` that also records its return address on a per-thread side stack, and each return is a `ret`. Replaces `ROSEMARY_CALL_RETURN` and `ROSEMARY_HOST_FRAMES`. Needs pinned links and link cells. Faster where returns are hard to predict, but slower on many small or deeply nested calls, so it is off by default. With `ROSEMARY_STATS`, also counts how many returns matched, which changes the generated code: take timings without it, and expect a separate code cache. |
| `ROSEMARY_PINNED_REGS` | host-dependent | (emulated) Replace the entire set of guest registers carried across links. Use comma-separated GPR names, `flags` for lazy flags, and `xmm0` through `xmm15` for vectors. An arm64 guest's registers are `sp`, `x0` through `x30` and `v0` through `v31`. AArch64 defaults to all 16 GPRs and flags, plus all 16 XMM registers in vector mode (`fast` or `all` with NEON) unless host call frames are on. With the full XMM set in numerical order, scalar regions can leave vectors in the context across host calls. To disable XMM pinning alone, use `rsp,rdi,rax,rbp,rsi,rdx,rcx,rbx,r8,r9,r10,r11,r12,r13,r14,r15,flags`. Explicit XMM pinning requires vector mode. An invalid or oversized set disables pinned links. |
| `ROSEMARY_NO_LAZY_FLAGS` | `0` | (emulated, AArch64 hosts) Carry guest flags across links in the context instead of in three pinned registers holding the operation that last wrote them. Lazy flags are on whenever the host has registers left after pinning all sixteen integer registers. `ROSEMARY_PINNED_REGS` also accepts `flags` to pin them explicitly. |
| `ROSEMARY_NO_FAULT_STATES` | `0` | (emulated) Stop recording where the guest's registers are at each instruction that can fault. Without the record, a `SIGSEGV` or `SIGBUS` in translated code never reaches the guest's own handler, which runtimes such as Mono and the JVM rely on to raise null-reference exceptions. Expect a separate code cache. |
| `ROSEMARY_TRACE_GUEST_FAULTS` | `0` | (emulated) Print each memory fault in translated code that is delivered to the guest's handler, with how many registers could not be located. |
| `ROSEMARY_DIRECT_ENTRIES` | `1` | (emulated) Compile each region as one function per entry, so a link runs only the code its address reaches instead of loading what every entry needs. Needs pinned links, and has no effect with host call frames. Faster on call-heavy code, at the cost of more lifting and compiling, so only the final tier does it. `0` compiles each region as one function. |
| `ROSEMARY_DIRECT_ENTRIES_SHARED` | `16` (x86-64 guests), `64` (arm64 guests) | (emulated) The most instructions an entry's function may copy from code it shares with the region's other entries. Past that it continues in one function the entries share. |
| `ROSEMARY_NO_JIT_TIERS` | `0` | (emulated) Compile every region at its final optimisation level from the start. By default a region is first compiled cheaply (Cranelift's `opt_level=none` and single-pass register allocation, about twice as fast to compile and half as fast to run), and worker threads recompile it at the final level and swap the new code in. Start-up is mostly compiling code that runs a handful of times, so tiering roughly halves it, and the code still running after start-up ends up as fast as before. The code entered most often is recompiled first. A thread switches to the new code the next time it enters a region that was replaced, and a long loop inside one leaves it at the head of the loop. |
| `ROSEMARY_LIFT_AHEAD` | `1` | (emulated) How many static hops ahead of the code a guest is running worker threads compile regions: the constant branch and call targets of each region translated, then theirs, and so on. Lets a thread running cold code find its next region compiled instead of compiling one region after another itself. In code the guest wrote, such as a .NET JIT's, only targets one hop from code that ran are compiled ahead, together with the return addresses of the calls each such region ends at. `0` turns it off. Initializers are compiled ahead in the order they run, whatever this says. |
| `ROSEMARY_LINK_ROWS` | `65536` | Rows in each guest thread's block-link table, rounded up to a power of two (at least 256). A row lets translated code continue straight into the next region instead of exiting to the run loop, so a working set larger than the table shows up as `window miss(es)` and `indirect call` / `ret out of region` exits under `ROSEMARY_STATS`. 32 bytes a row, committed only where rows are written. |
| `ROSEMARY_LINK_WAYS` | `4` | How many rows of the block-link table one guest address may occupy: `1`, `2` or `4`. Fewer ways let hot addresses that share a row evict each other on every transfer, which Mono's densely packed JIT code does as soon as ASLR overlaps it with another image modulo the table's span. Measure with `tools/unitybench`. |
| `ROSEMARY_STRICT_IMPORTS` | `0` | Refuse to run a program that has unbound imports, rather than announcing them on stderr and running anyway. Unbound imports are always announced; this only decides whether they are fatal. |
| `ROSEMARY_DISABLE_SANDBOX_SUPPORT_WARNING_THIS_IS_UNSAFE` | unset | **Unsafe.** Make `sandbox_init`, `sandbox_init_with_parameters` and `sandbox_apply` report success without confining anything, with a warning on stderr each time. By default a macOS host enforces the profile (see [Sandboxed programs](#sandboxed-programs)), and any other host refuses it with an error, since Rosemary cannot enforce one there. For running a program that insists on a sandbox on such a host, and for debugging sandboxed processes. Never set it while opening untrusted content. |
| `ROSEMARY_NO_PASSTHROUGH` | `0` | (non-macOS) Never answer a guest import with a host library's symbol. Only what Rosemary implements (Darwin, the frameworks, the Objective-C runtime, the OpenGL bridge and other explicit shims) binds; everything else is reported unbound. Covers the program's link, `dlopen`ed images, `dlsym`, and `dlopen` of host libraries, which is refused. Use it to catch a guest silently bound to a coincidentally-named host function, such as the host's `libstdc++` in place of `libc++`. Combine with `ROSEMARY_STRICT_IMPORTS=1` to make any gap fatal. |
| `ROSEMARY_SYSCALL_INTERPOSE` | `0` | (native mode, x86-64 Linux with glibc) Set to `1` to trap the raw `syscall` instructions guest code makes itself, rather than through a libc function, before they reach the host kernel under Darwin's numbering. Uses the kernel's syscall user dispatch (Linux 5.11 or later). A trapped call Rosemary does not translate fails with `ENOSYS`. Experimental and off by default: host code that makes raw syscalls outside libc while a guest thread is running can be trapped by mistake, until Rosemary switches the trap off at every guest-to-host boundary. Elsewhere, and in emulated mode, it has no effect. |
| `ROSEMARY_SYSCALL_TRACE` | unset | (native mode, x86-64 Linux with glibc) The mode for which to trace system calls in. `unknown` logs only unknown syscalls, `all` logs every system call made. |
| `ROSEMARY_UNBOUND_DETAIL` | `40` | How many unbound imports are named one by one before the rest are only counted. Set to `all` for the whole list. A large application has hundreds, so the default keeps the interesting output - what comes *after* the list - on screen; raise it when a fault at address zero has to be matched against a symbol. |
| `ROSEMARY_NO_FOREIGN` | `0` | (macOS only - unsafe) Assume that we have reimplemented every framework this app asks of us, disabling foreign Objective-C support in the reimplementations for a slight performance boost. Assumed to be always on with non-macOS systems, since there are no native Objective C frameworks to conflict with. |
| `ROSEMARY_STEAM` | `1` | Bridge a guest's Steamworks calls to the host's own Steam client, and answer the Mach service `libsteam_api` asks where Steam is. Stands down for a macOS Steam client, and for games while one runs in the prefix. Set to `0` to turn both off, so that a guest asking for Steam is told there is none. Has no effect unless a generated `steamclient.dylib` exists. |
| `ROSEMARY_STEAM_CLIENT` | (found) | The generated guest-facing `steamclient.dylib`. Looked for beside the `rosemary` binary, and then in `tools/steamclient/generated/` above it, which is where a checkout leaves it. |
| `ROSEMARY_STEAM_HOST_CLIENT` | (found) | The host's own `steamclient.so`. Looked for under `$STEAM_COMPAT_CLIENT_INSTALL_PATH`, `~/.steam/sdk64`, `~/.steam/root`, `~/.steam/steam` and `~/.local/share/Steam`. |
| `ROSEMARY_STEAM_TRACE` | unset | Report every bridged Steamworks call on stderr: the dispatch id, the host interface, and the vtable slot it landed on. |
| `ROSEMARY_TRACE_BINDINGS` | unset | Report on stderr each Cocoa binding value handed to a bound object through `-setValue:forKey:` (the plain `NSObject` binding, as opposed to a control's own setter): the bound class and binding, the observed class and key path, and the value's address. |
| `ROSEMARY_SWAP_INTERVAL` | `none` | Force a specific swap interval on OpenGL applications. Allows enabling immediate (0), VSync (1), and -1 (Adaptive VSync), along with other V-blank values, allowing unlocked framerate on apps that use VSync. |
| `ROSEMARY_GL_HOST_FEATURES` | `0` | (built-in OpenGL) Offer the GL driver's own version, extensions and entry points instead of a Mac's (GL 4.1 core, 2.1 legacy, Apple's export list). Some programs have newer GL paths that a Mac never takes; the price is that the program runs code no Mac tested, which is what the default exists to prevent. |
| `ROSEMARY_PREFIX` | the default prefix (`off` on macOS) | The prefix a guest runs in: a directory holding a Darwin filesystem, whose `root/` subdirectory is the guest's `/`. Unset, `rosemary run` uses `$XDG_DATA_HOME/rosemary/prefixes/default` (or `$HOME/.local/share/rosemary/prefixes/default`), creating it on first use. Set it to another path to keep a guest's files separate, or to `off` to leave guest paths alone entirely. |
| `ROSEMARY_PREFIX_HOME` | `prefix` | Where the guest's home directory is. `prefix` keeps it inside the prefix, so a prefix is one directory to copy, archive or delete. `host` mounts the guest's `/Users/<name>` onto the real `$HOME` instead, for a user who would rather keep one set of documents than two. |
| `ROSEMARY_DARWIN_RELEASE` | `24.0.0` | The Darwin release the guest is told it runs on (`kern.osrelease`). Every other version answer follows from it - `kern.osproductversion`, `Gestalt`, `NSProcessInfo` and the prefix's `SystemVersion.plist` - so they never disagree: Darwin 20 to 24 are macOS 11 to 15, and Darwin 25 is macOS 26. Set `25.0.0` for a program or package that requires macOS 26, such as MacPorts' Tahoe installer. |
| `ROSEMARY_DARWIN_BUILD` | `24A335` | The build that goes with `ROSEMARY_DARWIN_RELEASE`: `kern.osversion` and `SystemVersion.plist`'s `ProductBuildVersion`. |
| `ROSEMARY_PREFIX_SETUP` | `ask` | What to do when a prefix needs its Darwin base and it is not cached. `ask` asks - a dialog under `rosemary run` when there is a display, then the terminal - and declines when there is nobody to ask. `download` fetches it without asking. `fail` never downloads. The base is verified against hashes compiled into Rosemary whichever route it takes. |
| `ROSEMARY_AOT_CACHE` | `$XDG_CACHE_HOME/rosemary/aot` | Where code compiled ahead of time is cached, and where each run logs the image code it had to JIT (`profile/`). Falls back to `$HOME/.cache/rosemary/aot`; `0`, `off` or empty disables both. See `docs/aot.md`. |
| `ROSEMARY_AOT_BACKGROUND` | on | `0` or `off` stops a run from starting `rosemary aot` in the background when an image of its program has no cache file, or one built before runs compiled much uncached code. |
| `ROSEMARY_AOT_CACHE_KEEP` | unset | Keep the AOT caches of other Rosemary builds instead of removing them when this build stores one, for bisecting between two builds. |
| `ROSEMARY_ROOTFS_CACHE` | `$XDG_CACHE_HOME/rosemary/rootfs` | Where verified Darwin bases are cached, shared by every prefix. Falls back to `$HOME/.cache/rosemary/rootfs`. |
| `ROSEMARY_ENVIRON` | unset | (builtin libc) Variables the guest starts with, one `NAME=VALUE` per line. A line that is a bare `NAME` copies the host's value, if it has one. Nothing else of the host's environment reaches the guest: it gets only `HOME`, `USER`, `LOGNAME`, `SHELL`, `PATH`, `TMPDIR` and `PWD` with its own values, plus the host's `TERM` and `COLORTERM`, and `LANG` and `LC_*` unless the guest is an application bundle (an app launched from the Finder has no locale variables; a bare `LANG` line still copies it). This keeps a Darwin program from following host settings such as `DISPLAY` or `QT_PLUGIN_PATH`. Example: `ROSEMARY_ENVIRON=$'FOO=bar\nDISPLAY'`. |
| `ROSEMARY_FORWARD_ENV_VARS` | unset | (builtin libc) Comma-separated names of variables a guest may set for a Rosemary process it launches (another Mach-O it `exec`s or spawns); a name ending in `*` matches by prefix. Unset, nothing the guest sets reaches that process's own environment. Read from Rosemary's environment, never the guest's, unless the list names `ROSEMARY_FORWARD_ENV_VARS` itself. Example: `ROSEMARY_STATS,ROSEMARY_TRACE_PREFIX`. |
| `ROSEMARY_GUEST_ENVIRON`, `ROSEMARY_GUEST_ENVIRON_<n>` | unset | (internal) Set by a guest's `exec` of another Mach-O to carry the guest's environment block, one entry per variable, to the child runtime. The child guest starts with exactly that block, and `ROSEMARY_ENVIRON` is not applied again. Never visible to a guest. |
| `ROSEMARY_DYLD_INSERT_LIBRARIES` | unset | Colon-separated dylibs linked into the guest's program ahead of its own dependencies, like dyld's `DYLD_INSERT_LIBRARIES`. Read from the *host's* environment only: a guest that sets it changes nothing. A program that opted into the hardened runtime (without `allow-dyld-environment-variables`) or has a `__RESTRICT` segment ignores it. |
| `DYLD_INSERT_LIBRARIES`, `DYLD_LIBRARY_PATH`, `DYLD_FALLBACK_LIBRARY_PATH` | unset | Honored when present in the *guest's* environment block (`ROSEMARY_ENVIRON`, or what the guest set before an `exec`), never from the host's, so a macOS host's own dyld does not insert a library a second time. Under the `native` libc the guest's block is Rosemary's own, so `DYLD_INSERT_LIBRARIES` is left to the host's dyld, which loads this computer's slice of each library into Rosemary; use `ROSEMARY_DYLD_INSERT_LIBRARIES` to link one into the guest. `DYLD_LIBRARY_PATH` and the fallback path apply to the program's link and to `dlopen`. |
| `ROSEMARY_TRACE_PREFIX` | unset | Report every guest-to-host path translation on stderr, as the pair of spellings. The namespace sits underneath every file call a guest makes, so this is the first thing to reach for when a program behaves differently inside a prefix. |
| `ROSEMARY_SERVER` | `on` | Whether guests join their prefix's process server, which is how one guest sees another: `top`, `ps`, `task_for_pid`, `proc_listpids`. The first guest starts the server as `rosemary server` and it exits a few seconds after the last guest. Set to `off` to keep every guest to itself, as if it were the only process on the system. |
| `ROSEMARY_SERVER_LINGER` | `5` | Seconds a process server stays up with no guest connected, so a shell running one short guest after another keeps one server rather than starting a new one each time. Fractions are accepted; `0` exits as soon as the last guest leaves. |
| `ROSEMARY_AUDIO_INPUT` | unset | Prefer a recording device by its exact SDL display name for CoreAudio. Other inputs remain selectable. If the name matches zero or multiple devices, CoreAudio reports no default input. Start the audio source before launching the guest. |
| `ROSEMARY_DECORATIONS` | `client` | Who draws a titled window's titlebar. `client` draws a Mac-style titlebar (window buttons, title, and the application's menus) in the window itself, and keeps SDL from loading libdecor, whose GTK 3 plugin cannot share a process with the GTK 4 that WebKit loads. `server` leaves the titlebar to the host's window manager. Applies to the `builtin` AppKit on every host, including macOS with `ROSEMARY_OBJC=builtin`. |
| `ROSEMARY_MENU` | `global` | Where the application's main menu is shown. `global` (the default) puts it on the desktop's global menu bar when there is one - KDE Plasma's Global Menu widget, or another menu bar that imports `com.canonical.dbusmenu` (on Wayland only through KWin's appmenu protocol) - and takes it out of the windows, except a full-screen window's titlebar reveal, since the window covers that bar; while there is none, the menus are in the windows as with `titlebar`, and they move between the two as the global menu comes and goes. `titlebar` puts them in the titlebar after the window buttons; `strip` puts them in a row of their own under the titlebar, which is the only in-window placement under `server` decorations; `none` shows no menus. A window whose content fills its frame (`NSWindowStyleMaskFullSizeContentView`, as Firefox's does) shows only the window buttons over its content, so under `titlebar` its menus go in a strip above it instead. Key equivalents work whichever is chosen. |
| `ROSEMARY_DESKTOP` | unset | Show the windows of every guest of the prefix inside one host window, a virtual desktop, instead of one host window each. `fullscreen` makes the desktop the size of the display; `<width>x<height>` (for example `1600x900`) makes it a window of that size, in points. On the desktop Rosemary places, stacks, focuses, moves and resizes the guests' windows itself, so what a host's window system withholds from separate windows (Wayland gives a program neither its windows' positions nor a way to set them) works as on a Mac: global window frames, the global pointer position, window levels, child and docking windows. It is the guests' only screen. On Wayland and X11 the desktop is clear between the guests' windows and takes no pointer input there, so the host's own windows behind it are seen and used as usual (X11 needs a compositing window manager for the first, and a Wayland compositor may show nothing behind a `fullscreen` window, as the protocol asks of it); on any other host, and under `SDL_VIDEO_WAYLAND_SCALE_TO_DISPLAY`, it is an opaque grey that takes the clicks made on it. All guests of a prefix share one desktop (see [The virtual desktop](#the-virtual-desktop)); the first to make a window gives it its size. Windows drawn with OpenGL and Vulkan surfaces are refused (Metal presents through readback, as with `ROSEMARY_PRESENT_READBACK`), a window cannot be minimized, titlebars are always the `client` ones, and host file dialogs stay host windows. |
| `ROSEMARY_COMMAND_KEY` | `super` | Which host key the guest sees as Command, everywhere it reads modifiers: key codes, `-modifierFlags` and Carbon's `GetCurrentKeyModifiers`. `super`, `ctrl` or `alt`; the key named takes Command's place and Super takes the role that key had, so `ctrl` swaps Control and Super and `alt` (Command where a Mac keyboard has it) swaps Option and Super. Add `+ctrl:<keys>` to also let Control stand in for Command in chords with those keys only, and stay Control everywhere else, for a program that reads Control as a key of its own: `<keys>` is `edit` (A, C, V, X, Y and Z: select all, copy, paste, cut, redo, undo) or a run of letters and digits, as in `super+ctrl:edit` or `super+ctrl:acvxyzs`. From the chord key until Control is let go, the guest sees Control released and Command held; any other key or a click pressed meanwhile gets Control back first. Meant for desktops that keep Super's letter chords for themselves, where Command-V never reaches the guest. Not with `ctrl`, where Control is Command already. The deprecated `ROSEMARY_SWAP_CTRL_CMD=1` still means `ctrl` when this is unset. |
| `ROSEMARY_CONTROL_EDIT_KEYS` | unset | Shorthand for `ROSEMARY_COMMAND_KEY=super+ctrl:edit`: Control acts as Command in the editing shortcuts only. Ignored when `ROSEMARY_COMMAND_KEY` or `ROSEMARY_SWAP_CTRL_CMD` is set. Any value but `0` turns it on. |
| `ROSEMARY_PLAIN_CTRL_CLICK` | `0` | Deliver a left click made with Control held as a plain left click, Control taken out of its `-modifierFlags`. Mac programs read Control-click as the secondary click, which on a PC turns every left click made while Control is held (crouch, in many games) into a right click; the right button is still a right click. Set to `0` to give the guest Control-clicks as a Mac would. |
| `ROSEMARY_CONFINE_POINTER` | unset | Keep the pointer inside the focused window's content, off the titlebar Rosemary draws; pushed against the edge it holds still and keeps reporting deltas. A workaround, not Mac behavior: some ports (Feral's, e.g. Life Is Strange) confine the cursor with a Win32 `ClipCursor` emulation that clamps only once and counts on warping the pointer back when it strays, which cannot reach a pointer that has left the window on Wayland. Their drag interactions stop short without it. |
| `ROSEMARY_GLIBC` | `auto` | (packaged builds) Which glibc the launcher runs Rosemary on: `host`, `bundled`, or `auto`, which uses the host's when it defines every symbol version the bundle's libraries need and the bundled one otherwise. |
| `ROSEMARY_EXE` | (set by the launcher) | The path that starts another copy of Rosemary. Under the bundled glibc the kernel reports the bundled dynamic loader as this process's executable, so the runtime re-launches itself (`rosemary server`, a guest spawning a Mach-O) through this instead. |
| `ROSEMARY_TRACE_WEBKIT` | unset | (`builtin` Objective-C) Report web view activity on stderr: each web view's state and frames over WebKitGTK, or, on macOS, each message forwarded to the host's WebKit. |
| `ROSEMARY_METAL_BACKEND` | `vulkan` | Experimental: set to `native` on macOS to return guest-wrapped devices and basic resources backed by the host Metal framework, while retaining `ROSEMARY_OBJC=builtin`. The experimental backend supports native device discovery, queues, buffers, textures, samplers, texture copies and mipmap generation, source-MSL shaders, precompiled `.metallib` dispatch-data loading, compute and render pipelines, vertex descriptors, color blending, depth/stencil state, texture/sampler bindings, indexed drawing, rasterization state, asynchronous command-buffer completion handlers, and guest `CAMetalLayer` drawables. A full-window SDL Metal view is attached by AppKit's video-thread pump when available. This is **not** a complete Metal implementation: shader specialization, all texture formats and advanced rendering operations, complete window/layer composition, and other API surfaces remain incomplete. Roblox 0.747 has successfully joined Crossroads and DOORS, and GPU readbacks verified actual world and UI rendering; a DOORS-lobby Metal HUD comparison measured roughly native performance on Apple M2. Extended interactive gameplay, long-running stability, and broad application compatibility are **not yet verified**; use this mode for research, not production. The existing Metal-to-Vulkan translator remains the default even on macOS. |
| `ROSEMARY_METAL_PRESENTATION_MODE` | unset | Set the presentation mode used by Vulkan in Rosemary's Metal translation. Valid values are `immediate`, `fifo`, `fifo_relaxed`, and `mailbox`. With the native Metal backend on macOS, `immediate` disables display synchronization on the host `CAMetalLayer` and forwards timed `presentDrawable:atTime:` and `presentDrawable:afterMinimumDuration:` calls through `presentDrawable:`; other values leave the guest layer’s `displaySyncEnabled` setting and timed presentation selectors unchanged. |
| `ROSEMARY_METAL_RECORDER_THREAD` | `1` with four or more processors | (Vulkan Metal backend) Turn a program's Metal encoder calls into Vulkan commands on a thread of their own instead of the thread that makes them. Set to `0` to record on the calling thread, for example to rule the thread out while debugging. Parallel render encoders and pipelines which read argument buffers always record on the calling thread. |
| `ROSEMARY_METAL_MAP_MIX_TO_FMIX` | unset | Map Metal's mix() to SPIR-V's fmix() operation directly, which trades floating point precision for performance. This is an **inaccurate** optimization, however, most applications will render perfectly fine with it. Ensure this option is disabled when writing bug reports on Metal applications. |
| `ROSEMARY_SHADER_CACHE` | `$XDG_CACHE_HOME/rosemary/metal-shaders` | Where Metal shaders translated to SPIR-V are cached, together with each GPU's Vulkan pipeline cache (`pipelines-<vendor>-<device>-<uuid>.bin`), so a second run neither retranslates shaders nor recompiles pipelines. Falls back to `$HOME/.cache/rosemary/metal-shaders`. Each build of the translator keeps its own subdirectory and removes the others; `ROSEMARY_SHADER_CACHE_KEEP` keeps them. Set to `off`, `0` or the empty string to disable both caches. |
| `ROSEMARY_REGION_COUNT_REUSE` | unset | (FreeBSD) Reuse the count of memory regions that `task_info(TASK_VM_INFO)` and the process's own information report, for up to a second. FreeBSD only counts them through `kern.proc.vmmap`, which also counts every region's resident pages while it holds the process's map lock: tens of milliseconds in a game's address space, during which its other threads cannot map memory, and some engines ask several times a second. Any value but `0` turns it on. Off by default because the count can then be up to a second out of date. |
| `ROSEMARY_SCREEN_REFRESH_RATE` | unset | Hertz that guests are told the display refreshes at, in place of the host's mode: `NSScreen`/`UIScreen` `maximumFramesPerSecond` and the refresh-interval properties. |
| `ROSEMARY_EXPOSE_LIBSYSTEM_EXTENSIONS` | unset | Whether to enable Rosemary specific extensions useful for implementing out of tree features to Rosemary. Disabled by default for full environment accuracy. Set to `1` to enable it - See `crates/darwin/src/rosemary/mod.rs` for more details. |

## Prefixes

A **prefix** is the Darwin filesystem a guest runs in - a directory whose
`root/` is the guest's `/`. Off macOS, `rosemary run` makes one at
`~/.local/share/rosemary/prefixes/default` the first time it is used and runs
every guest in it, because this host has no `/Users`, no `/Applications` and no
`/Library`, and a Mac program told otherwise writes its files into a shape
nothing else agrees about.

```sh
rosemary prefix create            # the default prefix, made on first run anyway
rosemary prefix create ~/prefixes/game
rosemary prefix info              # where it is, and what it says about itself
```

A guest does **not** have to be inside the prefix to run: the app stays wherever
it is and the guest sees it under `/Volumes/Host`, so
`rosemary run ~/games/Foo.app/Contents/MacOS/Foo` works with no setup.

To run a guest in a prefix of its own for separate saves/preferences:

```sh
ROSEMARY_PREFIX=~/prefixes/game rosemary run ~/games/Foo.app/Contents/MacOS/Foo
```

### Sandboxed programs

On a macOS host, a program that confines itself with a Seatbelt profile
(`sandbox_init` and its relatives, as browsers do for the processes that handle
web content) is confined by the host's kernel. Rosemary rewrites the profile
first, so that its rules name what the guest means by them:

* a path is the prefix's file, whichever mount it is in, for `literal`,
  `subpath`, `prefix` and `regex` filters alike;
* a Mach service is one registered in the prefix, a preferences domain is the
  prefix's property list, and a POSIX shared memory object is the guest's own;
* programs the guest starts stay confined, and one that the profile does not
  allow fails to start with `EPERM`.

It adds the few things the runtime itself needs, such as its own libraries and
the sockets that carry Mach messages, and denies the rest of the directory that
Rosemary's processes share. A filter with no translation makes the call fail with an error
that names it. What differs from a Mac:

* A profile that allows reading every file also allows reading the host's, which
  the prefix has at `/Volumes/Host`.
* The runtime can read the host's system libraries, fonts, time zones and package
  manager libraries, and some facts about the processor, so a guest can too.
* The process list and preferences that the process server answers with are not
  checked against the profile. The server does not let a confined program
  shut it down, start applications its profile forbids, or read another
  process's memory map.
* A profile that lists the system calls it allows has to list those the runtime
  makes. The kernel stops the program otherwise.
* Compiled Metal shaders are not saved to the cache from inside a sandbox.

To see what a profile denied, look in the host's log:

```sh
log stream --style compact --predicate 'sender == "Sandbox"'
```

### The Darwin base

A prefix also holds a **base**: the [MiniDarwin](https://github.com/V3L0C1T13S/minidarwin)
userland - real `/usr/lib` dylibs, the BSD tools in `/bin` and `/usr/bin`, and a
terminfo database. The system libraries a guest *links against* are still this
runtime's own reimplementations; the base is there for a guest that stats,
reads or `dlopen`s a system file, and so that a prefix has a real Darwin
filesystem shape. A prefix without one still runs guests.

The exception is Swift. A Swift guest loads the base's `/usr/lib/swift`
libraries as it would on a Mac, and the Swift half of Foundation (`Data`, `URL`,
`JSONEncoder`, ...) is the base's `libswiftFoundation.dylib`, which this
runtime's Foundation re-exports when the built-in Objective-C runtime is in use.
In a prefix whose base predates it, those imports are unbound.

libSystem is the other. Under the built-in libc it re-exports two of the base's
own images as Apple's libSystem does: `libcopyfile.dylib`, and configd's client
library `libsystem_configuration.dylib`, which is how libresolv asks for the
DNS configuration. Apple never released libxpc, so XPC is this runtime's, over
its Mach ports: a guest's `xpc_connection_create_mach_service` reaches a
listener in any other guest of the same user, and either side's death reaches
the other as `XPC_ERROR_CONNECTION_INTERRUPTED` or `XPC_ERROR_CONNECTION_INVALID`.

A new prefix gets its base when it is created, and nothing is downloaded
without consent: `rosemary run` asks with a dialog or on the terminal, and
`ROSEMARY_PREFIX_SETUP` answers in advance. The download (about 2 MB) is
checked against hashes compiled into this build of Rosemary, and kept in a
cache so that every other prefix, and every repair, works offline.

When a build ships with a newer MiniDarwin release, `rosemary run` offers to
update prefixes created from an official release, including those selected
with `ROSEMARY_PREFIX`. Prefixes created with `--spec` are updated manually.

```sh
rosemary prefix create                        # shape, then base for this host's architecture
rosemary prefix create --arch x86_64          # the base for a given guest architecture
rosemary prefix create --bundle B.bundle.zip  # offline, from a MiniDarwin release bundle
rosemary prefix create --spec S.spec.yaml     # a MiniDarwin image this build does not pin
rosemary prefix create --system-files immutable
rosemary prefix create --no-base              # the shape only

rosemary prefix verify         # hash every system file against the manifest
rosemary prefix repair         # put back what differs, offline (--dry-run to preview)
rosemary prefix reset-system   # also moves aside what a user put in a system directory
rosemary prefix update         # move to the release this build pins (--allow-downgrade)
rosemary prefix cache list     # cached bases, and which prefixes use them
rosemary prefix cache gc       # remove the ones nothing uses
```

`--bundle` checks the bundle against the pinned spec (or `--spec`), never
against the spec inside it. That file travelled with what it vouches for.

`--system-files` decides what happens when a guest writes a file the base owns:

* `repair` (the default) - allowed, and restored at the guest's next start;
* `warn` - allowed, and reported at every start until `prefix repair`;
* `immutable` - refused with `EROFS`. The base's files are then hardlinked
  from the cache where the filesystem cannot clone them.

Nothing a user made is ever deleted. `repair` and `reset-system` move
anything in the way to `<prefix>/.rosemary/displaced/`.

When a guest behaves differently inside a prefix, `ROSEMARY_TRACE_PREFIX=1`
prints every path translation as a pair, which is almost always enough to
see which one is wrong.

## GUI

On macOS, Rosemary has a built in GUI drawn over the guest's Metal or OpenGL frames, under either backend and with either Objective-C runtime. It is off unless `ROSEMARY_GUI=1` is set; once on, `SHIFT` + `F7` shows or hides it. It shows the framerate of the application and has various profiling utilities built in, useful for narrowing down performance bottlenecks. `SHIFT` + `F8` gives it the mouse, and `SHIFT` + `F6`, `F9` and `F10` start an Instruments recording, region-entry counting and sampling. Under `ROSEMARY_OBJC=builtin` the hotkeys arrive only while the guest's window has the keyboard. Region-entry counting and sampling measure recompiled code, so under `--native` they have nothing to show.

## Execution modes

`rosemary run --objc-debug <mach-o> [args...]` enables expensive, fail-fast
checks in the built-in Objective-C runtime. It adds allocation tail guards,
quarantines finalized objects, and validates reference counting, weak slots,
autorelease pools, synchronization, selectors, and class handles. The option
requires `ROSEMARY_OBJC=builtin`; it is intended for diagnosis rather than
normal execution and can substantially increase memory use.

`rosemary prefix <create|info|verify|repair|reset-system|update> [PREFIX]`
manages a prefix, defaulting to the standard one when no path is given, and
`rosemary prefix cache <list|gc>` the cache of Darwin bases. See the Prefixes
section above.

Rosemary has two execution modes currently:

* native - which runs the app natively if it has a slice for your CPU
* emulated - which recompiles the app's x86-64 or arm64 code through Microlift.

If not specified at the CLI, Rosemary will automatically try to see if there is a slice available in the app for your native architecture and run it without getting Microlift involved. Otherwise, it will check if it has an emulated implementation for the architecture.

`--emulated` takes an optional mode, which the Mach-Os the guest executes inherit:

* `--emulated=x86-64` (the default for a bare `--emulated`) - as under Rosetta 2, a child
  with an x86-64 slice runs it emulated, and one without any (such as `/usr/bin/unzip` in an
  arm64 prefix) runs natively. That native child's own children choose their backend
  automatically again.
* `--emulated=x86-64-strict` - every executed Mach-O must have an x86-64 slice; one without
  fails to launch.
* `--emulated=arm64` and `--emulated=arm64-strict` - the same for arm64 and arm64e slices, for
  running Apple silicon software on another CPU.

A prefix for arm64 programs is made with `rosemary prefix create --arch aarch64`.

arm64 emulation is newer than x86-64 emulation. It runs command-line programs such as Bash and
Zsh; an instruction Microlift does not lift stops the program and is named (see Microlift's
`docs/aarch64.md`).

## WebKit on macOS

Under `ROSEMARY_OBJC=builtin`, a guest's WebKit classes forward to the host's
WebKit framework, both `WKWebView` and the older `WebView`. Foundation objects
are copied between the two runtimes, and the host's view is placed over the
guest's window where the guest's view is. A call that involves a class neither
side can convert does nothing and is named once on stderr; authentication
challenges are the main delegate method this leaves to WebKit's default
handling.

The host's view is always above what the guest draws in the same window, it is
not shown on a virtual desktop, and an exception raised by the host's WebKit
ends the program. Each guest's default website data is kept apart from every
other guest's.

## Built-in OpenGL

`ROSEMARY_OBJC=builtin` uses the same SDL3-backed OpenGL and CGL compatibility
implementation on every host, including macOS. Linked imports and dynamic
lookups use that implementation; unsupported GL/CGL functions do not fall back
to Apple's OpenGL framework. Native Objective-C continues to use native frameworks.

CGL handles obtained from `NSOpenGLContext` belong to Rosemary. Querying a handle
does not create or bind a GL context. The Objective-C and CGL current-context
queries share thread-local state, and swap interval settings apply to the named
context. Contexts move between threads through a bounded handoff; an EGL backend
can fall back to a sibling sharing textures and buffers, but not vertex arrays,
framebuffers, or queries. Other backends report contention if handoff fails.

The framework answers exactly the names Apple's `OpenGL.framework`, `libGL.dylib`
and `libGLU.dylib` export (lists in `crates/opengl/src/exports/`), so a `dlsym`
of a newer function such as `glDispatchCompute` is null, as on a Mac. Each GL
name binds to the driver function of the same name or to Rosemary's own. A
context reports a Mac's profile: core contexts are GL 4.1 with GLSL 4.10, legacy
contexts GL 2.1 with GLSL 1.20, and both list only the extensions a Mac lists
for that profile and the driver also has. `ROSEMARY_GL_HOST_FEATURES=1` offers
the driver's own version, extensions and functions instead.

GLU is the Darwin base's `/usr/lib/libGLU.1.dylib`, which the framework
re-exports and which draws through the GL above; no host GLU library is used. A
prefix whose base is not the guest's architecture leaves GLU unbound. Apple's
private `CTX` and `CFM` GLU variants are not provided.
