{
  description = "Rholet: local-first coding agent, one process per session";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixpkgs-unstable";

  outputs =
    { self, nixpkgs }:
    let
      inherit (nixpkgs) lib;
      systems = [
        "x86_64-linux"
        "aarch64-linux"
        "aarch64-darwin"
      ];
      forAllSystems = f: lib.genAttrs systems (system: f nixpkgs.legacyPackages.${system});

      rustSource = lib.fileset.toSource {
        root = ./.;
        fileset = lib.fileset.unions [
          ./Cargo.toml
          ./Cargo.lock
          ./rustfmt.toml
          ./LICENSE-APACHE
          ./LICENSE-MIT
          ./about.hbs
          ./about.toml
          ./crates
          ./plugins
          ./sdk
        ];
      };

      # What the tests run next to rh.
      testTools =
        pkgs: with pkgs; [
          git
          procps
          tmux
        ];

      thirdPartyLicenses =
        pkgs:
        pkgs.stdenvNoCC.mkDerivation {
          name = "rholet-third-party-licenses";
          src = rustSource;
          cargoDeps = pkgs.rustPlatform.importCargoLock { lockFile = ./Cargo.lock; };
          nativeBuildInputs = [
            pkgs.cargo
            pkgs.cargo-about
            pkgs.rustPlatform.cargoSetupHook
          ];
          buildPhase = ''
            cargo about generate --offline --locked --fail -m crates/rh/Cargo.toml about.hbs -o $out
            cat $NIX_BUILD_TOP/cargo-vendor-dir/aws-lc-sys-*/aws-lc/LICENSE >> $out
            tar -xOf ${pkgs.musl.src} musl-${pkgs.musl.version}/COPYRIGHT >> $out
          '';
          dontInstall = true;
          dontFixup = true;
        };

      rholet =
        pkgs:
        pkgs.rustPlatform.buildRustPackage {
          pname = "rholet";
          version = (lib.importTOML ./Cargo.toml).workspace.package.version;
          src = rustSource;
          cargoLock.lockFile = ./Cargo.lock;
          nativeBuildInputs = [
            pkgs.buildPackages.cmake
            pkgs.buildPackages.installShellFiles
          ];
          # System libraries would no longer be part of the binary.
          dontCargoUseSystemLibs = true;
          cargoBuildFlags = [ "--package=rh" ];
          doCheck = false;
          postInstall = ''
            install -Dm644 -t $out/share/doc/rholet LICENSE-APACHE LICENSE-MIT
            install -Dm644 ${thirdPartyLicenses pkgs.buildPackages} $out/share/doc/rholet/THIRD-PARTY-LICENSES
          ''
          + lib.optionalString (pkgs.stdenv.buildPlatform.canExecute pkgs.stdenv.hostPlatform) ''
            export HOME=$TMPDIR
            for shell in bash fish zsh; do
              installShellCompletion --cmd rh --$shell <($out/bin/rh completions $shell)
            done
          '';
          postFixup = lib.optionalString pkgs.stdenv.hostPlatform.isDarwin ''
            install_name_tool -change ${pkgs.libiconv}/lib/libiconv.2.dylib /usr/lib/libiconv.2.dylib $out/bin/rh
            if otool -L $out/bin/rh | tail -n +2 | grep ${builtins.storeDir}; then
              echo "rh would not start on a machine without Nix" >&2
              exit 1
            fi
          '';
          meta = {
            description = "Local-first coding agent, one process per session";
            mainProgram = "rh";
          };
        };
    in
    {
      packages = forAllSystems (
        pkgs:
        {
          default = rholet pkgs;
          licenses = thirdPartyLicenses pkgs;
        }
        // lib.optionalAttrs pkgs.stdenv.hostPlatform.isLinux {
          static = rholet pkgs.pkgsStatic;
        }
      );

      checks = forAllSystems (
        pkgs:
        let
          cargoCheck =
            name: command:
            (rholet pkgs).overrideAttrs (old: {
              pname = "rholet-${name}";
              nativeBuildInputs =
                old.nativeBuildInputs
                ++ testTools pkgs
                ++ [
                  pkgs.cacert
                  pkgs.clippy
                  pkgs.rustfmt
                ];
              buildPhase = ''
                export HOME=$TMPDIR
                ${command}
              '';
              installPhase = "touch $out";
              postInstall = "";
              dontFixup = true;
            });
        in
        {
          package = self.packages.${pkgs.stdenv.hostPlatform.system}.default;
          clippy = cargoCheck "clippy" "cargo clippy --workspace --all-targets --offline -- -D warnings";
          fmt = cargoCheck "fmt" "cargo fmt --all --check";
          test = cargoCheck "test" "cargo test --workspace --offline";
          types = pkgs.runCommand "rholet-types" { nativeBuildInputs = [ pkgs.typescript ]; } ''
            tsc -p ${
              lib.fileset.toSource {
                root = ./.;
                fileset = lib.fileset.unions [
                  ./plugins
                  ./sdk
                  ./tsconfig.json
                ];
              }
            }
            touch $out
          '';
        }
      );

      devShells = forAllSystems (pkgs: {
        default = pkgs.mkShell {
          packages =
            testTools pkgs
            ++ (with pkgs; [
              cargo
              clippy
              cmake
              jq
              rust-analyzer
              rustc
              rustfmt
              typescript
            ]);
          RUST_SRC_PATH = "${pkgs.rustPlatform.rustLibSrc}";
        };
      });

      formatter = forAllSystems (pkgs: pkgs.nixfmt);
    };
}
