# Installing Rosemary

Rosemary supports a variety of distributions and installation methods. This document goes through each supported method.

## With Butter

[Butter](https://github.com/microlift/butter) is our official Rosemary GUI frontend, akin to Bottles for Wine. It helps maintain isolation between different macOS apps by allowing you to separate them into isolated, tidy containers. It's designed for ease of use and includes guided onboarding, automated compiling of nightly builds, and deterministic execution of prebuilt binaries from our GitHub releases.

See Butter's installation page for further documentation.

## AppImage

Rosemary distributes portable AppImages on its [releases](https://github.com/microlift/rosemary/releases) page. Simply download the .appimage bundle for your selected version and run it. It should work across most glibc distributions. Rosemary bundles its own versions of most dependencies that are necessary, so no additional setup is required - it should be almost entirely self contained, save for GPU drivers which are provided by the host.

## As a Steam Compatibility Tool

Rosemary has official releases as a Steam compatibility tool, similar to Proton GE. Installing Rosemary this way allows running macOS Steam games in your native Linux Steam client with no further setup, and without a macOS Steam installation in the prefix.

To install it, head over to [releases](https://github.com/microlift/rosemary/releases), download rosemary-steam-tool in your preferred format, and follow the README in the "Rosemary" folder.

## FreeBSD

Releases include `Rosemary-<version>-x86_64-freebsd.tar.gz`, built on FreeBSD 14.4 for amd64 and running on 14.4 and every later release. Unlike the AppImage it bundles nothing, so install the libraries Rosemary uses from packages first:

```sh
sudo pkg install curl sdl3 vulkan-loader mesa-libs
```

With an NVIDIA card, `nvidia-driver` provides Vulkan and OpenGL in place of `mesa-libs`. Then extract the archive anywhere and run `Rosemary/bin/rosemary`; the README inside has the details.

## macOS

Releases include `Rosemary-<version>-aarch64-macos.tar.gz` for Apple silicon and `Rosemary-<version>-x86_64-macos.tar.gz` for Intel Macs. The binary links only system libraries and loads SDL3 at run time, so install SDL3 from Homebrew first:

```sh
brew install sdl3
```

The archives are signed ad hoc, so clear the quarantine after extracting with `xattr -dr com.apple.quarantine Rosemary`, then run `Rosemary/bin/rosemary`. The README inside has the details.

## Windows

There are no Windows releases yet. [windows.md](windows.md) covers building Rosemary for Windows, running it there or under Wine, and what does not work.

## Nix

Rosemary ships a flake for `x86_64-linux`, `aarch64-linux`, `x86_64-darwin`, and `aarch64-darwin`. It exposes `packages.<system>.default` (alias `rosemary`) and a Home Manager module. There is no overlay or NixOS module.

### Try it without installing

```sh
nix run github:microlift/rosemary -- /path/to/application
```

### Flake input

Add Rosemary to your `flake.nix` inputs:

```nix
{
  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    rosemary.url = "github:microlift/rosemary";
  };
}
```

### NixOS or nix-darwin

Add the package to your system packages:

```nix
{ pkgs, inputs, ... }:
{
  environment.systemPackages = [
    inputs.rosemary.packages.${pkgs.stdenv.hostPlatform.system}.default
  ];
}
```

### Home Manager

Import the module and add the package. The module itself only manages the Steam compatibility tool, so the binary still goes in `home.packages`:

```nix
{ pkgs, inputs, ... }:
{
  imports = [ inputs.rosemary.homeManagerModules.default ];

  home.packages = [ config.programs.rosemary.package ];
}
```

(Add `config` to the function arguments: `{ config, pkgs, inputs, ... }:`.)

### Declarative Nix Steam compatibility tool

To install Rosemary as a Steam compatibility tool, enable it in Home Manager:

```nix
programs.rosemary.steam.enable = true;
```

This links the tool into `~/.local/share/Steam/compatibilitytools.d/Rosemary`. If Steam lives elsewhere, set `programs.rosemary.steam.root` (path relative to `$HOME`). Restart Steam, then select **Rosemary** under a game's compatibility settings.

### Options

| Option | Default | Description |
| --- | --- | --- |
| `programs.rosemary.package` | `rosemary.packages.<system>.rosemary` | The Rosemary package |
| `programs.rosemary.steam.enable` | `false` | Install as a Steam compatibility tool |
| `programs.rosemary.steam.package` | built from `package` | The Steam tool derivation |
| `programs.rosemary.steam.root` | `.local/share/Steam` | Steam root, relative to `$HOME` |

> **Note:** Rosemary pins its own Rust toolchain (via `rust-overlay` and `crane`). Avoid `inputs.rosemary.inputs.nixpkgs.follows = "nixpkgs"` unless you want to rebuild against your own nixpkgs revision.

## Native arm64 on aarch64 Linux

Darwin arm64 code finds its thread-specific data through `TPIDRRO_EL0`, which Linux does not let a program set.
To run arm64 slices natively instead of falling back to the x86-64 slice, load Rosemary's kernel module from
`kernel/linux` (GPL-2.0-only, separate from the rest of the tree). It needs your kernel's headers and a kernel
with `CONFIG_PREEMPT_NOTIFIERS`, which `CONFIG_KVM` selects.

Build and load it once:

```sh
make -C kernel/linux
sudo insmod kernel/linux/rosemary.ko
```

Or install it through DKMS, so that kernel updates rebuild it (and Secure Boot hosts sign it with the DKMS key):

```sh
sudo cp -r kernel/linux /usr/src/rosemary-1
sudo dkms install rosemary/1
sudo modprobe rosemary
```

Rosemary checks the module on start-up, before it picks a backend: it sets a value and reads it back after a
syscall, a reschedule and a move to another CPU. Kernels that enter through an exception trampoline (KPTI, or
some Spectre-BHB mitigations) clear the register on every syscall, so on those native arm64 stays off.
`rosemary run --native` names the reason.
