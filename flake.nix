{
  description = "maxfetch: CLI and TUI for Linux x86_64";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";

  outputs = { nixpkgs, ... }:
    let
      system = "x86_64-linux";
      pkgs = nixpkgs.legacyPackages.${system};
      maxfetch = pkgs.callPackage ./nix/package.nix { };
    in
    {
      packages.${system} = {
        inherit maxfetch;
        default = maxfetch;
      };
      checks.${system}.version = pkgs.testers.testVersion { package = maxfetch; };
    };
}
