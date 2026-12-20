{ lib, runCommand, craneLib, minidarwin-sdk }:

# The Rosemary SDK: MiniDarwin's, with what Rosemary supplies at run time laid
# over it by the `sdk` tool (crates/sdk).
let
  workspace = import ./workspace.nix { inherit lib craneLib; };

  common = {
    inherit (workspace) src cargoVendorDir version;
    pname = "rosemary-sdk-tool";
    strictDeps = true;
    cargoExtraArgs = "--locked --package sdk --bin sdk";
    doCheck = false;
  };

  tool = craneLib.buildPackage (common // {
    cargoArtifacts = craneLib.buildDepsOnly (removeAttrs common [ "src" ] // {
      inherit (workspace) dummySrc;
    });
  });
in
runCommand "rosemary-sdk-${minidarwin-sdk.arch}-${workspace.version}"
{
  passthru = { inherit tool; };
  meta.description = "Headers and link stubs for building Darwin programs without Apple's SDK";
}
  ''
    cp -r --no-preserve=mode ${minidarwin-sdk} $out
    ${tool}/bin/sdk $out
  ''
