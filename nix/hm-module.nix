# Home Manager module: installs uberweb and writes its config.kdl from Nix.
#
# Options mirror config.example.kdl, under the same names. Every setting
# defaults to null, which leaves it out of the file so uberweb's built-in
# default applies.
self:
{
  config,
  lib,
  pkgs,
  ...
}:
let
  inherit (lib) mkOption types;
  cfg = config.programs.uberweb;

  # KDL v2 rendering.
  # Paths are copied to the store, so a filter list can be ./my-filters.txt.
  str =
    s:
    let
      text = if builtins.isPath s then "${s}" else toString s;
    in
    "\"${lib.escape [ "\\" "\"" ] (lib.replaceStrings [ "\n" "\t" ] [ "\\n" "\\t" ] text)}\"";
  value =
    v:
    if builtins.isBool v then
      (if v then "#true" else "#false")
    else if builtins.isInt v || builtins.isFloat v then
      toString v
    else
      str v;
  indent = lib.concatMapStrings (line: "    ${line}\n");
  # A node: `name arg... key=value... { children }`.
  node =
    name:
    {
      args ? [ ],
      props ? { },
      children ? null,
    }:
    lib.concatStringsSep " " (
      [ name ] ++ map value args ++ lib.mapAttrsToList (k: v: "${k}=${value v}") props
    )
    + (
      if children == null then
        "\n"
      else
        " {\n${indent (lib.splitString "\n" (lib.removeSuffix "\n" (lib.concatStrings children)))}}\n"
    );
  # Leaves a setting out when it is null.
  opt = v: f: lib.optional (v != null) (f v);

  s = cfg.settings;
  colors = c: lib.filterAttrs (_: v: v != null) { inherit (c) background text; };
  rendered = lib.concatStrings (
    opt s.homepage (v: node "homepage" { args = [ v ]; })
    ++ opt s.search (v: node "search" { args = [ v ]; })
    ++ opt s.zoom (v: node "zoom" { args = [ v ]; })
    ++ opt s.color-scheme (v: node "color-scheme" { args = [ v ]; })
    ++ opt s.ephemeral (v: node "ephemeral" { args = [ v ]; })
    ++ opt s.history-limit (v: node "history-limit" { args = [ v ]; })
    ++ opt s.autofill (v: node "autofill" { args = [ v ]; })
    ++ opt s.http-hosts (v: node "http-hosts" { args = v; })
    ++ opt s.scroll-zoom (v: node "scroll-zoom" { args = lib.optional (v != false) v; })
    ++ opt s.select-on-focus (v: node "select-on-focus" { args = v; })
    ++ lib.optional (s.find.match != null || s.find.current != null) (
      node "find" {
        children =
          opt s.find.match (c: node "match" { props = colors c; })
          ++ opt s.find.current (c: node "current" { props = colors c; });
      }
    )
    ++ (
      let
        children =
          opt s.buttons.start (v: node "start" { args = v; }) ++ opt s.buttons.end (v: node "end" { args = v; });
      in
      lib.optional (children != [ ]) (node "buttons" { inherit children; })
    )
    ++ opt s.cookies (v: node "cookies" { args = [ v ]; })
    ++ opt s.downloads (v: node "downloads" { args = [ v ]; })
    ++ (
      let
        e = s.engine;
        children =
          opt e.default (v: node "default" { args = [ v ]; })
          ++ opt e.drm-switch (v: node "drm-switch" { args = [ v ]; })
          ++ opt e.sites (
            v: node "sites" { children = lib.mapAttrsToList (host: engine: node (str host) { args = [ engine ]; }) v; }
          )
          ++ opt e.widevine (v: node "widevine" { args = [ v ]; });
      in
      lib.optional (children != [ ]) (node "engine" { inherit children; })
    )
    ++ (
      let
        a = s.adblock;
        children =
          opt a.enabled (v: node "enabled" { args = [ v ]; })
          ++ opt a.lists (v: node "lists" { children = map (l: str l + "\n") v; })
          ++ opt a.allow (v: node "allow" { children = map (h: str h + "\n") v; })
          ++ opt a.update-days (v: node "update-days" { args = [ v ]; });
      in
      lib.optional (children != [ ]) (node "adblock" { inherit children; })
    )
    ++ (
      let
        b = s.bitwarden;
        children =
          opt b.enabled (v: node "enabled" { args = [ v ]; })
          ++ opt b.command (v: node "command" { args = [ v ]; })
          ++ opt b.hint (v: node "hint" { args = [ v ]; })
          ++ opt b.email (v: node "email" { args = [ v ]; })
          ++ opt b.server (v: node "server" { args = [ v ]; })
          ++ opt b.add-site (v: node "add-site" { args = [ v ]; })
          ++ opt b.sync-minutes (v: node "sync-minutes" { args = [ v ]; });
      in
      lib.optional (children != [ ]) (node "bitwarden" { inherit children; })
    )
    ++ lib.optional (s.permissions != { }) (
      node "permissions" {
        children = lib.mapAttrsToList (
          host: answers: node (str host) { props = lib.filterAttrs (_: v: v != null) answers; }
        ) s.permissions;
      }
    )
    ++ lib.optional (s.keys != { }) (
      node "keys" { children = lib.mapAttrsToList (action: keys: node action { args = keys; }) s.keys; }
    )
  );

  nullOr =
    t: description:
    mkOption {
      type = types.nullOr t;
      default = null;
      inherit description;
    };
  colorsType = types.submodule {
    options = {
      background = nullOr types.str "Background color, in CSS syntax.";
      text = nullOr types.str "Text color, in CSS syntax.";
    };
  };
  answer = types.enum [
    "allow"
    "deny"
  ];
