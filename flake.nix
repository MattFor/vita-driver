{
  description = "Drive, command line and daemon for a modded PlayStation Vita";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";

  outputs =
    { self, nixpkgs }:
    let
      forAllSystems = nixpkgs.lib.genAttrs [ "x86_64-linux" "aarch64-linux" ];
    in
    {
      packages = forAllSystems (system: rec {
        vita-driver = nixpkgs.legacyPackages.${system}.callPackage ./packaging/nix/package.nix { src = self; };
        default = vita-driver;
      });
    };
}
