# uberweb

A minimal web browser: GTK4 and libadwaita around two engines, WebKitGTK and
Chromium (through CEF, for DRM video), configured by a single declarative KDL
file.

```sh
nix develop          # or let direnv load the flake
cargo run                              # opens a window on the homepage
cargo run -- example.com "rust traits" # one tab per argument
cargo run -- --config ./my.kdl ./some/file.html
```

One process runs every window: launching uberweb while it runs opens a new
window, and launching it with URLs opens them as tabs in the window used
last. All windows share cookies and site data, history and the Bitwarden
vault, so it is unlocked once for all of them. `--config` applies only to the
launch that starts the process. `new-window` (Ctrl+N) opens a window too.

Arguments and address-bar text resolve the same way: full URIs pass through,
existing file paths open as `file://`, things that look like a host get
`https://`, and anything else is searched for.

## Config

`$XDG_CONFIG_HOME/uberweb/config.kdl` (usually `~/.config/uberweb/config.kdl`),
or the path given with `--config`. Without a file, built-in defaults apply; a
file with errors stops the browser with the line and column of the problem.
[config.example.kdl](config.example.kdl) lists every setting with its default.

## Nix

`nix run github:theaino/uberweb` runs it; `packages.default` and
`overlays.default` (as `pkgs.uberweb`) install it with a desktop entry.

The Home Manager module installs it and writes `config.kdl` from Nix. Its
settings have the config's names; ones left unset keep the built-in default.

```nix
# flake inputs
uberweb.url = "github:theaino/uberweb";
uberweb.inputs.nixpkgs.follows = "nixpkgs";

# home-manager config
imports = [ inputs.uberweb.homeModules.default ];
programs.uberweb = {
  enable = true;
  defaultBrowser = true; # http(s) links and HTML files
  settings = {
    homepage = "https://start.duckduckgo.com";
    zoom = 1.25;
    scroll-zoom = false; # off; a string sets the modifiers
    find.match = { background = "#ffe14d"; text = "#000000"; };
    engine.sites."open.spotify.com" = "chromium";
    adblock.lists = [ "https://easylist.to/easylist/easylist.txt" ./my-filters.txt ];
    bitwarden = { enabled = true; command = lib.getExe pkgs.bitwarden-cli; };
    permissions."meet.jit.si" = { camera = "allow"; microphone = "allow"; };
    keys = { stop = [ "Escape" ]; mute = [ ]; }; # [ ] unbinds
  };
  extraConfig = ''
    // raw KDL, appended
  '';
};
```

## Engines

Pages are shown by WebKit, or by Chromium, which plays DRM video (Widevine:
Netflix, Spotify and the like) that WebKit can't. The `engine` block sets
the `default` one and the `sites` that always open with the other. When a
page in WebKit goes to play DRM video, the tab switches to Chromium and
the site is remembered for it, in `engines.tsv` in the data folder (delete a
line to forget one; `drm-switch #false` turns this off). Sites that turn
WebKit away before they ask for DRM, like Netflix, can't be noticed: list them
in `sites`. Tabs whose page the other engine shows have a mark next to the
page's icon. `switch-engine` (Ctrl+Shift+E) opens the current page with the
other engine, and keeps the tab in it until it is switched back; the menu
has it as Open with Chromium, or WebKit.

A tab switches engines as it goes from one site to another, and Back and
Forward cross over. Cookies are copied between the engines both ways, so
logins carry over; history, permissions, downloads and Bitwarden are
uberweb's own and the same in both. Other site data, like local storage, is
each engine's. Chromium starts when a tab first needs it, in the same
process (its helpers are uberweb itself), and keeps its profile in
`chromium/` in the data folder.

The build needs CEF: `nix develop` sets `CEF_PATH` to the flake's, which
also has the Widevine CDM (`engine { widevine "..." }` points elsewhere).

## Browsing

- `color-scheme` sets light, dark or the system's colors, for the browser and
  for pages that support both. Theme in the menu changes it for all windows
  until uberweb quits.
- `storage` (Ctrl+Shift+Delete), also in the menu, opens a window with what
  uberweb keeps, to look through and delete: the history, the answers to
  permission requests (which can be changed there) with the sites remembered
  for an engine, cookies and other site data, and the cache. Sites are
  cleared in both engines. While Chromium runs, it can only clear sites
  uberweb knows of, from its profile, the history and the cookies; clear all
  site data before it is used to be sure of the rest.
- The menu at the right of the header bar has zoom, the theme, New Window, Open Address,
  Find in Page, Print, switching engines, Bitwarden, the Web Inspector and Storage,
  with their keys. The `buttons` block sets which actions have a button in
  the header bar itself.