in
{
  options.programs.uberweb = {
    enable = lib.mkEnableOption "uberweb, a minimal web browser";

    package = mkOption {
      type = types.package;
      default = self.packages.${pkgs.stdenv.hostPlatform.system}.default;
      defaultText = lib.literalExpression "uberweb.packages.\${system}.default";
      description = "The uberweb package to install.";
    };

    settings = {
      homepage = nullOr types.str "Opened at startup when no URL is given, and in new tabs.";
      search = nullOr types.str "Search URL for address-bar text that isn't a URL; `{}` becomes the search terms.";
      zoom = nullOr types.number "Page zoom for new tabs; 1.0 is 100%.";
      color-scheme = nullOr (types.enum [
        "system"
        "light"
        "dark"
      ]) "Light, dark or the system's colors, for the browser and for pages that support both.";
      ephemeral = nullOr types.bool "Keep cookies, site storage, cache and history only until the browser closes.";
      history-limit = nullOr types.ints.unsigned "Most visited pages kept for address-bar suggestions; 0 keeps no history.";
      autofill = nullOr types.bool "Complete the address being typed with the best matching visited page.";
      http-hosts = nullOr (types.listOf types.str) "Hosts that typed addresses open with http:// rather than https://: names, \"*.\" suffixes, IP addresses or CIDR networks. Replaces the default of this machine and the local network; [ ] opens everything with https://.";
      scroll-zoom = nullOr (types.either (types.enum [ false ]) types.str) ''
        Modifiers that make scrolling zoom, in GTK syntax like `"<Control><Shift>"`;
        `false` turns it off.
      '';
      select-on-focus = nullOr (types.listOf (
        types.enum [
          "address"
          "find"
        ]
      )) "Text fields that select all their text when focused; `[ ]` turns it off.";
      find = {
        match = nullOr colorsType "Highlight of every find-in-page match.";
        current = nullOr colorsType "Highlight of the match Next and Previous are at.";
      };
      buttons = {
        start = nullOr (types.listOf types.str) ''
          The header bar's buttons left of the tabs, from left to right. See
          config.example.kdl for the names; `[ ]` for none.
        '';
        end = nullOr (types.listOf types.str) ''
          The header bar's buttons right of the tabs, from left to right, like
          `[ "switch-engine" "new-tab" "menu" ]`; `[ ]` for none.
        '';
      };
      cookies = nullOr (types.enum [
        "always"
        "no-third-party"
        "never"
      ]) "Which cookies sites may set.";
      downloads = nullOr types.str "Folder downloads are saved to: an absolute path, or one starting with `~/`.";
      engine =
        let
          engineType = types.enum [
            "webkit"
            "chromium"
          ];
        in
        {
          default = nullOr engineType "The engine for sites nothing else picks one for.";
          drm-switch = nullOr types.bool ''
            Whether a WebKit tab switches to Chromium when its page goes to play
            DRM video, and the site is remembered for Chromium.
          '';
          sites = nullOr (types.attrsOf engineType) ''
            Sites, subdomains included, that always open with an engine, like
            `{ "netflix.com" = "chromium"; }`. The longest match wins.
          '';
          widevine = nullOr (types.either types.str types.path) ''
            The Widevine CDM folder, in Chrome's layout. The package has its own.
          '';
        };
      adblock = {
        enabled = nullOr types.bool "Whether to block ads and trackers.";
        lists = nullOr (types.listOf (types.either types.str types.path)) ''
          Filter lists: http(s) URLs, absolute paths or paths starting with `~/`.
          Nix paths and derivations work too. Setting this replaces the default lists.
        '';
        allow = nullOr (types.listOf types.str) "Sites where nothing is blocked, subdomains included.";
        update-days = nullOr types.ints.positive "Days after which lists from the web are downloaded again.";
      };
      bitwarden = {
        enabled = nullOr types.bool "Whether `fill-login` and `fill-totp` fill from Bitwarden, through bw.";
        command = nullOr (types.either types.str types.path) ''
          The bw executable: a name looked up in `PATH`, or a path, like
          `lib.getExe pkgs.bitwarden-cli`.
        '';
        hint = nullOr types.bool "Whether a toast tells when a page's login form or 2FA code field can be filled from the unlocked vault.";
        email = nullOr types.str "The Bitwarden account to log in to; asked for when not set.";
        add-site = nullOr types.bool "Whether the login picker's switch to add the site to the picked login starts on.";
        sync-minutes = nullOr types.ints.unsigned "Minutes between syncs while the vault is unlocked; 0 for none.";
        server = nullOr types.str ''
          The server to log in to when not bitwarden.com, like
          `https://vault.bitwarden.eu` or a self-hosted one.
        '';
      };
      permissions = mkOption {
        type = types.attrsOf (
          types.submodule {
            options = lib.genAttrs [
              "camera"
              "microphone"
              "screen"
              "location"
              "notifications"
            ] (p: nullOr answer "Answer to ${p} requests from this host.");
          }
        );
        default = { };
        example = {
          "meet.jit.si" = {
            camera = "allow";
            microphone = "allow";
          };
        };
        description = "Answers to site permission requests, by host. Unanswered requests are asked once, and the answer is kept in permissions.tsv in the data folder.";
      };
      keys = mkOption {
        type = types.attrsOf (types.listOf types.str);
        default = { };
        example = {
          back = [
            "<Alt>Left"
            "Button8"
          ];
          stop = [ "Escape" ];
          mute = [ ];
        };
        description = ''
          Bindings by action, as GTK accelerators or `"<modifiers>Button<n>"`.
          Unlisted actions keep their defaults; `[ ]` unbinds one. See
          config.example.kdl for the actions.
        '';
      };
    };

    extraConfig = mkOption {
      type = types.lines;
      default = "";
      description = "KDL appended to the generated config.kdl.";
    };

    defaultBrowser = mkOption {
      type = types.bool;
      default = false;
      description = "Whether to make uberweb the default browser for web links and HTML files.";
    };
  };

  config = lib.mkIf cfg.enable {
    home.packages = [ cfg.package ];

    xdg.configFile."uberweb/config.kdl" = lib.mkIf (rendered != "" || cfg.extraConfig != "") {
      text = rendered + cfg.extraConfig;
    };

    xdg.mimeApps = lib.mkIf cfg.defaultBrowser {
      enable = true;
      defaultApplications = lib.genAttrs [
        "x-scheme-handler/http"
        "x-scheme-handler/https"
        "text/html"
        "application/xhtml+xml"
      ] (_: "dev.uberweb.Uberweb.desktop");
    };
  };
}
