# SPDX-License-Identifier: GPL-3.0-or-later
{
  description = "Uniwill Control Center (UCC)";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    flake-utils.url = "github:numtide/flake-utils";

    treefmt-nix = {
      url = "github:numtide/treefmt-nix";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };

  outputs =
    {
      self,
      nixpkgs,
      flake-utils,
      treefmt-nix,
    }:
    let
      overlay = final: _prev: {
        ucc = final.callPackage ./package.nix { src = self; };
      };
    in
    {
      overlays.default = overlay;
      nixosModules.uccd = ./nix/nixos-module.nix;
      nixosModules.default = self.nixosModules.uccd;
    }
    // flake-utils.lib.eachSystem
      [
        "x86_64-linux"
        "aarch64-linux"
      ]
      (
        system:
        let
          pkgs = nixpkgs.legacyPackages.${system};
          ucc = pkgs.callPackage ./package.nix { src = self; };

          treefmtEval = treefmt-nix.lib.evalModule pkgs ./treefmt.nix;
        in
        {
          packages.ucc = ucc;
          packages.default = ucc;

          # `nix fmt`
          formatter = treefmtEval.config.build.wrapper;

          # `nix flake check`
          checks = {
            inherit ucc;
            formatting = treefmtEval.config.build.check self;
          };

          devShells.default = pkgs.mkShell {
            inputsFrom = [ ucc ];

            packages = with pkgs; [
              cmake
              pkg-config

              # Nix lint + format toolbox — matches what CI runs
              deadnix
              nixfmt
              statix
              treefmtEval.config.build.wrapper
            ];
          };
        }
      );
}
