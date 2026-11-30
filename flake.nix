{
  description = "FreeTube history, playlists, subscriptions and settings synced through a self-hosted server";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-26.05";

  outputs =
    { self, nixpkgs }:
    let
      systems = [
        "x86_64-linux"
        "aarch64-linux"
      ];
      forAll = f: nixpkgs.lib.genAttrs systems (system: f nixpkgs.legacyPackages.${system});
    in
    {
      packages = forAll (pkgs: {
        default = pkgs.callPackage ./nix/package.nix { };
      });

      homeManagerModules.default = import ./nix/module.nix self;

      formatter = forAll (pkgs: pkgs.nixfmt);
    };
}
