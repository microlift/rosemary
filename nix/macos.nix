{ lib
, writeShellScript
, runCommand
, craneLib
, llvmPackages
, lld
, rcodesign
, pkg-config
, sdl3
, gnutar
, gzip
, rosemary-sdk
, arch
}:

# Rosemary for Macs, cross-compiled with LLVM against the Rosemary SDK
# (nix/sdk.nix): no Mac, Xcode or Apple SDK takes part.
let
  workspace = import ./workspace.nix { inherit lib craneLib; };
  target = "${arch}-apple-darwin";
  targetEnv = lib.toUpper (builtins.replaceStrings [ "-" ] [ "_" ] target);
  appleArch = { aarch64 = "arm64"; x86_64 = "x86_64"; }.${arch};
  macs = { aarch64 = "Apple silicon Macs"; x86_64 = "Intel Macs"; }.${arch};
  # Rust's own minimum for the target.
  deploymentTarget = { aarch64 = "11.0"; x86_64 = "10.12"; }.${arch};
  # Hypervisor.framework's arm64 API is the only one the companion uses.
  withHv = arch == "aarch64";
  binaries = [ "rosemary" ] ++ lib.optional withHv "rosemary-hv";

  # One driver compiles C and C++ and links: cc-rs and libffi's configure link
  # test programs with the compiler they are given. Without `-fuse-ld=lld`,
  # clang takes the linker for ld64 and leaves out `-platform_version`.
  driver = name: writeShellScript "${target}-${name}" ''
    exec ${llvmPackages.clang-unwrapped}/bin/${name} \
      --target=${appleArch}-apple-macos${deploymentTarget} -isysroot ${rosemary-sdk} \
      -fuse-ld=lld --ld-path=${lld}/bin/ld64.lld -Wno-unused-command-line-argument "$@"
  '';
  cc = driver "clang";

  common = {
    inherit (workspace) src cargoVendorDir version;
    pname = "rosemary-${target}";
    strictDeps = true;

    cargoExtraArgs = "--locked --package rosemary --bin rosemary"
      + lib.optionalString withHv " --package hypervisor --bin rosemary-hv";
    CARGO_PROFILE = "release";
    CARGO_BUILD_TARGET = target;
    "CARGO_TARGET_${targetEnv}_LINKER" = cc;
    "CC_${arch}_apple_darwin" = cc;
    "CXX_${arch}_apple_darwin" = driver "clang++";
    "AR_${arch}_apple_darwin" = "${llvmPackages.llvm}/bin/llvm-ar";
    SDKROOT = rosemary-sdk;
    MACOSX_DEPLOYMENT_TARGET = deploymentTarget;

    # MojoAL's build takes SDL3's headers, which serve every platform. Nothing
    # else may find a library through pkg-config: it would be the build host's.
    PKG_CONFIG_ALLOW_CROSS = "1";
    PKG_CONFIG_LIBDIR = "${lib.getDev sdl3}/lib/pkgconfig";
    nativeBuildInputs = [ pkg-config ];

    doCheck = false;
  };

  rosemary = craneLib.buildPackage (common // {
    cargoArtifacts = craneLib.buildDepsOnly (removeAttrs common [ "src" ] // {
      inherit (workspace) dummySrc;
    });

    nativeBuildInputs = common.nativeBuildInputs ++ [ rcodesign llvmPackages.llvm ];

    # GNU strip does not take Mach-O, and the macOS archives were never
    # stripped.
    dontStrip = true;
    # A macOS binary has no use for a store path.
    allowedReferences = [ ];

    # Signing comes last: crane's install hooks rewrite store paths in the
    # binaries, which breaks the signature the linker made. Ad hoc, like
    # `codesign -s -`; the companion needs its entitlement to create a VM.
    postFixup = ''
      rcodesign sign --binary-identifier rosemary $out/bin/rosemary
    '' + lib.optionalString withHv ''
      rcodesign sign --binary-identifier rosemary-hv \
        --entitlements-xml-file ${../crates/hypervisor/hypervisor.entitlements} \
        $out/bin/rosemary-hv
    '';

    doInstallCheck = true;
    installCheckPhase = ''
      runHook preInstallCheck
      for bin in ${lib.concatMapStringsSep " " (b: "$out/bin/${b}") binaries}; do
        archs=$(llvm-lipo -archs $bin | tr -d ' ')
        if [ "$archs" != ${appleArch} ]; then
          echo "$bin is $archs, not ${appleArch}" >&2
          exit 1
        fi
        # Anything outside the system would tie the download to one Mac's
        # setup, or to a library macOS does not have.
        if llvm-otool -L $bin | tail -n +2 | awk '{print $1}' | grep -Ev '^(/usr/lib/|/System/Library/)'; then
          echo "$bin links a library outside the system" >&2
          exit 1
        fi
      done
      runHook postInstallCheck
    '';

    passthru = { inherit archive; };

    meta = {
      description = "Rosemary for ${macs}, cross-compiled";
      license = with lib.licenses; [ mit asl20 ];
      mainProgram = "rosemary";
    };
  });

  # The release archive: sorted entries, fixed owners and SOURCE_DATE_EPOCH's
  # time, as the other archives have.
  archiveName = "Rosemary-${workspace.version}-${arch}-macos";
  archive = runCommand archiveName { nativeBuildInputs = [ gnutar gzip ]; } ''
    mkdir -p stage/Rosemary/bin stage/Rosemary/share/doc/rosemary $out
    install -m755 ${lib.concatMapStringsSep " " (b: "${rosemary}/bin/${b}") binaries} stage/Rosemary/bin/
    install -m644 ${../packaging/macos/README.txt} stage/Rosemary/README.txt
    install -m644 ${../LICENSE} stage/Rosemary/share/doc/rosemary/LICENSE
    tar -C stage --sort=name --mtime="@$SOURCE_DATE_EPOCH" --owner=0 --group=0 --numeric-owner \
      -cf - Rosemary | gzip -9n > $out/${archiveName}.tar.gz
    cd $out
    sha256sum * > SHA256SUMS
  '';
in
rosemary
