{ lib
, stdenv
, craneLib
, pkg-config
, makeBinaryWrapper
, patchelf
, curl
, zlib
, sdl3
, libglvnd
, vulkan-loader
, webkitgtk_6_0
, libxkbcommon
, wayland
, glib-networking
, gst_all_1
, steamclient
  # "release" or "debug"; debug keeps the extra checks that catch native-guest bugs.
, buildType ? "release"
}:

let
  # Everything here is dlopened by soname at runtime rather than linked, so the
  # linker never records it; it reaches the binary through RUNPATH instead.
  runtimeLibs = [ sdl3 curl zlib ]
    ++ lib.optionals stdenv.hostPlatform.isLinux [
      libglvnd
      vulkan-loader
      webkitgtk_6_0
      libxkbcommon
      wayland
    ];

  # WebKitGTK's media pipelines. GStreamer looks for plugins only in its own
  # store path (core elements) unless told otherwise, and the web process
  # dies on a page without autoaudiosink and the rest.
  gstPlugins = with gst_all_1; [ gstreamer gst-plugins-base gst-plugins-good gst-plugins-bad gst-libav ];

  # What the crates link or pkg-config against while building. Kept apart from
  # runtimeLibs so that a different SDL3 (nix/bundle.nix wants it
  # built to dlopen its backends) does not rebuild every dependency.
  buildLibs = [ curl zlib ]
    ++ lib.optionals stdenv.hostPlatform.isLinux [ libxkbcommon wayland ];

  workspace = import ./workspace.nix { inherit lib craneLib; };

  common = {
    inherit (workspace) src cargoVendorDir version;
    pname = "rosemary" + lib.optionalString (buildType == "debug") "-debug";
    strictDeps = true;

    # Crane vendors Cargo.lock's git dependencies (Microlift and its Cranelift
    # fork) itself, so there is no hash to bump on every update.
    cargoExtraArgs = "--locked --package rosemary --bin rosemary";
    CARGO_PROFILE = if buildType == "debug" then "dev" else "release";

    nativeBuildInputs = [ pkg-config ];
    buildInputs = buildLibs;

    # The suite needs x86_64 Mach-O fixtures, a GPU and a display.
    doCheck = false;
    # Keep debug info for gdb/lldb and guest symbolication in a debug build.
    dontStrip = buildType == "debug";
  };

  # Third-party crates only; see workspace.nix.
  cargoArtifacts = craneLib.buildDepsOnly (removeAttrs common [ "src" ] // {
    inherit (workspace) dummySrc;
  });
in
craneLib.buildPackage (common // {
  inherit cargoArtifacts;

  # Headers only, for MojoAL; the crates above never see them.
  buildInputs = common.buildInputs ++ [ sdl3 ];

  nativeBuildInputs = common.nativeBuildInputs
    ++ [ makeBinaryWrapper ]
    ++ lib.optional stdenv.hostPlatform.isLinux patchelf;

  postFixup = lib.optionalString stdenv.hostPlatform.isLinux ''
    patchelf --add-rpath ${lib.makeLibraryPath runtimeLibs} $out/bin/rosemary
    # WebKitGTK's network stack finds TLS through a GIO module. A host
    # GStreamer plugin path (NixOS sets one per system) would load plugins
    # built against another GStreamer, so ours replaces it.
    wrapProgram $out/bin/rosemary \
      --prefix GIO_EXTRA_MODULES : ${glib-networking}/lib/gio/modules \
      --set GST_PLUGIN_SYSTEM_PATH_1_0 ${lib.makeSearchPathOutput "lib" "lib/gstreamer-1.0" gstPlugins} \
      --set-default ROSEMARY_STEAM_CLIENT ${steamclient}/lib/steamclient.dylib
  '' + lib.optionalString stdenv.hostPlatform.isDarwin ''
    wrapProgram $out/bin/rosemary \
      --set-default ROSEMARY_STEAM_CLIENT ${steamclient}/lib/steamclient.dylib \
      --prefix DYLD_FALLBACK_LIBRARY_PATH : ${lib.makeLibraryPath runtimeLibs}
  '';

  # The portable packages (nix/bundle.nix) vendor exactly these.
  passthru = { inherit runtimeLibs; };

  meta = {
    description = "Run macOS applications across architectures and operating systems";
    license = with lib.licenses; [ mit asl20 ];
    mainProgram = "rosemary";
    platforms = [ "x86_64-linux" "aarch64-linux" "x86_64-darwin" "aarch64-darwin" ];
  };
})
