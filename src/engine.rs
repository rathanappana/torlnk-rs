//! The torrent engine: a librqbit session plus the little torlnk keeps itself.
//!
//! librqbit persists the torrents, their folders, bitfields and paused state
//! (docs/DECISIONS.md D2). torlnk only adds history.json, the list of
//! finished downloads that outlives removing a seed.

use crate::config;
use librqbit::{
    AddTorrent, AddTorrentOptions, AddTorrentResponse, ConnectionOptions, DhtSessionConfig,
    ListenerMode, ListenerOptions, ManagedTorrent, Session, SessionOptions,
    SessionPersistenceConfig, TorrentStatsState, api::TorrentIdOrHash, dht::DhtPersistenceConfig,
};
use serde::{Deserialize, Serialize};
use std::collections::HashSet;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;
use std::time::{SystemTime, UNIX_EPOCH};

pub type Error = Box<dyn std::error::Error + Send + Sync>;

const HISTORY_CAP: usize = 500;
/// How long a magnet may take to find its metadata before the add gives up.
const METADATA_TIMEOUT: Duration = Duration::from_secs(300);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum State {
    /// Fetching metadata or checking files already on disk.
    Starting,
    Downloading,
    Paused,
    Seeding,
    Failed,
}

/// One torrent as the UI shows it, read fresh on every tick.
#[derive(Debug, Clone)]
pub struct Item {
    pub id: usize,
    pub info_hash: String,
    pub name: String,
    pub state: State,
    pub done_bytes: u64,
    pub total_bytes: u64,
    pub uploaded_bytes: u64,
    /// Bytes per second.
    pub down_speed: f64,
    pub up_speed: f64,
    pub peers: usize,
    pub eta_secs: Option<u64>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct HistoryItem {
    pub info_hash: String,
    pub name: String,
    pub dir: PathBuf,
    pub size_bytes: u64,
    /// Unix milliseconds, as in the Node build.
    pub finished_at: u64,
}

pub struct Engine {
    session: Arc<Session>,
    history: Mutex<Vec<HistoryItem>>,
    /// Hashes seen downloading this run; finishing one of them is what gets it into history.
    incomplete: Mutex<HashSet<String>>,
    history_file: PathBuf,
    default_dir: PathBuf,
    /// A SOCKS5 proxy is in use; see `opts`.
    proxied: bool,
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

impl Engine {
    /// Start the session in `download_dir`, restoring every torrent from the last run.
    pub async fn start(download_dir: PathBuf) -> Result<Self, Error> {
        Self::start_in(download_dir, config::data_dir(), config::proxy()).await
    }

    async fn start_in(
        download_dir: PathBuf,
        state: PathBuf,
        proxy: Option<String>,
    ) -> Result<Self, Error> {
        std::fs::create_dir_all(&download_dir)?;
        let proxy = proxy.as_deref();
        if proxy.is_some() {
            // Torrents saved while there was no proxy still carry UDP trackers.
            scrub_session(&state.join("session"))?;
        }
        let session = match Session::new_with_opts(download_dir.clone(), opts(&state, proxy)).await
        {
            Ok(s) => s,
            // One bad entry in librqbit's session.json fails the whole start. Set the folder
            // aside and start empty, rather than locking the user out; put it back if that
            // was not the cause, so an unrelated failure never moves their torrents.
            Err(e) => {
                let live = state.join("session");
                let bad = state.join(format!("session.bad-{}", now_ms() / 1000));
                if std::fs::rename(&live, &bad).is_err() {
                    return Err(e.into());
                }
                match Session::new_with_opts(download_dir.clone(), opts(&state, proxy)).await {
                    Ok(s) => {
                        // Printed before the TUI takes the screen, so it is in the scrollback.
                        eprintln!(
                            "torlnk: could not restore torrents ({e:#}); old state kept in {}",
                            bad.display()
                        );
                        s
                    }
                    Err(_) => {
                        let _ = std::fs::remove_dir_all(&live);
                        let _ = std::fs::rename(&bad, &live);
                        return Err(e.into());
                    }
                }
            }
        };
        let history_file = state.join("history.json");
        let history = std::fs::read(&history_file)
            .ok()
            .and_then(|b| serde_json::from_slice(&b).ok())
            .unwrap_or_default();
        Ok(Self {
            session,
            history: Mutex::new(history),
            incomplete: Mutex::default(),
            history_file,
            default_dir: download_dir,
            proxied: proxy.is_some(),
        })
    }