- Cookies, site storage and the cache persist (unless `ephemeral #true`);
  third-party cookies are blocked by default.
- Ads and trackers are blocked with uBlock Origin's default filter lists and
  adblock-rust, Brave's engine (the `adblock` block sets the lists, local
  files included, and sites to leave alone). Requests are blocked, redirected
  to uBO's harmless stand-ins or stripped of tracking parameters; uBO's
  scriptlets run, from its latest release; and elements are hidden, including
  by procedural filters like `:has-text(...)`. Not supported: `$csp`,
  `$popup` and HTML filters. Lists and scriptlets are updated in the
  background every few days. This needs the web process extension (`webext`),
  which `cargo build` and the flake build next to the browser; without it,
  only WebKit's content blocker blocks.
- Logins and 2FA codes can be filled from Bitwarden, through
  [bw](https://bitwarden.com/help/cli/), the official CLI, once
  `bitwarden { enabled #true }` is set:
  `fill-login` (Ctrl+Shift+L) fills the site's username and password,
  `fill-totp` (Ctrl+Shift+O) its 2FA code, or copies it when no field fits.
  The first fill asks for the master password, and logs bw in if it isn't
  (`email` and `server` can be set; two-step login and new-device codes are
  asked for); the vault then stays unlocked until uberweb quits (a valid
  `BW_SESSION` is used instead), in a `bw serve` uberweb runs on a socket
  only you can reach, so fills don't wait for bw to start. With
  several logins for a site, a list asks which; with none, a searchable list
  of every login does, with a switch to add the site to the picked entry's
  website addresses in Bitwarden (`add-site` sets whether it starts on).
  Both are in the menu too, and `fill-login` has a header bar button.
  The vault syncs when unlocked, with `bitwarden-sync` (Ctrl+Shift+Y, or
  Sync Bitwarden in the menu), and every `sync-minutes` if set. A login is offered on its URIs' hosts and their
  subdomains, with the same scheme; only the top frame is filled. While the
  vault is unlocked, a toast tells when a page's login form, or 2FA code
  field, can be filled (`hint #false` turns this off).
- Visited pages are kept in `~/.local/share/uberweb/history.tsv` and
  suggested while typing in the address bar (Up/Down to pick, Enter to open).
  The best match whose address starts with what was typed is filled in
  inline, selected; Enter opens it, typing on narrows it, Backspace or
  Escape drops it (`autofill #false` turns this off). `history-limit` caps
  how many are kept.
- Downloads are saved to the downloads folder without asking; a toast says
  when they finish and can open the file.
- Camera, microphone, screen sharing, location and notification requests are
  answered by the config's `permissions` block. Others are asked once, and
  the answer is kept in `permissions.tsv` in the data folder (in memory only
  when `ephemeral`); delete a line there to be asked again. The camera is
  reached through the desktop portal, which asks once itself; if that was
  denied, pages see no camera until it is reset with
  `flatpak permission-remove devices camera dev.uberweb.Uberweb`.
- Files and folders can be dropped on pages, and folders chosen where a page
  asks for one (`webkitdirectory`), in both engines. Files a page doesn't
  take are opened. WebKitGTK does neither itself: uberweb hands pages the
  files, except pages in frames of other sites, which can't be dropped on.
- Ctrl+click or middle-click opens a link in a background tab.
- Ctrl+Tab and Ctrl+Shift+Tab cycle through tabs, Alt+1 to Alt+8 pick one,
  Alt+9 the last; Ctrl+Shift+PgUp/PgDn move the current tab.
- A tab dragged over a tab bar, its own or another window's, moves into it
  where the pointer is, and stays when dropped there. Dropped anywhere else,
  it opens in a new window; Escape puts it back. A window closes when its
  last tab is dragged to another.
- The mouse side buttons go back and forward. Any mouse button, with or
  without modifiers, can be bound to an action in the `keys` block.
- Find in page shows "current/total" and marks the current match in its own
  color (`find` in the config). Enter and Shift+Enter go to the next and
  previous match. It searches text fields too, but not iframes.
- Ctrl+scroll zooms (`scroll-zoom`), as do the zoom keys. While a tab's zoom
  differs from the configured `zoom`, the address bar shows it; clicking it
  resets the zoom.
- Tabs playing audio show a speaker in the tab and the address bar; clicking
  either, or `mute` (Ctrl+M), mutes the tab.
- `devtools` (F12 or Ctrl+Shift+I) opens or closes WebKit's Web Inspector
  for the current tab; Inspect Element in the context menu opens it too.
  Chromium tabs have none, as CEF can't draw its developer tools off-screen:
  `switch-engine` opens the page in WebKit.
- Printing and fullscreen video work as usual; see the `keys` block for the shortcuts.
