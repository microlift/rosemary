{ lib, stdenvNoCC, fetchurl, arch }:

# MiniDarwin's SDK: the headers and stubs of the base system Rosemary ships,
# from the release crates/prefix/src/specs pins for the rootfs. The hash is the
# artifact's own, as that release's spec records it.
let
  release = 23;
  sha256 = {
    aarch64 = "6038b8eed46c03b0dad2ac6ff2fe601747c9963f3288c5e2065a134baf335f96";
    x86_64 = "028b189c0b5085f82ec4488e18f32df85449b4e812614179bd746423346c965e";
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