    /// Add a magnet link, an http(s) .torrent URL or a local .torrent path.
    /// `dir` sends it somewhere other than the default folder.
    pub async fn add(
        &self,
        source: &str,
        dir: Option<&Path>,
        trackers: &[String],
    ) -> Result<String, Error> {
        let mut trackers: Vec<String> = trackers.to_vec();
        if self.proxied {
            // With DHT off, the public HTTP trackers are what is left to find peers with.
            trackers.extend(crate::sources::TRACKERS.iter().map(|t| t.to_string()));
        }
        // Every torrent is taken apart and rebuilt from the parts torlnk
        // understands, so nothing else in a link or file reaches librqbit.
        let (add, name, hash) = if source.starts_with("magnet:") {
            let m = librqbit::Magnet::parse(source).map_err(|e| format!("bad magnet link: {e}"))?;
            let hash = m
                .as_id20()
                .ok_or("this magnet link has no v1 info hash")?
                .as_string();
            // librqbit takes a magnet's trackers from the link only, so ours go into it.
            let mut link = format!("magnet:?xt=urn:btih:{hash}");
            if let Some(n) = &m.name {
                link.push_str(&format!("&dn={}", crate::sources::euri(n)));
            }
            for t in m.trackers.iter().chain(&trackers) {
                if !self.proxied || is_http(t) {
                    link.push_str(&format!("&tr={}", crate::sources::euri(t)));
                }
            }
            trackers.clear();
            (AddTorrent::from_url(link), m.name, hash)
        } else {
            // Fetched here, not by librqbit: through the proxy, over https, with a size cap.
            let bytes = if source.starts_with("http://") || source.starts_with("https://") {
                crate::sources::fetch_bytes(source)
                    .await
                    .map_err(|e| e.message)?
            } else {
                std::fs::read(source)?
            };
            let t = librqbit::torrent_from_bytes(&bytes)
                .map_err(|e| format!("not a valid .torrent file: {e}"))?;
            let name = t
                .info
                .data
                .name
                .as_ref()
                .map(|n| String::from_utf8_lossy(n.as_ref()).into_owned());
            let hash = t.info_hash.as_string();
            let bytes = if self.proxied {
                trackers.extend(
                    t.iter_announce()
                        .map(|u| String::from_utf8_lossy(u.as_ref()).into_owned()),
                );
                info_only(&bytes)?
            } else {
                bytes
            };
            (AddTorrent::from_bytes(bytes), name, hash)
        };
        if self.proxied {
            trackers.retain(|t| is_http(t));
        }
        // Every torrent gets its own subfolder, named here and not by the torrent.
        // librqbit would put a single file straight into the download folder and
        // name a multi-file folder after the torrent, so with the home folder as
        // the download folder a torrent could add its own .profile or .config/….
        let output_folder = Some(
            dir.unwrap_or(&self.default_dir)
                .join(folder_name(name.as_deref(), &hash))
                .to_str()
                .ok_or("that folder's name is not valid UTF-8")?
                .to_owned(),
        );
        let opts = AddTorrentOptions {
            // A new torrent never writes into files that already exist: a torrent
            // that reuses the name of an earlier download must not replace it.
            // Downloads restored at start-up still resume; librqbit handles those.
            overwrite: false,
            output_folder,
            trackers: (!trackers.is_empty()).then_some(trackers),
            ..Default::default()
        };
        let res = tokio::time::timeout(METADATA_TIMEOUT, self.session.add_torrent(add, Some(opts)))
            .await
            .map_err(|_| "no peer sent the torrent's details within 5 minutes")?
            .map_err(|e| {
                let e = format!("{e:#}");
                if e.contains("allow_overwrite") {
                    "files with this torrent's names already exist in the folder; \
                     move them or choose another folder with o"
                        .to_string()
                } else {
                    e
                }
            })?;
        let added = matches!(res, AddTorrentResponse::Added(..));
        let hash = res
            .into_handle()
            .ok_or("torrent was not added")?
            .info_hash()
            .as_string();
        if added {
            // Counts as finishing in front of us even if it completes before the next tick.
            self.incomplete
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .insert(hash.clone());
        }
        Ok(hash)
    }

