# torlnk

A Rust port of [torlink](https://github.com/baairon/torlink), the terminal
torrent finder and downloader. It ships as one 13 MB binary with no Node
runtime and no OpenSSL.

One search checks a short, curated list of sources at once. Whatever you
pick downloads straight to your computer and then keeps seeding.

## Install

Pick one. All of them give you the same `torlnk` command.

**Prebuilt binary** (Linux or macOS, nothing else needed)

1. Open the latest release on the
   [Releases page](https://github.com/rathanappana/torlnk-rs/releases/latest).
2. Download the `torlnk-…` file for your system:

   | System | File |
   | --- | --- |
   | Linux, Intel/AMD | `torlnk-x86_64-unknown-linux-gnu` |
   | Linux, ARM | `torlnk-aarch64-unknown-linux-gnu` |
   | macOS, Apple silicon | `torlnk-aarch64-apple-darwin` |
   | macOS, Intel | `torlnk-x86_64-apple-darwin` |

3. Make it runnable and put it on your PATH:

   ```sh
   chmod +x torlnk-*
   mv torlnk-* ~/.local/bin/torlnk
   ```

To check the file before you run it (optional):

```sh
sha256sum -c torlnk-x86_64-unknown-linux-gnu.sha256
gh attestation verify torlnk-x86_64-unknown-linux-gnu --repo rathanappana/torlnk-rs
```

The first line catches a damaged download. The second proves that
GitHub's release workflow built the file from this repository.

`torlnk update` keeps this kind of install up to date.

**With Rust** (1.89 or newer)

```sh
cargo install --git https://github.com/rathanappana/torlnk-rs --locked
```

## Update

```sh
torlnk update
```

This replaces the binary with the latest GitHub release for your
platform. If the release has no prebuilt binary for you, it prints the
`cargo install --git … --force` line to run instead. Your downloads,
seeds and settings carry over.

At most once a day, the TUI checks the latest release tag on GitHub and
shows a one-line notice when a newer one is out. The check sends nothing
about you or your torrents. To turn it off, do either of these:

- set `"updateCheck": false` in `config.json`
- set `TORLNK_NO_UPDATE_CHECK=1`

### For maintainers

- The public repo URL lives in one place: `repository` in `Cargo.toml`.
  Forks change it there, so they never check someone else's releases.
- To publish a release, bump `version` in `Cargo.toml`, commit, and push
  a matching tag (`git tag v0.2.0 && git push --tags`).
- `.github/workflows/release.yml` then attaches `torlnk-<target>`
  binaries for Linux (x86_64, arm64) and macOS (arm64, x86_64).

## Uninstall

1. Close torlnk. Seeding stops when the window closes.
2. Remove it the way you installed it:

   ```sh
   cargo uninstall torlnk        # cargo install
   rm ~/.local/bin/torlnk        # prebuilt binary
   ```

3. Optionally, remove what it left behind. Everything is under the name
   torlnk:

   | What | Linux | macOS |
   | --- | --- | --- |
   | State: torrents, history, DHT table, update stamp | `~/.local/share/torlnk` | `~/Library/Application Support/torlnk` |
   | Settings (`config.json`) | `~/.config/torlnk` | `~/Library/Preferences/torlnk` |
   | Your downloads | `~/Downloads/torlnk`, or the folder you chose with `o` | same |

   On Linux:

   ```sh
   rm -rf ~/.local/share/torlnk ~/.config/torlnk
   ```

   **Warning:** the downloads folder holds your files. Delete it only if
   you mean it.

   If you set `TORLNK_STATE_DIR`, state and settings are under that folder
   instead.

## Use

    torlnk                         open the TUI
    torlnk <magnet|infohash|file>  open the TUI and add it
    torlnk search <query> [--category games|movies|tv|anime] [--timeout 45s]
                                   print one JSON document of merged results

In the TUI, type a search and press Enter. An empty search browses the
latest uploads.

- `space` marks a row and `d` downloads the current or marked rows. `D`
  sends them to another folder.
- `z` hides dead torrents and `y` copies a magnet.
- `m` takes a magnet link, an info hash or a `.torrent` path.
- `tab` moves between the sidebar and the list.
- In Downloads and Seeding, `p` pauses or resumes and `c` cancels or stops.
- `o` changes the default download folder.
- Every torrent goes into its own subfolder of the download folder.
  torlnk never writes into files that already exist; move them or
  pick another folder if it says so.
- `?` lists every key.

| Category | Sources |
| --- | --- |
| Games | FitGirl |
| Movies | YTS, The Pirate Bay, BitTorrented |
| TV | EZTV, The Pirate Bay, BitTorrented |
| Anime | Nyaa, SubsPlease |

## Compared with the Node version

- **Separate:** torlnk keeps its own folders and its own torrent engine,
  [librqbit](https://github.com/ikatson/rqbit) instead of webtorrent. It
  can be installed beside the Node torlink without touching its files.
  Both install a `torlnk` command, though, so only one can be on your
  PATH.
- **Not ported yet:**
  - the headless daemons (`serve`, `watch`, `files`, `seed`, `attach`,
    `--daemon`)
  - custom feed indexers
  - `--interface` binding
  - `playlist.m3u`
  - `.torrent` export
  - sort and filter cycling
- **Not supported:** Windows. torlnk runs on Linux and macOS.
- **Left out on purpose:** Node-only workarounds (webrtc stubs, boot
  guard, update checker) and the seasonal snow.

See `docs/DECISIONS.md` for why. `docs/sources-spec.md` records how each
source is parsed.

## Develop

    cargo test                          # offline tests
    cargo test -- --ignored             # live download test (network)
    cargo run -- search dune            # live search

Set `TORLNK_STATE_DIR` to keep all state under one throwaway folder.

## Privacy

Your files stay on your disk. Nothing goes through a central server:
torlnk talks only to the sources you search and to the torrent network.
Finished downloads keep seeding until you stop them in the Seeding tab.

**What others can see without a proxy**

- The sites you search see your IP address and your search words.
- Peers and trackers see your IP address for each torrent you download
  or seed. That is how BitTorrent works, in every client.
- GitHub sees one request a day for the update check. Turn it off with
  `"updateCheck": false` in `config.json`.

torlnk sends no telemetry, and it has no account or analytics.

**On by default, nothing to set**

- Sites get the name `torlnk` as User-Agent: no version and no link.
  Peers and trackers see the torrent engine's standard name.
- Search requests use https only, redirects included, and send no
  Referer.
- Text from sites and torrents is stripped of control characters and
  invisible direction marks before it is shown or copied.
- A torrent cannot write outside its own subfolder, and cannot replace
  a file that is already there.
- The settings and state folders are readable only by you.
- UPnP port mapping and local network discovery are off.

BitTorrent traffic itself is not encrypted, so your internet provider
can see that you use it. The engine has no protocol encryption.

**SOCKS5 proxy**

Set a proxy to hide your IP address from sites, trackers and peers. Use
either the config file or the environment variable; the variable wins.

```json
{ "proxy": "socks5://127.0.0.1:1080" }
```

```sh
TORLNK_PROXY=socks5://user:password@host:1080 torlnk
```

The search box title shows `torlnk · proxy on` while a proxy is in use.
With a proxy set:

- Everything goes through it: searches, `.torrent` downloads, HTTP
  trackers, peer connections, the update check and `torlnk update`.
- Host names are resolved by the proxy, never by your local DNS.
- Everything that cannot go through a SOCKS5 proxy is off, because it
  would show your real address: DHT, UDP trackers and incoming
  connections.
- A proxy setting that is wrong stops torlnk with an error, and so does
  a `config.json` that cannot be read. It never falls back to a direct
  connection. If the proxy is down, nothing connects.
- Only `http://` and `https://` trackers are used. Every torrent is
  rebuilt from its hash, name and those trackers, so nothing hidden in
  a link or file can reach another kind of tracker.
- If `ALL_PROXY` holds a `socks5://` address, torlnk uses it the same
  way.

What it costs:

- Fewer peers, so some torrents are slower or do not start. Peers are
  found only through HTTP trackers.
- Seeding reaches only the peers torlnk connects to itself.

Limits to know:

- The proxy's operator sees what you do. Use one you trust.
- SOCKS5 does not encrypt. Traffic between you and the proxy is only
  as private as that network.
- Do not use Tor for torrents. It is slow, it harms the Tor network,
  and the Tor Project asks people not to.
- The proxy password sits in `config.json`, which torlnk keeps readable
  only by you (mode 0600).
