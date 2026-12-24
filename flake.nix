{
  description = "uberweb";

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/nixos-unstable";
  };

  outputs =
    { self, nixpkgs }:
    let
      # WebKitGTK is Linux-only.
      systems = [
        "x86_64-linux"
        "aarch64-linux"
      ];
      forAllSystems =
        f:
        nixpkgs.lib.genAttrs systems (
          system:
          f (
            import nixpkgs {
              inherit system;
              # Widevine, which Chromium tabs play DRM video with, isn't free.
              config.allowUnfreePredicate = pkg: nixpkgs.lib.getName pkg == "widevine-cdm";
            }
          )
        );

      # What the Chromium engine is built with and finds at runtime: CEF, and
      # the Widevine CDM in Chrome's layout.
      chromiumEnv = pkgs: {
        CEF_PATH = "${pkgs.callPackage ./nix/cef.nix { }}";
        UBERWEB_WIDEVINE = "${pkgs.widevine-cdm}/share/google/chrome/WidevineCdm";
      };

      buildInputsFor =
        pkgs: with pkgs; [
          webkitgtk_6_0
          gtk4
          libadwaita
          libsoup_3
          glib-networking # TLS for https pages
          gsettings-desktop-schemas # settings read by GTK dialogs
          # Audio and video. WebKit loads these at runtime; their setup hook
          # puts them on GST_PLUGIN_SYSTEM_PATH_1_0.
          gst_all_1.gstreamer
          gst_all_1.gst-plugins-base # appsink, playback
          gst_all_1.gst-plugins-good # autoaudiosink, VP8/VP9, Opus
          gst_all_1.gst-plugins-bad # WebRTC, MSE, AV1
          gst_all_1.gst-libav # H.264, AAC
          pipewire # its GStreamer plugin, which WebKit finds cameras with
        ];
    in
    {
      packages = forAllSystems (pkgs: {
        default = pkgs.rustPlatform.buildRustPackage {
          pname = "uberweb";
          version = "0.1.0";
          src = ./.;
          cargoLock.lockFile = ./Cargo.lock;
          nativeBuildInputs = with pkgs; [
            pkg-config
            wrapGAppsHook4
            copyDesktopItems
            # CEF's C++ wrapper library, built by the cef crate.
            cmake
            ninja
          ];
          # cmake and ninja are only for the cef crate, not the package itself.
          dontUseCmakeConfigure = true;
          dontUseNinjaBuild = true;
          dontUseNinjaInstall = true;
          dontUseNinjaCheck = true;
          # aws-lc: the cef crate's CEF downloader, unused with CEF_PATH set,
          # still builds rustls, which nixpkgs builds against the system's.
          buildInputs = buildInputsFor pkgs ++ [ pkgs.aws-lc ];
          env = chromiumEnv pkgs;
          # Named after the application id, so desktops match windows to it.
          desktopItems = [
            (pkgs.makeDesktopItem {
              name = "dev.uberweb.Uberweb";
              desktopName = "uberweb";
              genericName = "Web Browser";
              exec = "uberweb %U";
              icon = "web-browser";
              categories = [
                "Network"
                "WebBrowser"
              ];
              mimeTypes = [
                "text/html"
                "application/xhtml+xml"
                "x-scheme-handler/http"
                "x-scheme-handler/https"
              ];
              startupWMClass = "dev.uberweb.Uberweb";
            })
          ];
          # The web process extension, where uberweb looks for it: in
          # lib/uberweb beside bin, apart from other libraries, as WebKit
          # loads every library in that folder.
          #
          # The cef crate copies CEF's libraries and chrome-sandbox next to
          # the build, so the install has them too: uberweb uses CEF's own,
          # in its store path, instead.
          postInstall = ''
            mkdir -p $out/lib/uberweb
            mv $out/lib/libuberweb_webext.so $out/lib/uberweb/
            rm $out/lib/libcef.so $out/lib/libvk_swiftshader.so $out/lib/libvulkan.so.1
            rm $out/bin/chrome-sandbox
          '';
          meta = {
            description = "A minimal web browser configured by one KDL file";
            license = pkgs.lib.licenses.asl20;
            mainProgram = "uberweb";
            platforms = systems;
          };
        };
      });

      overlays.default = final: _prev: {
        uberweb = self.packages.${final.stdenv.hostPlatform.system}.default;
      };

      # programs.uberweb: installs uberweb and writes config.kdl from Nix.
      homeModules.default = import ./nix/hm-module.nix self;

      devShells = forAllSystems (pkgs: {
        default = pkgs.mkShell {
          nativeBuildInputs = with pkgs; [
            pkg-config
            cmake
            ninja
          ];
          buildInputs = buildInputsFor pkgs;
          inherit (chromiumEnv pkgs) CEF_PATH UBERWEB_WIDEVINE;
          packages = with pkgs; [
            cargo
            rustc
            clippy
            rustfmt
            rust-analyzer
          ];
          RUST_SRC_PATH = "${pkgs.rustPlatform.rustLibSrc}";
          GIO_EXTRA_MODULES = "${pkgs.glib-networking}/lib/gio/modules";
          # GSettings schemas, which wrapGAppsHook4 provides for the package.
          # Without them GTK aborts when opening a file chooser, e.g. when
          # printing to a file.
          shellHook = ''
            export XDG_DATA_DIRS="${pkgs.gsettings-desktop-schemas}/share/gsettings-schemas/${pkgs.gsettings-desktop-schemas.name}:${pkgs.gtk4}/share/gsettings-schemas/${pkgs.gtk4.name}''${XDG_DATA_DIRS:+:$XDG_DATA_DIRS}"
          '';
        };
      });

      formatter = forAllSystems (pkgs: pkgs.nixfmt);
    };
}
