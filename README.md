# torlnk

A Rust port of [torlink](https://github.com/baairon/torlink), the terminal
torrent finder and downloader. It ships as one 13 MB binary with no Node
runtime and no OpenSSL.

One search checks a short, curated list of sources at once. Whatever you
pick downloads straight to your computer and then keeps seeding.

## Install

Pick one. All of them give you the same `torlnk` command.

**Arch Linux (AUR)**

```sh
yay -S torlnk        # builds from source
yay -S torlnk-bin    # or the prebuilt binary
```

Pacman owns these installs, so update them through your AUR helper, not
`torlnk update`.

**Prebuilt binary** (Linux, macOS or Windows, nothing else needed)

1. Open the latest release on the
   [Releases page](https://github.com/OWNER/torlnk/releases/latest).
2. Download the `torlnk-…` file for your system:

   | System | File |
   | --- | --- |
   | Linux, Intel/AMD | `torlnk-x86_64-unknown-linux-gnu` |
   | Linux, ARM | `torlnk-aarch64-unknown-linux-gnu` |
   | macOS, Apple silicon | `torlnk-aarch64-apple-darwin` |
   | macOS, Intel | `torlnk-x86_64-apple-darwin` |
   | Windows | `torlnk-x86_64-pc-windows-msvc.exe` |

3. On Linux or macOS, make it runnable and put it on your PATH:

   ```sh
   chmod +x torlnk-*
   mv torlnk-* ~/.local/bin/torlnk
   ```

`torlnk update` keeps this kind of install up to date.

**With Rust** (1.89 or newer)

```sh
cargo install --git https://github.com/OWNER/torlnk --locked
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
  While it is the `OWNER` placeholder, the update check and
  `torlnk update` are both off.
- To publish a release, bump `version` in `Cargo.toml`, commit, and push
  a matching tag (`git tag v0.2.0 && git push --tags`).
- `.github/workflows/release.yml` then attaches `torlnk-<target>`
  binaries for Linux (x86_64, arm64), macOS (arm64, x86_64) and Windows.

## Uninstall

1. Close torlnk. Seeding stops when the window closes.
2. Remove it the way you installed it:

   ```sh
   cargo uninstall torlnk        # cargo install
   yay -R torlnk                 # AUR (or torlnk-bin)
   rm ~/.local/bin/torlnk        # prebuilt binary
   ```

3. Optionally, remove what it left behind. Everything is under the name
   torlnk:

   | What | Linux | macOS | Windows |
   | --- | --- | --- | --- |
   | State: torrents, history, DHT table, update stamp | `~/.local/share/torlnk` | `~/Library/Application Support/torlnk` | `%LOCALAPPDATA%\torlnk\Data` |
   | Settings (`config.json`) | `~/.config/torlnk` | `~/Library/Preferences/torlnk` | `%APPDATA%\torlnk\Config` |
   | Your downloads | `~/Downloads/torlnk`, or the folder you chose with `o` | same | same |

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
  PATH (the AUR packages conflict for that reason).
- **Not ported yet:**
  - the headless daemons (`serve`, `watch`, `files`, `seed`, `attach`,
    `--daemon`)
  - custom feed indexers
  - `--interface` binding
  - `playlist.m3u`
  - `.torrent` export
  - sort and filter cycling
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
