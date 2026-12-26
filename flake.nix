{
  description = "Nix Flake for lan-mouse";
  inputs = {
    nixpkgs.url = "github:nixos/nixpkgs/nixos-unstable";
    rust-overlay = {
      url = "github:oxalica/rust-overlay";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };
  outputs =
    {
      nixpkgs,
      rust-overlay,
      self,
      ...
    }:
    let
      inherit (nixpkgs) lib;

      nixpkgs-darwin = fetchTarball {
        url = "https://github.com/NixOS/nixpkgs/archive/54a944dd593ecbb99207abbad072442e0c7fed09.tar.gz";
        sha256 = "sha256-M9HVHBFmiu+xEVe7qImwJPpLfJTacmhqHQ+jguFes5w=";
      };

      forEachPkgs =
        f:
        lib.genAttrs
          [
            "aarch64-darwin"
            "aarch64-linux"
            "x86_64-darwin"
            "x86_64-linux"
          ]
          (
            system:
            let
              pkgs = import (if system == "x86_64-darwin" then nixpkgs-darwin else nixpkgs) {
                inherit system;
                overlays = [
                  rust-overlay.overlays.default
                ]
                ++ lib.optionals (system == "x86_64-darwin") [
                  # libfyaml leaks literal string "none required" into libfyaml.pc on x86_64-darwin.
                  (final: prev: {
                    libfyaml = prev.libfyaml.overrideAttrs (old: {
                      postFixup = (old.postFixup or "") + ''
                        substituteInPlace $dev/lib/pkgconfig/libfyaml.pc \
                          --replace-fail "none required" ""
                      '';
                    });
                  })
                ];
              };
              # Default toolchain for devshell
              rustToolchain = pkgs.rust-bin.stable.latest.default.override {
                extensions = [
                  # includes already:
                  # rustc
                  # cargo
                  # rust-std
                  # rust-docs
                  # rustfmt-preview
                  # clippy-preview
                  "rust-analyzer"
                  "rust-src"
                ];
              };
              # Minimal toolchain for builds (rustc + cargo + rust-std only)
              rustToolchainForBuild = pkgs.rust-bin.stable.latest.minimal;
            in
            f { inherit pkgs rustToolchain rustToolchainForBuild; }
          );
    in
    {
      packages = forEachPkgs (
        { pkgs, rustToolchainForBuild, ... }:
        let
          customRustPlatform = pkgs.makeRustPlatform {
            cargo = rustToolchainForBuild;
            rustc = rustToolchainForBuild;
          };
          lan-mouse = pkgs.callPackage ./nix { rustPlatform = customRustPlatform; };
        in
        {
          default = lan-mouse;
          inherit lan-mouse;
        }
      );
      devShells = forEachPkgs (
        { pkgs, rustToolchain, ... }:
        {
          default = pkgs.mkShell {
            packages =
              with pkgs;
              [
                rustToolchain
                pkg-config
                gtk4
                libadwaita
                librsvg
              ]
              ++ lib.optionals pkgs.stdenv.hostPlatform.isLinux [
                libX11
                libXtst
              ];
            env.RUST_SRC_PATH = "${rustToolchain}/lib/rustlib/src/rust/library";
          };
        }
      );
      homeManagerModules.default = import ./nix/hm-module.nix self;
    };
}
