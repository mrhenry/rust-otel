# This is your devenv configuration
{ pkgs, ... }:
pkgs.devshell.mkShell (
  { extraModulesPath
  , ...
  }:
  {
    imports = [
      (extraModulesPath + "/language/c.nix")
      (extraModulesPath + "/language/rust.nix")
    ];

    env = [
    ];

    devshell.packages = with pkgs; [
      (rust-bin.stable.latest.default.override {
        extensions = [ "rust-src" "rust-analyzer" ];
      })
    ];

    language.c.compiler = pkgs.gcc;
    language.rust.enableDefaultToolchain = false;

    # C/FFI dependencies
    language.c.includes = [
    ];

    commands = [
    ];
  }
)
