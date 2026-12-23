# Design decisions

Decisions were made by a small council of review agents, each arguing one
seat (engine, scope, source parity), and settled here. Each entry says what
was decided, what was rejected, and why.

## D1. Torrent engine: librqbit 9

- Chosen: `librqbit` with `default-features = false` and rustls.
- Rejected:
  - `cratetorrent` (last release 2020, no magnets or DHT).
  - Smaller young crates.
  - libtorrent bindings (C++ and Boost toolchain).
- Why: librqbit covers magnets, DHT, trackers, pause/resume, fastresume,
  interface binding (`bind_device_name`) and torrent creation. It also has
  real users.
- What we write ourselves: seed-time limits, a stats poller (it has no
  events), and a session rebuild when the bound interface comes back.

## D2. Engine state belongs to librqbit; ours stays small

- The scope seat argued for our own JSON files as the source of truth. The
  engine seat argued for librqbit's JSON persistence with fastresume.
- Chosen: librqbit persistence. It already stores the piece bitfields and
  the paused state. Rewriting that is code with no gain.
- torlink keeps only what librqbit cannot know: `history.json`, the list of
  finished downloads shown in the UI.
- Engine state lives in `<data>/rs/` so it never clobbers the Node build's
  `queue.json` and `seeds.json`. Only `config.json` is shared, and it is
  merge-saved.
- Not done: importing a Node queue. Add it if anyone migrates mid-download.

## D3. Scope of v1

- Port:
  - search over the seven built-in sources
  - headless `torlnk search` JSON
  - adding a magnet, infohash or `.torrent`
  - the download queue with pause/resume/cancel
  - seeding after completion
  - the TUI with search, downloads, seeding, folder change and help
- Later:
  - the `serve`, `watch`, `files`, `seed`, `attach` and `--daemon` modes
  - custom feed indexers
  - interface and port flags
  - `playlist.m3u`, `.torrent` export, filter and sort cycling
- Dropped as Node-only workarounds:
  - the webrtc stubs
  - bootguard
  - the crash log
  - the update checker
  - snow and sheen
  - the handoff socket (a lock file is enough)

## D4. Dependencies are kept to what earns its place

- Kept: `librqbit`, `tokio`, `reqwest` (rustls, already pulled in by
  librqbit), `ratatui` (we use its re-exported crossterm), `serde` and
  `serde_json`.
- Rejected:
  - `clap`: about 6 flags fit a short match.
  - `directories`: its paths differ from env-paths, and users would lose
    their config.
  - `quick-xml`: the Node code parses RSS with string splits, and so do we.
  - `chrono`: only RFC 2822 and RFC 3339 dates need parsing, and a short
    function does that.
  - `anyhow` / `thiserror`: a boxed error is enough.

## D5. Async model

- librqbit needs tokio, so the whole binary runs on one tokio runtime.
- The TUI draws on a tick, at about 4 Hz, and reads engine stats on each
  tick.
- Searches run as tasks that send rows back over an mpsc channel, so
  results stream in per source as in the Node version.

## D6. Updates: a once-a-day release check and `torlnk update`, hand-rolled

D3 dropped the Node build's update checker. The user then asked for
updates that work on their own, so that decision is reversed, within
limits.

- **Check:** the latest GitHub release tag, at most once a day. It is
  cached in `<data>/rs/update.json` and shown as a single notice line.
  Failing offline is silent. `"updateCheck": false` or
  `TORLINK_NO_UPDATE_CHECK` turns it off.
- **Update:** `torlnk update` downloads the release's `torlnk-<target>`
  binary, writes it next to the running one and renames it over. On
  Windows the old binary is renamed out of the way first. When there is
  no prebuilt binary, it prints the `cargo install --git` line.
- **Never automatic:** the binary is never swapped without the user
  asking. A silent self-replace is a supply-chain risk.
- **Rejected:**
  - `self_update`: pulls regex, semver, tempfile, tar, flate2 and
    indicatif to do what about 80 lines do here.
  - `axoupdater`: ties us to the cargo-dist installer.
- **Single source:** `repository` in Cargo.toml. The `OWNER`
  placeholder keeps everything off, so a fork never checks somebody
  else's releases.
- **Integrity:** for now, integrity rests on TLS to GitHub. Add a
  sha256 check if releases ever move off GitHub.

## D7. One name: torlnk

This decision supersedes the folder and sharing parts of D2.

- **Before:** the project had four names. The repo was torlink-rs, the
  crate was torlink, the command was torlnk, and the folders were
  torlink, shared with Node. `cargo uninstall` needed a different name
  from the one users type.
