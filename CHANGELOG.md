# Changelog

All notable changes to torlnk. The format follows
[Keep a Changelog](https://keepachangelog.com/en/1.1.0/), and versions follow
[Semantic Versioning](https://semver.org/).

## [Unreleased]

## [0.1.0]

First release of the Rust port of torlink.

### Added

- Search across FitGirl, YTS, The Pirate Bay, EZTV, Nyaa, SubsPlease and
  BitTorrented, with results streaming in per source.
- `torlnk search` prints one JSON document of merged results.
- A terminal UI to download, seed, pause, resume and cancel torrents.
- `torlnk <magnet|infohash|file>` opens the UI with that torrent added.
- A SOCKS5 proxy setting (`"proxy"` in config.json, or `TORLNK_PROXY`)
  that carries every connection. DHT, UDP trackers and incoming
  connections are off while it is set, and a bad setting stops torlnk
  instead of connecting directly.
- Safe defaults from a security review: https-only searches with
  timeouts and size limits, sanitised names and magnets from sites,
  one subfolder per torrent, no writing into existing files, and
  owner-only settings and state folders.
- Release binaries carry a build provenance attestation.
- `torlnk update` installs the latest release, verified by sha256. A notice
  appears once a day when a newer release is out.
- Keeps its own `torlnk` folders, so it installs beside the Node torlink.
