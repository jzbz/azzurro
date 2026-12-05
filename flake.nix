{
  description = "Open-source controller for BluOS players";

  inputs.nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";

  outputs =
    { self, nixpkgs }:
    let
      systems = [
        "x86_64-linux"
        "aarch64-linux"
      ];
      forAllSystems = f: nixpkgs.lib.genAttrs systems (system: f nixpkgs.legacyPackages.${system});

      cargoToml = nixpkgs.lib.importTOML ./Cargo.toml;

      runtimeLibsFor =
        pkgs: with pkgs; [
          fontconfig
          libGL
          libx11
          libxcursor
          libxi
          libxkbcommon
          libxrandr
          vulkan-loader
          wayland
        ];

      mkAzzurro =
        pkgs:
        let
          inherit (pkgs) lib;
          runtimeLibs = runtimeLibsFor pkgs;
        in
        pkgs.rustPlatform.buildRustPackage {
          pname = "azzurro";
          version = cargoToml.workspace.package.version;

          src = self;
          cargoLock.lockFile = ./Cargo.lock;

          cargoBuildFlags = [
            "-p"
            "azzurro-gui"
          ];

          nativeBuildInputs = with pkgs; [
            makeWrapper
            pkg-config
          ];

          buildInputs = [ pkgs.freetype ] ++ runtimeLibs;

          # reqwest's client builder needs a CA bundle; cacert's setup hook exports one.
          nativeCheckInputs = [ pkgs.cacert ];

          postInstall = ''
            install -Dm644 crates/azzurro-gui/desktop/blue.azzurro.Azzurro.desktop \
              $out/share/applications/blue.azzurro.Azzurro.desktop
            install -Dm644 crates/azzurro-gui/desktop/blue.azzurro.Azzurro.metainfo.xml \
              $out/share/metainfo/blue.azzurro.Azzurro.metainfo.xml
            for size in 64 128 256; do
              install -Dm644 "crates/azzurro-gui/desktop/blue.azzurro.Azzurro-''${size}.png" \
                "$out/share/icons/hicolor/''${size}x''${size}/apps/blue.azzurro.Azzurro.png"
            done
            install -Dm644 crates/azzurro-gui/desktop/blue.azzurro.Azzurro.svg \
              $out/share/icons/hicolor/scalable/apps/blue.azzurro.Azzurro.svg
          '';

          postFixup = ''
            wrapProgram $out/bin/azzurro \
              --suffix LD_LIBRARY_PATH : ${lib.makeLibraryPath runtimeLibs}
          '';

          meta = {
            description = "Open-source controller for BluOS players";
            homepage = "https://azzurro.blue/";
            license = lib.licenses.mit;
            mainProgram = "azzurro";
            platforms = lib.platforms.linux;
          };
        };
    in
    {
      packages = forAllSystems (pkgs: rec {
        azzurro = mkAzzurro pkgs;
        default = azzurro;
      });

      overlays.default = final: _prev: {
        azzurro = mkAzzurro final;
      };

      devShells = forAllSystems (pkgs: {
        default = pkgs.mkShell {
          inputsFrom = [ self.packages.${pkgs.stdenv.hostPlatform.system}.azzurro ];
          packages = with pkgs; [
            clippy
            rustfmt
          ];
          env.LD_LIBRARY_PATH = pkgs.lib.makeLibraryPath (runtimeLibsFor pkgs);
        };
      });

      formatter = forAllSystems (pkgs: pkgs.nixfmt);
    };
}