- **Chosen:** `torlnk` for the repo, the crate, the command, the AUR
  packages (`torlnk`, `torlnk-bin`), the environment variables
  (`TORLNK_*`) and the folders.
- **Given up:** sharing `config.json` with the Node build. The engines
  were already separate, so sharing saved little: the download folder and
  the extra trackers.
- **Gained:** the two installs can sit side by side, uninstalling is
  one name, and no extra `rs/` subfolder is needed.
- **Unchanged:** references to the Node original keep its own name,
  torlink.

## D8. No AUR package yet

The AUR PKGBUILDs (`torlnk`, `torlnk-bin`) were written and tested in a
clean Arch container, then taken out of the repo before the first
publish.

- Why: they are not being submitted for now, and a repo should not ship
  packaging nobody maintains.
- To bring them back: `git show <commit>:packaging/...`, using the
  commit that merged PR #17. Then follow the routine those files
  described: bump `pkgver`, `updpkgsums`, and regenerate `.SRCINFO`.
- Still in place: `torlnk update` refuses binaries under `/usr/bin`,
  which keeps a future distro package in charge of its own file.

## D9. Linux and macOS only

- Windows support is dropped.
  - Nobody on the project uses it.
  - Its CI leg failed `cargo test` in ways that could not be debugged
    without a Windows machine.
  - Every Windows-only branch was code that nobody ran.
- Removed:
  - the Windows CI leg and release target
  - the AppData folder layout and the USERPROFILE home lookup
  - the `.exe` asset name
  - the rename-aside swap in `torlnk update`
- To bring it back, restore those from history, then fix the failing
  tests on a real Windows machine first.

## D10. SOCKS5 proxy that fails closed

- **Chosen:** one setting, `"proxy"` in config.json or `TORLNK_PROXY`,
  taking `socks5://[user:password@]host:port`.
- **Rule:** with a proxy set, nothing may leave the machine except
  through it. So:
  - searches, `.torrent` downloads, HTTP trackers, peers and the update
    check use the proxy
  - `socks5://` is treated as `socks5h://`, so the proxy resolves names
  - DHT and the listener are off, because librqbit cannot proxy them
  - UDP trackers are removed: from magnets, from `.torrent` files
    (`udp://` becomes `xdp://` outside the info dictionary, so the info
    hash is unchanged), and from session state saved before the proxy
    was set
  - a value that does not parse ends the program with exit code 2
- **Cost:** peers come only from HTTP trackers. torlnk adds its public
  HTTP trackers to every proxied torrent to make up for part of that.
- **Not done:** SOCKS5 UDP ASSOCIATE (would bring DHT back; librqbit
  has no support), HTTP proxies, and per-torrent proxy choice.
- **Checked:** in a container with no route to the internet except the
  proxy, the live download test passes, and the proxy log shows tracker
  host names arriving unresolved.

## D11. Security review: safe by default

Three reviewers read the code from three sides: network privacy,
untrusted input, and the build pipeline. What changed, and the rule
behind each change:

- **Allowlists, not blocklists.** The first proxy filter removed
  `udp://` trackers by matching text. A URL parser later tidies
  `u<tab>dp://` or `%75dp://` into a working UDP URL, so the filter
  could be passed. Now only exact `http://` and `https://` trackers
  are kept, and each torrent is rebuilt from parsed parts: a magnet
  from its hash, name and trackers, a `.torrent` from its info
  dictionary alone. This supersedes the `xdp://` byte patch in D10.
- **Unknown means stop.** A `config.json` that does not parse, a
  `proxy` value that is not text, or a missing `HOME` ends the program.
  None of them may quietly mean "no proxy" or "use the shared temp
  folder".
- **One gate for site data.** Every search row passes `safe()`: a real
  40-digit hash, a cleaned name, and a magnet that is a magnet for that
  hash. Fetches have timeouts, size caps and https only.
- **A torrent owns one folder.** Each torrent gets a subfolder named by
  torlnk, and new torrents never write into existing files. This gave
  up resuming a re-added torrent from files already on disk; restored
  downloads still resume.
- **Fewer labels.** The User-Agent is `torlnk` alone, and the engine
  keeps librqbit's default peer id.
- **Pipeline.** Releases only from `main`, actions pinned to commits,
  attestations, `cargo audit`, Dependabot, no unsafe code.

Left as it is, on purpose:

- The daily update check stays on. Getting security fixes to users
  matters more than one request a day, and it can be turned off.
- `torlnk update` trusts the release's own sha256. The attestation can
  be checked by hand; the binary does not verify it.
- The download folder keeps normal permissions, since people share it
  with media players.
- Three public trackers are plain http. No https address is known for
  them.
- librqbit has no protocol encryption, and still binds one unused UDP
  socket in proxy mode.
