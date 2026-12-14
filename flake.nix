{
  description = "Forn lightweight GPU-accelerated Wayland terminal (Rust + libghostty-vt + Lua)";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs?rev=78cc855faf4382e44b781c23bf9f456b924ef0e2";
    flake-utils.url = "github:numtide/flake-utils";
    nixgl.url = "github:nix-community/nixGL";
    rust-overlay = {
      url = "github:oxalica/rust-overlay";
      inputs.nixpkgs.follows = "nixpkgs";
    };
    # Exact vt-1.0.2 commit matching libghostty-rs and hexe.
    ghostty.url = "github:ghostty-org/ghostty/573c4a21e02311ae87844af26b6a7a179f82858e";
  };

  outputs =
    {
      self,
      nixpkgs,
      flake-utils,
      nixgl,
      rust-overlay,
      ghostty,
      ...
    }:
    flake-utils.lib.eachSystem [ "x86_64-linux" "aarch64-linux" ] (
      system:
      let
        overlays = [
          (import rust-overlay)
          # Compatibility shim for nixGL against newer nixpkgs xorg layout (same as hexe).
          (final: prev: {
            xorg = prev.xorg // {
              libX11 = final.libx11;
              libxcb = final.libxcb;
              libxshmfence = final.libxshmfence;
            };
          })
        ];

        pkgs = import nixpkgs {
          inherit system overlays;
          config = {
            allowUnfree = true;
          };
        };

        rustToolchain = pkgs.rust-bin.stable."1.100.0".default.override {
          extensions = [
            "rust-src"
            "clippy"
            "rustfmt"
            "rust-analyzer"
          ];
        };

        rustPlatform = pkgs.makeRustPlatform {
          cargo = rustToolchain;
          rustc = rustToolchain;
        };

        ghosttyLib = ghostty.packages.${system}.libghostty-vt;

        # Native Wayland + Vulkan runtime libraries only (no X11 linked into forn).
        guiLibs = with pkgs; [
          wayland
          libxkbcommon
          vulkan-loader
          libglvnd
        ];

        # Extra libs needed only at dlopen time by proprietary host NVIDIA Vulkan ICD.
        nvidiaIcdDeps = with pkgs; [
          libx11
          libxext
          libxcb
          wayland
          vulkan-loader
          libglvnd
        ];

        nixglPkgs = import "${nixgl}/default.nix" { inherit pkgs; };
        mesaLvpIcd = "${pkgs.mesa}/share/vulkan/icd.d/lvp_icd.${pkgs.stdenv.hostPlatform.parsed.cpu.name}.json";

        # Pure, instant Vulkan wrapper:
        # - FORN_SOFTWARE_VULKAN=1: forces Mesa Lavapipe (best reliability over waypipe/SSH).
        # - On NixOS (/run/opengl-driver): runs directly.
        # - On non-NixOS with host NVIDIA Vulkan ICD: links only host lib*nvidia* libs
        #   (avoiding host libc/glibc conflicts) alongside Nix Vulkan/Wayland libs + Lavapipe fallback.
        # - On non-NixOS Intel/AMD: delegates to nixVulkanIntel.
        nixVulkan = pkgs.writeShellScriptBin "nixVulkan" ''
          set -euo pipefail
          if [ "''${FORN_SOFTWARE_VULKAN:-0}" = "1" ]; then
            export VK_DRIVER_FILES="${mesaLvpIcd}"
            export VK_ICD_FILENAMES="${mesaLvpIcd}"
            export LD_LIBRARY_PATH="${pkgs.lib.makeLibraryPath guiLibs}''${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"
            exec "$@"
          fi

          if [ -d /run/opengl-driver/lib ]; then
            export LD_LIBRARY_PATH="/run/opengl-driver/lib''${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"
            exec "$@"
          fi

          if [ -f /usr/share/vulkan/icd.d/nvidia_icd.json ]; then
            cache_dir="''${XDG_CACHE_HOME:-$HOME/.cache}/forn-nvidia-vk"
            mkdir -p "$cache_dir"
            rm -f "$cache_dir"/lib*.so*
            for dir in /usr/lib/x86_64-linux-gnu /usr/lib/aarch64-linux-gnu /usr/lib64 /usr/lib; do
              [ -d "$dir" ] || continue
              for lib in "$dir"/libGLX_nvidia.so* "$dir"/libnvidia-*.so* "$dir"/libEGL_nvidia.so*; do
                [ -e "$lib" ] && ln -sf "$lib" "$cache_dir/"
              done
            done
            export VK_DRIVER_FILES="/usr/share/vulkan/icd.d/nvidia_icd.json:${mesaLvpIcd}"
            export VK_ICD_FILENAMES="/usr/share/vulkan/icd.d/nvidia_icd.json:${mesaLvpIcd}"
            export LD_LIBRARY_PATH="${pkgs.lib.makeLibraryPath nvidiaIcdDeps}:$cache_dir''${LD_LIBRARY_PATH:+:$LD_LIBRARY_PATH}"
            exec "$@"
          fi

          exec "${nixglPkgs.nixVulkanIntel}/bin/nixVulkanIntel" "$@"
        '';

        forn = rustPlatform.buildRustPackage {
          pname = "forn";
          version = "0.1.0";
          src = pkgs.lib.cleanSource ./.;
          cargoLock = {
            lockFile = ./Cargo.lock;
            allowBuiltinFetchGit = true;
          };

          nativeBuildInputs = [
            pkgs.pkg-config
            pkgs.clang
            pkgs.mold
            pkgs.copyDesktopItems
          ];

          buildInputs = [ ghosttyLib ] ++ guiLibs;

          desktopItems = [
            (pkgs.makeDesktopItem {
              name = "forn";
              desktopName = "forn";
              genericName = "Terminal emulator";
              comment = "Lightweight GPU-accelerated native Wayland terminal";
              exec = "forn";
              icon = "utilities-terminal";
              terminal = false;
              type = "Application";
              categories = [
                "System"
                "TerminalEmulator"
              ];
              keywords = [
                "terminal"
                "shell"
                "console"
                "wayland"
              ];
              startupWMClass = "forn";
            })
          ];

          # wgpu (ash) loads libvulkan.so.1 via dlopen rather than DT_NEEDED, so
          # Nix's shrinkRpath strips vulkan-loader from RUNPATH during fixupPhase.
          # Re-add it after fixup so nix build / nix run works on NixOS without a wrapper.
          postFixup = ''
            patchelf --add-rpath "${pkgs.lib.makeLibraryPath [ pkgs.vulkan-loader ]}" "$out/bin/forn"
          '';

          meta = {
            description = "Lightweight GPU-accelerated native Wayland terminal with libghostty-vt and Lua";
            mainProgram = "forn";
            platforms = [
              "x86_64-linux"
              "aarch64-linux"
            ];
          };
        };
      in
      {
        packages = {
          inherit forn;
          default = forn;
        };

        apps = {
          forn = {
            type = "app";
            program = "${forn}/bin/forn";
            meta.description = "Run Forn terminal";
          };
          default = self.apps.${system}.forn;
        };

        devShells.default = pkgs.mkShell {
          packages =
            [
              rustToolchain
              pkgs.clang
              pkgs.mold
              pkgs.pkg-config
              ghosttyLib

              nixVulkan
              nixglPkgs.nixGLIntel
              nixglPkgs.nixVulkanIntel
            ]
            ++ guiLibs;

          LD_LIBRARY_PATH = pkgs.lib.makeLibraryPath guiLibs;
          RUSTFLAGS = "-C link-arg=-fuse-ld=mold";
          WGPU_VALIDATION = "0";
          WGPU_DEBUG = "0";
        };
      }
    );
}
