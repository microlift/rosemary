{ lib, craneLib }:

# The workspace's sources and vendored dependencies, shared by every package
# built from it.
rec {
  src = lib.fileset.toSource {
    root = ../.;
    fileset = lib.fileset.unions [
      ../Cargo.toml
      ../Cargo.lock
      ../crates
      # Patched in through [patch.crates-io] in Cargo.toml.
      ../third_party/libmimalloc-sys
    ];
  };

  # Crane packages every crate of a git dependency to vendor it, and the
  # Cranelift fork has several whose manifests name a README that is not in the
  # repository. An empty one is enough for `cargo package`.
  cargoVendorDir = craneLib.vendorCargoDeps {
    inherit src;
    overrideVendorGitCheckout = packages: drv:
      if lib.any (p: lib.hasPrefix "git+https://github.com/microlift/wasmtime" (p.source or "")) packages
      then drv.overrideAttrs (_: {
        postPatch = ''
          find . -name Cargo.toml | while read -r manifest; do
            dir=$(dirname "$manifest")
            readme=$(sed -n 's/^readme *= *"\(.*\)".*/\1/p' "$manifest" | head -1)
            if [ -n "$readme" ] && [ ! -e "$dir/$readme" ]; then touch "$dir/$readme"; fi
          done
        '';
      })
      else drv;
  };

  # Third-party crates are built from a stub of the workspace, so editing
  # Rosemary's own sources never recompiles them. The patched libmimalloc-sys
  # is a third-party crate too, and the stub would strip its API.
  dummySrc = craneLib.mkDummySrc {
    inherit src;
    extraDummyScript = ''
      rm -rf $out/third_party/libmimalloc-sys
      cp -r --no-preserve=mode ${src}/third_party/libmimalloc-sys $out/third_party/
    '';
  };

  version = (lib.importTOML ../Cargo.toml).workspace.package.version;
}