    fn handle(&self, id: usize) -> Result<Arc<ManagedTorrent>, Error> {
        self.session
            .get(TorrentIdOrHash::Id(id))
            .ok_or_else(|| "no such torrent".into())
    }

    pub async fn pause(&self, id: usize) -> Result<(), Error> {
        Ok(self.session.pause(&self.handle(id)?).await?)
    }

    pub async fn resume(&self, id: usize) -> Result<(), Error> {
        Ok(self.session.unpause(&self.handle(id)?).await?)
    }

    /// Remove a torrent from torlnk entirely: it stops seeding and leaves the
    /// recently downloaded list too, so nothing of it stays on screen.
    ///
    /// `delete_files` is a request, not an order. The files stay if the torrent has
    /// every byte; that is decided here on the live stats at the last moment, so no
    /// stale UI row can delete a finished download.
    pub async fn remove(&self, id: usize, delete_files: bool) -> Result<(), Error> {
        let t = self.handle(id)?;
        let s = t.stats();
        let delete = delete_files && !s.finished && s.progress_bytes < s.total_bytes;
        self.session.delete(TorrentIdOrHash::Id(id), delete).await?;
        self.forget_history(&t.info_hash().as_string());
        Ok(())
    }

    /// Every torrent in the session, oldest first. Records newly finished ones in history.
    pub fn items(&self) -> Vec<Item> {
        let mut items: Vec<Item> = self
            .session
            .with_torrents(|it| it.map(|(id, t)| item(id, t)).collect());
        items.sort_by_key(|i| i.id);
        self.record_finished(&items);
        items
    }

