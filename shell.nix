{
  pkgs ? import <nixpkgs> { },
  rustToolchain ? pkgs.rustup,
}:

let
  displayLibraries = with pkgs; [
    fontconfig
    libglvnd
    libx11
    libxcb
    libxcursor
    libxkbcommon
    vulkan-loader
    wayland
  ];
in
pkgs.mkShell {
  packages = [
    pkgs.pkg-config
    rustToolchain
  ];

  buildInputs = displayLibraries;

  shellHook = ''
    # Let Rust analyzer select Cargo from the project's sysroot.
    unset RUSTUP_TOOLCHAIN

    # GPUI discovers graphics and display libraries at runtime.
    export LD_LIBRARY_PATH="${pkgs.lib.makeLibraryPath displayLibraries}''${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"
  '';
}
