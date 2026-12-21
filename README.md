# uberweb

A minimal web browser: GTK4 and libadwaita around WebKitGTK, configured by a
single declarative KDL file.

```sh
nix develop          # or let direnv load the flake
cargo run                              # opens the homepage
cargo run -- example.com "rust traits" # one tab per argument
cargo run -- --config ./my.kdl ./some/file.html
```

Arguments and address-bar text resolve the same way: full URIs pass through,
existing file paths open as `file://`, things that look like a host get
`https://`, and anything else is searched for.

## Config

`$XDG_CONFIG_HOME/uberweb/config.kdl` (usually `~/.config/uberweb/config.kdl`),
or the path given with `--config`. Without a file, built-in defaults apply; a
file with errors stops the browser with the line and column of the problem.
[config.example.kdl](config.example.kdl) lists every setting with its default.

## Browsing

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
- Visited pages are kept in `~/.local/share/uberweb/history.tsv` and
  suggested while typing in the address bar (Up/Down to pick, Enter to open).
  `history-limit` caps how many are kept.
- Downloads are saved to the downloads folder without asking; a toast says
  when they finish and can open the file.
- Camera, microphone, screen sharing, location and notification requests are
  answered by the config's `permissions` block, or asked each time.
- Ctrl+click or middle-click opens a link in a background tab.
- The mouse side buttons go back and forward. Any mouse button, with or
  without modifiers, can be bound to an action in the `keys` block.
- Find in page shows "current/total" and marks the current match in its own
  color (`find` in the config). It doesn't search inside iframes.
- Ctrl+scroll zooms (`scroll-zoom`), as do the zoom keys. While a tab's zoom
  differs from the configured `zoom`, the address bar shows it; clicking it
  resets the zoom.
- Tabs playing audio show a speaker in the tab and the address bar; clicking
  either, or `mute` (Ctrl+M), mutes the tab.
- Printing and fullscreen video work as usual; see the `keys` block for the shortcuts.
