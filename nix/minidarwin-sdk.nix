{ lib, stdenvNoCC, fetchurl, arch }:

# MiniDarwin's SDK: the headers and stubs of the base system Rosemary ships,
# from the release crates/prefix/src/specs pins for the rootfs. The hash is the
# artifact's own, as that release's spec records it.
let
  release = 22;
  sha256 = {
    aarch64 = "a8f54effd0776ab622eb01c872a9a2cde0d9f6e06753d0a363cbff38cc7666d7";
    x86_64 = "20d554c60848744c744c440375864ae287929daada7f677f3e7b0b23cf7e6a2a";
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
