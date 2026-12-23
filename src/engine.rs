//! The torrent engine: a librqbit session plus the little torlnk keeps itself.
//!
//! librqbit persists the torrents, their folders, bitfields and paused state
//! (docs/DECISIONS.md D2). torlnk only adds history.json, the list of
//! finished downloads that outlives removing a seed.

use crate::config;
use librqbit::{
    AddTorrent, AddTorrentOptions, AddTorrentResponse, DhtSessionConfig, ListenerMode,
    ListenerOptions, ManagedTorrent, Session, SessionOptions, SessionPersistenceConfig,
    TorrentStatsState, api::TorrentIdOrHash, dht::DhtPersistenceConfig, generate_azereus_style,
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
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_millis() as u64)
}

impl Engine {
    /// Start the session in `download_dir`, restoring every torrent from the last run.
    pub async fn start(download_dir: PathBuf) -> Result<Self, Error> {
        Self::start_in(download_dir, config::data_dir()).await
    }

    async fn start_in(download_dir: PathBuf, state: PathBuf) -> Result<Self, Error> {
        std::fs::create_dir_all(&download_dir)?;
        let session = match Session::new_with_opts(download_dir.clone(), opts(&state)).await {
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
                match Session::new_with_opts(download_dir.clone(), opts(&state)).await {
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
        let add = if source.starts_with("magnet:")
            || source.starts_with("http://")
            || source.starts_with("https://")
        {
            AddTorrent::from_url(source)
        } else {
            AddTorrent::from_local_filename(source)?
        };
        let output_folder = match dir {
            Some(d) => Some(
                d.to_str()
                    .ok_or("that folder's name is not valid UTF-8")?
                    .to_owned(),
            ),
            None => None,
        };
        let opts = AddTorrentOptions {
            // Adopt files already at the target path and verify them, so an interrupted
            // or re-added download resumes instead of starting over. webtorrent does the
            // same; the cost is that an unrelated file with the same name gets written into.
            overwrite: true,
            // ponytail: a chosen folder gets multi-file torrents flat, without the
            // per-torrent subfolder the default folder gets; librqbit only knows the
            // name after metadata. Add a list_only pre-pass if that bothers anyone.
            output_folder,
            trackers: (!trackers.is_empty()).then(|| trackers.to_vec()),
            ..Default::default()
        };
        let res = tokio::time::timeout(METADATA_TIMEOUT, self.session.add_torrent(add, Some(opts)))
            .await
            .map_err(|_| "no peer sent the torrent's details within 5 minutes")??;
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

fn opts(state: &Path) -> SessionOptions {
    let v = |s: &str| s.parse::<u8>().unwrap_or(0).min(63);
    SessionOptions {
        persistence: Some(SessionPersistenceConfig::Json {
            folder: Some(state.join("session")),
        }),
        fastresume: true,
        // librqbit keeps the DHT routing table in ~/.cache by default; keep it with
        // the rest of our state so TORLNK_STATE_DIR and uninstalling cover it.
        dht: Some(DhtSessionConfig {
            persistence: Some(DhtPersistenceConfig {
                config_filename: Some(state.join("dht.json")),
                ..Default::default()
            }),
            ..Default::default()
        }),
        // librqbit's default listener is TCP only; uTP reaches far more peers.
        listen: Some(ListenerOptions {
            mode: ListenerMode::TcpAndUtp,
            ..Default::default()
        }),
        disable_local_service_discovery: true,
        // Announce as torlnk, not rqbit: -TK0100- style peer id and a matching user agent.
        peer_id: Some(generate_azereus_style(
            *b"TK",
            (
                v(env!("CARGO_PKG_VERSION_MAJOR")),
                v(env!("CARGO_PKG_VERSION_MINOR")),
                v(env!("CARGO_PKG_VERSION_PATCH")),
                0,
            ),
        )),
        client_name_and_version: Some(format!("torlnk/{}", env!("CARGO_PKG_VERSION"))),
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

        let e = Engine::start_in(root.join("dl"), state.clone())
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

    /// Offline: seed a local file, then remove it asking for its files to go.
    /// The seed and its history row go; the finished file stays.
    #[tokio::test]
    async fn removing_a_seed_keeps_its_files_and_clears_its_history() {
        let root = std::env::temp_dir().join(format!("torlnk-engine-rm-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&root);
        let data = root.join("share").join("album");
        std::fs::create_dir_all(&data).unwrap();
        std::fs::write(data.join("track.txt"), vec![7u8; 100_000]).unwrap();
        let e = Engine::start_in(root.join("dl"), root.join("state"))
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
        let engine = Engine::start_in(root.join("dl"), root.join("state"))
            .await
            .unwrap();
        let magnet = "magnet:?xt=urn:btih:08ada5a7a6183aae1e09d831df6748d566095a10&dn=Sintel&tr=udp%3A%2F%2Fexplodie.org%3A6969&tr=udp%3A%2F%2Ftracker.opentrackr.org%3A1337%2Fannounce&tr=wss%3A%2F%2Ftracker.webtorrent.dev";
        let hash = engine.add(magnet, None, &[]).await.unwrap();
        assert_eq!(hash, "08ada5a7a6183aae1e09d831df6748d566095a10");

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
