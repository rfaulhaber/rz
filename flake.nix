{
  description = "Rust flake template using rust-overlay and flake-parts.";

  inputs = {
    flake-parts.url = "github:hercules-ci/flake-parts";
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
    rust-overlay = {
      url = "github:oxalica/rust-overlay";
      inputs.nixpkgs.follows = "nixpkgs";
    };
  };

  outputs = inputs @ {
    self,
    flake-parts,
    ...
  }: let
    projectName = "rz";
  in
    flake-parts.lib.mkFlake {inherit inputs;} {
      imports = [];
      flake.overlays.rustOverlay = inputs.rust-overlay.overlays.default;
      systems = [
        "x86_64-linux"
        "x86_64-darwin"
        "aarch64-darwin"
        "aarch64-linux"
      ];

      perSystem = {
        config,
        self',
        inputs',
        pkgs,
        system,
        ...
      }: {
        _module.args.pkgs = import inputs.nixpkgs {
          inherit system;
          overlays = [
            self.overlays.rustOverlay
          ];
        };

        formatter = pkgs.alejandra;

        packages = let
          # The compiler in nixpkgs lags behind stable, which CI and the dev
          # shell follow.
          toolchain = pkgs.rust-bin.stable.latest.minimal;
          rustPlatform = pkgs.makeRustPlatform {
            cargo = toolchain;
            rustc = toolchain;
          };
          # Compared with `rz` in tests/external_tools.rs.
          testTools = with pkgs; [bzip2 gzip p7zip unzip xz zip zstd];
          buildRz = features:
            rustPlatform.buildRustPackage {
              buildFeatures = features;
              pname = projectName;
              version = let file = builtins.fromTOML (builtins.readFile ./Cargo.toml); in file.package.version;
              src = ./.;
              cargoLock.lockFile = ./Cargo.lock;
              nativeBuildInputs = [pkgs.pkg-config];
              buildInputs = [pkgs.zstd];
              nativeCheckInputs = testTools;
              env.RZ_REQUIRE_TOOLS = "1";
            };
          features = ["xz2" "bzip2" "zstd"];
          combinations = list:
            if list == []
            then [[]]
            else let
              rest = combinations (builtins.tail list);
              x = builtins.head list;
            in
              rest ++ map (combo: [x] ++ combo) rest;
          packageCombinations = builtins.filter (c: c != []) (combinations features);
          mkName = combo: "with-" + builtins.concatStringsSep "-" combo;
          mkAttrs = combo: {
            name = mkName combo;
            value = buildRz combo;
          };
          featurePackages = builtins.listToAttrs (map mkAttrs packageCombinations);
        in
          {
            default = buildRz [];
          }
          // featurePackages;
        devShells.default = pkgs.mkShell {
          packages = with pkgs; [
            rust-bin.stable.latest.default
            rust-analyzer
            cargo-nextest
            cargo-release
            p7zip
            unzip
            zip
            zstd
          ];
        };
      };

      flake = {};
    };
}
