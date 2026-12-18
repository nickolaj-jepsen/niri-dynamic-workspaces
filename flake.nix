{
  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixpkgs-unstable";
    flake-parts.url = "github:hercules-ci/flake-parts";
    home-manager.url = "github:nix-community/home-manager";
    home-manager.inputs.nixpkgs.follows = "nixpkgs";
    niri-flake.url = "github:sodiboo/niri-flake";
    niri-flake.inputs.nixpkgs.follows = "nixpkgs";
    # Only the `umbriel` dev shell uses it, for e2e/test-umbriel.sh.
    umbriel.url = "github:noctalia-dev/umbriel/v1.1.0";
    umbriel.inputs.nixpkgs.follows = "nixpkgs";
    umbriel.inputs.xdg-desktop-portal-umbriel.inputs.nixpkgs.follows = "nixpkgs";
  };

  outputs = inputs:
    inputs.flake-parts.lib.mkFlake { inherit inputs; } {
      systems = [ "x86_64-linux" "aarch64-linux" ];

      imports = [
        ./nix/package.nix
        ./nix/devshell.nix
        ./nix/hm-module.nix
        ./nix/vm.nix
        ./nix/checks.nix
      ];
    };
}