    pub fn history(&self) -> Vec<HistoryItem> {
        self.history
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Drop one finished download from the list. Its files stay.
    pub fn forget_history(&self, info_hash: &str) {
        let mut h = self.history.lock().unwrap_or_else(|e| e.into_inner());
        h.retain(|x| x.info_hash != info_hash);
        save_history(&self.history_file, &h);
    }

    pub fn clear_history(&self) {
        let mut h = self.history.lock().unwrap_or_else(|e| e.into_inner());
        h.clear();
        save_history(&self.history_file, &h);
    }

    /// History gets a torrent when it finishes in front of us: added or seen downloading
    /// this run, seeding now. Seeds restored at startup never re-enter, so a forget sticks.
    fn record_finished(&self, items: &[Item]) {
        let mut incomplete = self.incomplete.lock().unwrap_or_else(|e| e.into_inner());
        let mut h = self.history.lock().unwrap_or_else(|e| e.into_inner());
        let mut changed = false;
        for i in items {
            if !finished_now(&mut incomplete, i) {
                continue;
            }
            let dir = self
                .session
                .get(TorrentIdOrHash::Id(i.id))
                .map(|t| t.output_folder().to_path_buf())
                .unwrap_or_else(|| self.default_dir.clone());
            push_history(
                &mut h,
                HistoryItem {
                    info_hash: i.info_hash.clone(),
                    name: i.name.clone(),
                    dir,
                    size_bytes: i.total_bytes,
                    finished_at: now_ms(),
                },
            );
            changed = true;
        }
        if changed {
            save_history(&self.history_file, &h);
        }
    }

    pub async fn stop(&self) {
        self.session.stop().await;
    }
}

/// The only trackers allowed next to a proxy: plain http(s) URLs.
///
/// This is an allowlist on purpose. A blocklist of `udp://` can be passed with
/// spellings that a URL parser tidies up later, such as `u\tdp://`.
fn is_http(tracker: &str) -> bool {
    (tracker.starts_with("http://") || tracker.starts_with("https://"))
        && !tracker.chars().any(|c| c.is_whitespace() || c.is_control())
}

/// A .torrent file reduced to its info dictionary: no trackers, nodes or web seeds.
/// The info hash covers only that dictionary, so it does not change.
fn info_only(bytes: &[u8]) -> Result<Vec<u8>, Error> {
    let t = librqbit::torrent_from_bytes(bytes)
        .map_err(|e| format!("not a valid .torrent file: {e}"))?;
    Ok([b"d4:info", t.info.raw_bytes.as_ref(), b"e"].concat())
}

/// A safe folder name for a torrent: its name without path or control
/// characters, or its info hash when nothing usable is left.
fn folder_name(name: Option<&str>, hash: &str) -> String {
    let clean: String = name
        .unwrap_or("")
        .chars()
        .filter(|c| !c.is_control() && !matches!(c, '/' | '\\'))
        .collect();
    let clean = clean.trim_matches(|c: char| c == '.' || c.is_whitespace());
    if clean.is_empty() {
        hash.to_string()
    } else {
        clean.to_string()
    }
}

/// Remove every tracker a proxy cannot carry from what librqbit saved, before it loads it.
fn scrub_session(dir: &Path) -> Result<(), Error> {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return Ok(());
    };
    for path in entries.filter_map(|e| Some(e.ok()?.path())) {
        if path.extension().is_some_and(|x| x == "torrent") {
            let bytes = std::fs::read(&path)?;
            let clean = info_only(&bytes)?;
            if clean != bytes {
                std::fs::write(&path, clean)?;
            }
        }
    }
    let file = dir.join("session.json");
    let Ok(text) = std::fs::read(&file) else {
        return Ok(());
    };
    // A torn file is left for the start-up recovery below to set aside.
    let Ok(mut v) = serde_json::from_slice::<serde_json::Value>(&text) else {
        return Ok(());
    };
    if let Some(torrents) = v["torrents"].as_object_mut() {
        for t in torrents.values_mut() {
            if let Some(list) = t["trackers"].as_array_mut() {
                list.retain(|u| u.as_str().is_some_and(is_http));
            }
        }
    }
    Ok(config::write_json_atomic(&file, &v)?)
}

fn opts(state: &Path, proxy: Option<&str>) -> SessionOptions {
    // With a proxy, everything that cannot go through it is off, because it
    // would show the real address: DHT and UDP trackers (UDP), and listening
    // for incoming peers. Peers and HTTP trackers go through the proxy.
    let direct = proxy.is_none();
    SessionOptions {
        connect: proxy.map(|p| ConnectionOptions {
            proxy_url: Some(p.to_owned()),
            ..Default::default()
        }),
        persistence: Some(SessionPersistenceConfig::Json {
            folder: Some(state.join("session")),
        }),
        fastresume: true,
        // librqbit keeps the DHT routing table in ~/.cache by default; keep it with
        // the rest of our state so TORLNK_STATE_DIR and uninstalling cover it.
        dht: direct.then(|| DhtSessionConfig {
            persistence: Some(DhtPersistenceConfig {
                config_filename: Some(state.join("dht.json")),
                ..Default::default()
            }),
            ..Default::default()
        }),
        // librqbit's default listener is TCP only; uTP reaches far more peers.
        listen: direct.then(|| ListenerOptions {
            mode: ListenerMode::TcpAndUtp,
            ..Default::default()
        }),
        disable_local_service_discovery: true,
        // No peer id or client name of our own: with few torlnk users, a torlnk
        // label would single each one out. librqbit's defaults blend in.
        ..Default::default()
    }
}

/// Whether `i` finished in front of us: added or seen downloading this run, seeding now.
/// Judged on state, not bytes: while a restored seed is rechecked its byte count climbs
/// from zero, and that must not put a forgotten seed back into history.
fn finished_now(incomplete: &mut HashSet<String>, i: &Item) -> bool {
    match i.state {
        State::Downloading => {
            incomplete.insert(i.info_hash.clone());
            false
        }
        State::Seeding => incomplete.remove(&i.info_hash),
        _ => false,
    }
}

/// Newest first, one entry per hash, at most HISTORY_CAP.
fn push_history(h: &mut Vec<HistoryItem>, item: HistoryItem) {
    h.retain(|x| x.info_hash != item.info_hash);
    h.insert(0, item);
    h.truncate(HISTORY_CAP);
}

fn state_of(state: &TorrentStatsState, error: bool, finished: bool) -> State {
    match (state, error, finished) {
        (_, true, _) | (TorrentStatsState::Error, ..) => State::Failed,
        (TorrentStatsState::Paused, ..) => State::Paused,
        (TorrentStatsState::Initializing { paused: true }, ..) => State::Paused,
        (TorrentStatsState::Initializing { .. }, ..) => State::Starting,
        (TorrentStatsState::Live, _, true) => State::Seeding,
        (TorrentStatsState::Live, _, false) => State::Downloading,
    }
}

fn save_history(path: &Path, items: &[HistoryItem]) {
    if let Ok(v) = serde_json::to_value(items) {
        // Best effort: losing a history line is not worth interrupting a download over.
        let _ = config::write_json_atomic(path, &v);
    }
}

fn item(id: usize, t: &ManagedTorrent) -> Item {
    let s = t.stats();
    let live = s.live.as_ref();
    let state = state_of(&s.state, s.error.is_some(), s.finished);
    Item {
        id,
        info_hash: t.info_hash().as_string(),
        name: t.name().unwrap_or_else(|| t.info_hash().as_string()),
        state,
        done_bytes: s.progress_bytes,
        total_bytes: s.total_bytes,
        uploaded_bytes: s.uploaded_bytes,
        down_speed: live.map_or(0.0, |l| l.download_speed.mbps * 1048576.0),
        up_speed: live.map_or(0.0, |l| l.upload_speed.mbps * 1048576.0),
        peers: live.map_or(0, |l| l.snapshot.peer_stats.live as usize),
        eta_secs: live.filter(|l| l.download_speed.mbps > 0.0).map(|l| {
            (s.total_bytes.saturating_sub(s.progress_bytes) as f64
                / (l.download_speed.mbps * 1048576.0)) as u64
        }),
        error: s.error,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn it(hash: &str, state: State) -> Item {
        Item {
            id: 0,
            info_hash: hash.into(),
            name: hash.into(),
            state,
            done_bytes: 0,
            total_bytes: 0,
            uploaded_bytes: 0,
            down_speed: 0.0,
            up_speed: 0.0,
            peers: 0,
            eta_secs: None,
            error: None,
        }
    }

    fn hist(hash: &str) -> HistoryItem {
        HistoryItem {
            info_hash: hash.into(),
            name: hash.into(),
            dir: "/d".into(),
            size_bytes: 1,
            finished_at: 1,
        }
    }

    #[test]
    fn state_mapping() {
        use TorrentStatsState as S;
        let init = |paused| S::Initializing { paused };
        assert_eq!(
            state_of(&S::Live, true, true),
            State::Failed,
            "an error wins"
        );
        assert_eq!(state_of(&S::Error, false, false), State::Failed);
        assert_eq!(state_of(&S::Paused, false, true), State::Paused);
        assert_eq!(state_of(&init(true), false, false), State::Paused);
        assert_eq!(state_of(&init(false), false, false), State::Starting);
        assert_eq!(state_of(&S::Live, false, true), State::Seeding);
        assert_eq!(state_of(&S::Live, false, false), State::Downloading);
    }

    #[test]
    fn only_torrents_finishing_in_front_of_us_enter_history() {
        let mut inc = HashSet::new();
        // A restored seed being rechecked, then seeding: not new, so a forget sticks.
        assert!(!finished_now(&mut inc, &it("seed", State::Starting)));
        assert!(!finished_now(&mut inc, &it("seed", State::Seeding)));

        // Downloading, paused, resumed, then done: recorded exactly once.
        assert!(!finished_now(&mut inc, &it("dl", State::Downloading)));
        assert!(!finished_now(&mut inc, &it("dl", State::Paused)));
        assert!(!finished_now(&mut inc, &it("dl", State::Failed)));
        assert!(finished_now(&mut inc, &it("dl", State::Seeding)));
        assert!(!finished_now(&mut inc, &it("dl", State::Seeding)));

        // Added this run (add() marks it) and done before a tick saw it downloading.
        inc.insert("fast".into());
        assert!(finished_now(&mut inc, &it("fast", State::Seeding)));
        assert!(inc.is_empty());
    }

    #[test]
    fn history_is_newest_first_deduped_and_capped() {
        let mut h = vec![];
        for n in 0..HISTORY_CAP + 5 {
            push_history(&mut h, hist(&n.to_string()));
        }
        assert_eq!(h.len(), HISTORY_CAP);
        assert_eq!(h[0].info_hash, (HISTORY_CAP + 4).to_string());
        push_history(&mut h, hist("10"));
        assert_eq!(h.len(), HISTORY_CAP);
        assert_eq!(h[0].info_hash, "10");
        assert_eq!(h.iter().filter(|x| x.info_hash == "10").count(), 1);
    }

    /// Offline: a real session in a temp dir, no torrents, so nothing touches the network
    /// beyond DHT bootstrap running in the background.
    #[tokio::test]
    async fn history_persists_and_corrupt_session_is_set_aside() {
        let root = std::env::temp_dir().join(format!("torlnk-engine-off-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let state = root.join("state");
        std::fs::create_dir_all(state.join("session")).unwrap();
        std::fs::write(state.join("session/session.json"), "{torn").unwrap();
        let file = state.join("history.json");
        let saved = vec![hist("a"), hist("b"), hist("c")];
        config::write_json_atomic(&file, &serde_json::to_value(&saved).unwrap()).unwrap();

        let e = Engine::start_in(root.join("dl"), state.clone(), None)
            .await
            .unwrap();
        let aside: Vec<_> = std::fs::read_dir(&state)
            .unwrap()
            .filter_map(|d| d.ok()?.file_name().into_string().ok())
            .filter(|n| n.starts_with("session.bad-"))
            .collect();
        assert_eq!(aside.len(), 1, "corrupt session kept aside: {aside:?}");
        assert_eq!(
            std::fs::read_to_string(state.join(&aside[0]).join("session.json")).unwrap(),
            "{torn"
        );
        assert!(e.items().is_empty());
        assert_eq!(e.history(), saved);

        let on_disk = || -> Vec<HistoryItem> {
            serde_json::from_slice(&std::fs::read(&file).unwrap()).unwrap()
        };
        e.forget_history("b");
        assert_eq!(on_disk(), vec![hist("a"), hist("c")]);
        e.clear_history();
        assert!(e.history().is_empty() && on_disk().is_empty());
        e.stop().await;
        let _ = std::fs::remove_dir_all(root);
    }

    /// A minimal .torrent: two UDP trackers, one HTTP, and "udp://" inside the info dict.
    fn torrent_with_udp() -> Vec<u8> {
        let mut t = b"d8:announce17:UDP://t.example:1\
            13:announce-listll17:udp://t.example:1el20:http://h.example/annee\
            4:infod6:lengthi1e4:name10:udp://name12:piece lengthi16384e6:pieces20:"
            .iter()
            .copied()
            .filter(|b| !b.is_ascii_whitespace() || *b == b' ')
            .collect::<Vec<u8>>();
        t.extend([7u8; 20]);
        t.extend(b"ee");
        t
    }

    fn tracker_urls(bytes: &[u8]) -> Vec<String> {
        let t = librqbit::torrent_from_bytes(bytes).unwrap();
        t.iter_announce()
            .map(|u| String::from_utf8_lossy(u.as_ref()).into_owned())
            .collect()
    }

    #[test]
    fn proxy_mode_keeps_only_the_info_dictionary() {
        let before = torrent_with_udp();
        let after = info_only(&before).unwrap();
        let hash = |b: &[u8]| librqbit::torrent_from_bytes(b).unwrap().info_hash;
        assert_eq!(hash(&before), hash(&after), "info dict untouched");
        assert!(
            tracker_urls(&after).is_empty(),
            "no tracker of any kind survives"
        );
        assert!(after.starts_with(b"d4:infod") && !after.windows(8).any(|w| w == b"announce"));
        assert!(info_only(b"junk").is_err());
    }

    #[test]
    fn tracker_allowlist_refuses_every_disguise() {
        for ok in ["http://t.example/ann", "https://t.example:443/a?k=1"] {
            assert!(is_http(ok), "{ok}");
        }
        // Each of these is, or can be tidied by a URL parser into, a non-HTTP tracker.
        for bad in [
            "udp://t:1",
            "UDP://t:1",
            " udp://t:1",
            "u\tdp://t:1",
            "udp:/\n/t:1",
            "wss://t",
            " http://t",
            "http://t\n",
            "ht\ttp://t",
            "HTTP://t",
            "",
        ] {
            assert!(!is_http(bad), "{bad:?}");
        }
    }

    #[test]
    fn folder_names_cannot_escape_or_hide() {
        assert_eq!(folder_name(Some("Big Buck Bunny"), "aa"), "Big Buck Bunny");
        assert_eq!(folder_name(Some("../../.ssh"), "aa"), "ssh");
        assert_eq!(folder_name(Some(".bashrc"), "aa"), "bashrc");
        assert_eq!(folder_name(Some("a/b\\c\u{1b}[2J"), "aa"), "abc[2J");
        for empty in [None, Some(""), Some(".."), Some(" . / . ")] {
            assert_eq!(folder_name(empty, "aa"), "aa", "{empty:?}");
        }
    }

    #[test]
    fn proxy_mode_turns_off_everything_that_bypasses_the_proxy() {
        let o = opts(Path::new("/s"), Some("socks5h://127.0.0.1:9050"));
        assert!(o.dht.is_none(), "DHT is UDP and would go direct");
        assert!(o.listen.is_none(), "no incoming peers on the real address");
        assert!(o.disable_local_service_discovery);
        assert_eq!(
            o.connect.unwrap().proxy_url.as_deref(),
            Some("socks5h://127.0.0.1:9050")
        );
        let o = opts(Path::new("/s"), None);
        assert!(o.dht.is_some() && o.listen.is_some() && o.connect.is_none());
    }

    /// Offline: torrents saved without a proxy are cleaned before a proxied start.
    #[tokio::test]
    async fn proxied_start_scrubs_saved_udp_trackers() {
        let root = std::env::temp_dir().join(format!("torlnk-engine-px-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let session = root.join("state/session");
        std::fs::create_dir_all(&session).unwrap();
        std::fs::write(session.join("aa.torrent"), torrent_with_udp()).unwrap();
        std::fs::write(
            session.join("session.json"),
            r#"{"torrents":{"0":{"trackers":["udp://a:1","u\tdp://c:1","https://b/ann"],"keep":1}}}"#,
        )
        .unwrap();
        scrub_session(&session).unwrap();
        assert!(tracker_urls(&std::fs::read(session.join("aa.torrent")).unwrap()).is_empty());
        let v: serde_json::Value =
            serde_json::from_slice(&std::fs::read(session.join("session.json")).unwrap()).unwrap();
        assert_eq!(
            v["torrents"]["0"],
            serde_json::json!({"trackers":["https://b/ann"],"keep":1})
        );
        std::fs::remove_dir_all(&session).unwrap();

        // Nothing listens on port 1: the engine starts without touching the proxy.
        let e = Engine::start_in(
            root.join("dl"),
            root.join("state"),
            Some("socks5h://127.0.0.1:1".into()),
        )
        .await
        .unwrap();
        assert!(e.proxied && e.items().is_empty());
        e.stop().await;
        let _ = std::fs::remove_dir_all(root);
    }

    /// Offline: seed a local file, then remove it asking for its files to go.
    /// The seed and its history row go; the finished file stays.
    #[tokio::test]
    async fn removing_a_seed_keeps_its_files_and_clears_its_history() {
        let root = std::env::temp_dir().join(format!("torlnk-engine-rm-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let data = root.join("share").join("album");
        std::fs::create_dir_all(&data).unwrap();
        std::fs::write(data.join("track.txt"), vec![7u8; 100_000]).unwrap();
        let e = Engine::start_in(root.join("dl"), root.join("state"), None)
            .await
            .unwrap();

        let (created, handle) = e
            .session
            .create_and_serve_torrent(
                &data,
                librqbit::CreateTorrentOptions {
                    name: None,
                    trackers: vec![],
                    piece_length: None,
                },
            )
            .await
            .map_err(|err| format!("{err}"))
            .unwrap();
        let hash = created.info_hash().as_string();
        e.history.lock().unwrap().push(HistoryItem {
            info_hash: hash.clone(),
            ..hist("x")
        });
        handle.wait_until_completed().await.unwrap();
        let id = e.items().iter().find(|i| i.info_hash == hash).unwrap().id;

        e.remove(id, true).await.unwrap();
        assert!(e.items().is_empty(), "seed is gone");
        assert!(
            e.history().iter().all(|h| h.info_hash != hash),
            "history row is gone"
        );
        assert_eq!(
            std::fs::read(data.join("track.txt")).unwrap().len(),
            100_000,
            "file stays"
        );
        e.stop().await;
        let _ = std::fs::remove_dir_all(root);
    }

    /// Real network: `cargo test -- --ignored live_download`. Downloads part of
    /// Sintel (Blender, CC-BY), pauses, resumes and removes it with its files.
    #[tokio::test]
    #[ignore]
    async fn live_download() {
        let root = std::env::temp_dir().join(format!("torlnk-engine-{}", std::process::id()));
        // TORLNK_TEST_PROXY=socks5h://host:port runs the same download through a proxy.
        let proxy = std::env::var("TORLNK_TEST_PROXY").ok();
        let engine = Engine::start_in(root.join("dl"), root.join("state"), proxy)
            .await
            .unwrap();
        let magnet = "magnet:?xt=urn:btih:08ada5a7a6183aae1e09d831df6748d566095a10&dn=Sintel&tr=udp%3A%2F%2Fexplodie.org%3A6969&tr=udp%3A%2F%2Ftracker.opentrackr.org%3A1337%2Fannounce&tr=wss%3A%2F%2Ftracker.webtorrent.dev";
        let chosen = root.join("chosen");
        let hash = engine.add(magnet, Some(&chosen), &[]).await.unwrap();
        assert_eq!(hash, "08ada5a7a6183aae1e09d831df6748d566095a10");
        assert!(
            chosen.join("Sintel").is_dir(),
            "every torrent gets its own subfolder"
        );

        let mut got = 0;
        for _ in 0..90 {
            tokio::time::sleep(Duration::from_secs(1)).await;
            let i = engine.items().pop().unwrap();
            eprintln!(
                "{:?} {}/{} {:.0} B/s peers={}",
                i.state, i.done_bytes, i.total_bytes, i.down_speed, i.peers
            );
            got = i.done_bytes;
            if got > 1_000_000 {
                break;
            }
        }
        assert!(got > 1_000_000, "no data in 90s");

        let id = engine.items()[0].id;
        engine.pause(id).await.unwrap();
        assert_eq!(engine.items()[0].state, State::Paused);
        engine.resume(id).await.unwrap();
        engine.remove(id, true).await.unwrap();
        assert!(engine.items().is_empty());
        engine.stop().await;
        let _ = std::fs::remove_dir_all(root);
    }
}
