{
    inputs = {
        nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
        flake-utils.url = "github:numtide/flake-utils";
        rust-overlay = {
            url = "github:oxalica/rust-overlay";
            inputs.nixpkgs.follows = "nixpkgs";
        };
        crane.url = "github:ipetkov/crane";
    };

    outputs =
        {
            self,
            nixpkgs,
            flake-utils,
            rust-overlay,
            crane,
            ...
        }:
        flake-utils.lib.eachDefaultSystem (
            system:
            let
                pkgs = nixpkgs.legacyPackages.${system};
                inherit (pkgs) lib;
                rust-bin = rust-overlay.lib.mkRustBin { } pkgs;
                rust' = rust-bin.fromRustupToolchainFile ./rust-toolchain.toml;
                craneLib = (crane.mkLib pkgs).overrideToolchain (_: rust');
                stdenvSelector =
                    p: if p.stdenv.hostPlatform.isElf then p.stdenvAdapters.useMoldLinker p.stdenv else p.stdenv;
                commonArgs = {
                    src = lib.cleanSourceWith {
                        src = lib.cleanSource ./.;
                        filter =
                            path: type:
                            (lib.hasInfix "/src/prompts/" path && lib.hasSuffix ".txt" path)
                            || lib.hasInfix "/tests/fixtures/" path
                            || craneLib.filterCargoSources path type;
                        name = "source";
                    };
                    strictDeps = true;
                    cargoExtraArgs = "--locked";
                    stdenv = stdenvSelector;
                };
                cargoArtifacts = craneLib.buildDepsOnly commonArgs;
                support-agent = craneLib.buildPackage (
                    commonArgs
                    // {
                        inherit cargoArtifacts;
                        nativeBuildInputs = [ pkgs.makeWrapper ];
                        # reqwest refuses to build a client in the sandbox without a CA bundle, which fails the tests.
                        SSL_CERT_FILE = "${pkgs.cacert}/etc/ssl/certs/ca-bundle.crt";
                        postInstall = ''
                            wrapProgram $out/bin/support-agent \
                                --prefix PATH : ${lib.makeBinPath [ pkgs.ffmpeg-headless pkgs.gitMinimal ]}
                        '';
                        meta.mainProgram = "support-agent";
                    }
                );
            in
            {
                packages = {
                    default = self.packages.${system}.support-agent;
                    inherit support-agent;
                };
                devShells.default =
                    craneLib.devShell.override { mkShell = pkgs.mkShell.override { stdenv = stdenvSelector pkgs; }; }
                        { };
            }
        );
}
