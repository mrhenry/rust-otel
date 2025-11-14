{
  inputs = {
    nixpkgs.url = "github:nixos/nixpkgs/nixos-24.11";
    flake-utils.url = "github:numtide/flake-utils";
    devshell.url = "github:numtide/devshell";
    rust-overlay.url = "github:oxalica/rust-overlay";
    crane.url = "github:ipetkov/crane";
  };

  outputs = { self, nixpkgs, flake-utils, devshell, rust-overlay, crane }:
    (flake-utils.lib.eachSystem [ "x86_64-linux" "aarch64-linux" ] (system:
      let
        pkgs = import nixpkgs {
          system = system;
          overlays = [
            devshell.overlays.default
            (import rust-overlay)
          ];
        };
      in
      {
        devShells.default = pkgs.callPackage .github/devenv/default.nix { };
      }));
}
