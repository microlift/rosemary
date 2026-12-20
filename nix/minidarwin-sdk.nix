{ lib, stdenvNoCC, fetchurl, arch }:

# MiniDarwin's SDK: the headers and stubs of the base system Rosemary ships,
# from the release crates/prefix/src/specs pins for the rootfs. The hash is the
# artifact's own, as that release's spec records it.
let
  release = 21;
  sha256 = {
    aarch64 = "a01922e617075558f5f0f609e6a4fba68a334fd8eef442256cbe8c3c80d6d30f";
    x86_64 = "0e43735673b3dfaecea82bda1627d9bff89ba6c00f930620760b3ac081331745";
  }.${arch};
  spec = ../crates/prefix/src/specs + "/minidarwin-rootfs-${arch}-r${toString release}.spec.yaml";
in
assert lib.assertMsg (builtins.pathExists spec)
  "nix/minidarwin-sdk.nix: the rootfs pin moved; update the SDK to the same MiniDarwin release";
stdenvNoCC.mkDerivation {
  pname = "minidarwin-sdk-${arch}";
  version = "r${toString release}";

  src = fetchurl {
    url = "https://github.com/microlift/minidarwin/releases/download/v${toString release}.0.0/minidarwin-sdk-${arch}-r${toString release}.tar.gz";
    inherit sha256;
  };
  dontUnpack = true;
  dontConfigure = true;
  dontBuild = true;
  dontFixup = true;

  installPhase = ''
    runHook preInstall
    mkdir -p $out
    tar -xzf $src -C $out
    runHook postInstall
  '';

  passthru = { inherit arch; };

  meta = {
    description = "MiniDarwin's SDK for its base system";
    homepage = "https://github.com/microlift/minidarwin";
    platforms = lib.platforms.all;
  };
}
