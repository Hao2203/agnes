{
  description = "Agnes agent CLI";

  inputs = {
    nixpkgs.url = "github:nixos/nixpkgs/nixos-unstable";
    rust-overlay = {
      url = "github:oxalica/rust-overlay";
      inputs.nixpkgs.follows = "nixpkgs";
    };
    crane.url = "github:ipetkov/crane";
  };

  outputs =
    {
      nixpkgs,
      rust-overlay,
      crane,
      ...
    }:
    let
      systems = [
        "x86_64-linux"
        "aarch64-linux"
      ];
      forAllSystems = nixpkgs.lib.genAttrs systems;
      packagesFor =
        system:
        let
          pkgs = import nixpkgs {
            inherit system;
            overlays = [ rust-overlay.overlays.default ];
          };
          rustToolchain = pkgs.rust-bin.stable."1.100.1".default;
          craneLib = (crane.mkLib pkgs).overrideToolchain rustToolchain;
          commonArgs = {
            pname = "agnes";
            version = "0.1.0";

            src = craneLib.cleanCargoSource ./.;

            nativeBuildInputs = [ pkgs.pkg-config ];
            buildInputs = [ pkgs.aws-lc ];

            # Keep the build from saturating every core on small machines.
            CARGO_BUILD_JOBS = "4";
          };
          cargoArtifacts = craneLib.buildDepsOnly commonArgs;
          agnes = craneLib.buildPackage (
            commonArgs
            // {
              inherit cargoArtifacts;
              # Skip tests in the Nix build to avoid a second (debug) compile.
              doCheck = false;
              meta = {
                description = "Agnes agent CLI";
                mainProgram = "agnes";
              };
            }
          );
        in
        {
          inherit agnes;
          default = agnes;
        };
    in
    {
      packages = forAllSystems packagesFor;
    };
}
