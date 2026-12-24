# The Chromium Embedded Framework, prebuilt, laid out as the cef crate's build
# script expects in CEF_PATH: the Release libraries and the Resources side by
# side, with the headers and the wrapper's sources.
# The version must match the cef crate's (Cargo.lock: cef-dll-sys).
#
# The official builds, on Spotify's CDN, have no H.264 or AAC, which most DRM
# video (Netflix) needs: only VP9, AV1 and Opus play. So x86_64 uses a build of
# our own with them, attached to this project's GitHub release `cef-<version>`.
#
# For a new version, set it here and in nix/build-cef.yaml, which makes the
# build on a server (TrueNAS, or any with Docker Compose); attach the archive to
# a new release, and set the hash that the build's log ends with.
{
  lib,
  stdenv,
  fetchurl,
  autoPatchelfHook,
  glib,
  nss,
  nspr,
  atk,
  at-spi2-atk,
  at-spi2-core,
  libdrm,
  expat,
  libxkbcommon,
  libgbm,
  gtk3,
  pango,
  cairo,
  alsa-lib,
  dbus,
  cups,
  libGL,
  udev,
  systemdLibs,
  libxcb,
  libx11,
  libxcomposite,
  libxdamage,
  libxext,
  libxfixes,
  libxrandr,
  libxshmfence,
  wayland,
  pipewire,
  libpulseaudio,
  libva,
}:
let
  version = "158.0.7";
  build = "+g8900448+chromium-158.0.8127.108";
  platforms = {
    x86_64-linux = {
      arch = "linux64";
      source = "https://github.com/theaino/uberweb/releases/download/cef-${version}";
      hash = "sha256-UCR9Bgyu30E6dCUOxM2e7uBsRkPw4AnSuXUrXBvkqSM=";
    };
    # The official build.
    aarch64-linux = {
      arch = "linuxarm64";
      source = "https://cef-builds.spotifycdn.com";
      hash = "sha1-NjGSnyUolbWF7QRPpMPuJtHWcn0=";
    };
  };
  platform =
    platforms.${stdenv.hostPlatform.system}
      or (throw "CEF: unsupported system ${stdenv.hostPlatform.system}");
  archive = "cef_binary_${version}${build}_${platform.arch}_minimal";
  # Libraries Chromium loads at runtime rather than links.
  loaded = [
    libGL
    udev
    systemdLibs
    wayland
    pipewire
    libpulseaudio
    libva
  ];
in
stdenv.mkDerivation {
  pname = "cef-binary";
  inherit version;

  src = fetchurl {
    name = "${archive}.tar.bz2";
    url = "${platform.source}/${lib.escapeURL archive}.tar.bz2";
    inherit (platform) hash;
  };

  nativeBuildInputs = [ autoPatchelfHook ];
  buildInputs = [
    glib
    nss
    nspr
    atk
    at-spi2-atk
    at-spi2-core
    libdrm
    expat
    libxkbcommon
    libgbm
    gtk3
    pango
    cairo
    alsa-lib
    dbus
    cups
    libxcb
    libx11
    libxcomposite
    libxdamage
    libxext
    libxfixes
    libxrandr
    libxshmfence
    stdenv.cc.cc
  ]
  ++ loaded;
  runtimeDependencies = loaded;
  # The GPU driver, from NixOS.
  appendRunpaths = [ "/run/opengl-driver/lib" ];

  dontConfigure = true;
  dontBuild = true;
  dontStrip = true;

  installPhase = ''
    runHook preInstall
    mkdir -p $out
    cp -r Release/. $out/
    cp -r Resources/. $out/
    cp -r CMakeLists.txt cmake include libcef_dll CREDITS.html $out/
    # Tells the cef crate which version this is.
    cat > $out/archive.json <<EOF
    {"type": "minimal", "name": "${archive}.tar.bz2", "sha1": "$(sha1sum $src | cut -d ' ' -f 1)"}
    EOF
    runHook postInstall
  '';

  meta = {
    description = "Chromium Embedded Framework, prebuilt";
    homepage = "https://cef-builds.spotifycdn.com/index.html";
    license = lib.licenses.bsd3;
    sourceProvenance = [ lib.sourceTypes.binaryNativeCode ];
    platforms = builtins.attrNames platforms;
  };
}
