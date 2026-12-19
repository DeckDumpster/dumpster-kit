{
  description = "dev shell for the tools this repo's pins and check rows name";
  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixpkgs-unstable";
  inputs.rust-overlay.url = "github:oxalica/rust-overlay";
  inputs.rust-overlay.inputs.nixpkgs.follows = "nixpkgs";

  outputs = { self, nixpkgs, rust-overlay }:
    let
      system = "x86_64-linux";
      pkgs = import nixpkgs { inherit system; overlays = [ rust-overlay.overlays.default ]; };
    in {
      devShells.${system}.default = pkgs.mkShell {
        packages = [
          (pkgs.rust-bin.fromRustupToolchainFile ./rust-toolchain.toml)
        ];
        # `work checks` runs rows without NIX_BUILD_TOP, which the cc wrapper's
        # purity check reads unguarded: with enforcement on, every link fails.
        NIX_ENFORCE_PURITY = 0;
      };
    };
}
