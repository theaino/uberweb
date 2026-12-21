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
      forAllSystems = f: nixpkgs.lib.genAttrs systems (system: f nixpkgs.legacyPackages.${system});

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
          ];
          buildInputs = buildInputsFor pkgs;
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
          postInstall = ''
            mkdir -p $out/lib/uberweb
            mv $out/lib/libuberweb_webext.so $out/lib/uberweb/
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
          nativeBuildInputs = with pkgs; [ pkg-config ];
          buildInputs = buildInputsFor pkgs;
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
