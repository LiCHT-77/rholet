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
          ./LICENSE-APACHE
          ./LICENSE-MIT
          ./about.hbs
          ./about.toml
          ./crates
          ./plugins
          ./sdk
        ];
      };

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

      bigCodeAnalysis =
        pkgs:
        pkgs.rustPlatform.buildRustPackage rec {
          pname = "big-code-analysis-cli";
          version = "2.7.0";
          src = pkgs.fetchCrate {
            inherit pname version;
            hash = "sha256-L23xlSl5PkDhLt3DPOQ+/JCd4t2AW4l/Vs6gpOUY7OA=";
          };
          cargoHash = "sha256-bFOjr6V+ipPr29iNe3K7We0GB6nUXoqcDDy3ngxNeas=";
          doCheck = false;
          meta.mainProgram = "bca";
        };

      mutantsInDiff =
        pkgs:
        pkgs.writeShellApplication {
          name = "mutants-in-diff";
          runtimeInputs = lib.optional pkgs.stdenv.hostPlatform.isLinux pkgs.mold;
          text = ''
            base=''${1:-origin/main}
            work=$(mktemp -d)
            trap 'rm -rf "$work"' EXIT
            diff=$work/diff
            # A copy of the index, so that new files count without being staged.
            cp "$(git rev-parse --git-path index)" "$work/index"
            GIT_INDEX_FILE=$work/index git add --intent-to-add -- ':/*.rs'
            GIT_INDEX_FILE=$work/index git diff --no-ext-diff --no-color --src-prefix=a/ --dst-prefix=b/ \
              "$(git merge-base "$base" HEAD)" > "$diff"
            CARGO_TARGET_DIR=$(git rev-parse --show-toplevel)/target/mutants-in-diff
            export CARGO_TARGET_DIR
          ''
          + lib.optionalString pkgs.stdenv.hostPlatform.isLinux ''
            export RUSTFLAGS="-C link-arg=-fuse-ld=mold"
          ''
          + ''
            cargo mutants --in-diff "$diff" "''${@:2}"
          '';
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

      devShells = forAllSystems (pkgs: {
        default = pkgs.mkShell {
          packages = with pkgs; [
            git
            procps
            tmux
            cargo
            cargo-mutants
            cargo-nextest
            (bigCodeAnalysis pkgs)
            (mutantsInDiff pkgs)
            clippy
            cmake
            hk
            jq
            rust-analyzer
            rustc
            rustfmt
            typescript
          ];
          RUST_SRC_PATH = "${pkgs.rustPlatform.rustLibSrc}";
        };
      });

      formatter = forAllSystems (pkgs: pkgs.nixfmt);
    };
}
