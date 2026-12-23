//! Where torlink keeps its state, and config.json.
//!
//! Paths match the Node version's env-paths layout so both read the same files.

use serde_json::{Map, Value};
use std::env;
use std::ffi::OsString;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

const APP: &str = "torlink";

/// An environment lookup that treats an empty variable as unset, as env-paths does.
type Env<'a> = &'a dyn Fn(&str) -> Option<OsString>;

fn var(name: &str) -> Option<OsString> {
    env::var_os(name).filter(|v| !v.is_empty())
}

fn home_in(get: Env, os: &str) -> PathBuf {
    let order = if os == "windows" {
        ["USERPROFILE", "HOME"]
    } else {
        ["HOME", "USERPROFILE"]
    };
    order
        .iter()
        .find_map(|v| get(v))
        .map(PathBuf::from)
        // ponytail: no home at all only happens in stripped containers; temp keeps paths absolute.
        .unwrap_or_else(env::temp_dir)
}

fn home() -> PathBuf {
    home_in(&var, env::consts::OS)
}

/// (config dir, data dir), as env-paths("torlink", { suffix: "" }) gives them.
fn base_dirs_in(get: Env, os: &str) -> (PathBuf, PathBuf) {
    if let Some(dir) = get("TORLINK_STATE_DIR") {
        let dir = PathBuf::from(dir);
        return (dir.join("config"), dir.join("data"));
    }
    let home = home_in(get, os);
    let or_home =
        |v: &str, fallback: &str| get(v).map_or_else(|| home.join(fallback), PathBuf::from);
    match os {
        "macos" => {
            let lib = home.join("Library");
            (
                lib.join("Preferences").join(APP),
                lib.join("Application Support").join(APP),
            )
        }
        "windows" => (
            or_home("APPDATA", "AppData/Roaming")
                .join(APP)
                .join("Config"),
            or_home("LOCALAPPDATA", "AppData/Local")
                .join(APP)
                .join("Data"),
        ),
        _ => (
            or_home("XDG_CONFIG_HOME", ".config").join(APP),
            or_home("XDG_DATA_HOME", ".local/share").join(APP),
        ),
    }
}

fn base_dirs() -> (PathBuf, PathBuf) {
    base_dirs_in(&var, env::consts::OS)
}

pub fn config_file() -> PathBuf {
    base_dirs().0.join("config.json")
}

pub fn data_dir() -> PathBuf {
    base_dirs().1
}

pub fn default_download_dir() -> PathBuf {
    home().join("Downloads").join(APP)
}

#[derive(Debug, Clone, PartialEq)]
pub struct Config {
    pub download_dir: PathBuf,
    pub trackers: Vec<String>,
    pub square_corners: bool,
}

/// Parse config.json text. Bad or missing fields fall back to defaults.
pub fn parse(text: &str) -> Config {
    let v: Value = serde_json::from_str(text).unwrap_or(Value::Null);
    Config {
        download_dir: v["downloadDir"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(default_download_dir),
        trackers: v["trackers"]
            .as_array()
            .map(|a| {
                a.iter()
                    .filter_map(|t| t.as_str())
                    .filter(|t| !t.is_empty())
                    .map(String::from)
                    .collect()
            })
            .unwrap_or_default(),
        square_corners: v["corners"]
            .as_str()
            .is_some_and(|c| c.trim().eq_ignore_ascii_case("square")),
    }
}

/// Text of a hand-edited file: UTF-8 or UTF-16 (by BOM), with any BOM dropped.
/// None when it is neither, so the caller can set the bytes aside instead of losing them.
fn decode(bytes: &[u8]) -> Option<String> {
    match bytes {
        [0xff, 0xfe, rest @ ..] => {
            let units: Vec<u16> = rest
                .as_chunks::<2>()
                .0
                .iter()
                .map(|c| u16::from_le_bytes([c[0], c[1]]))
                .collect();
            String::from_utf16(&units).ok()
        }
        [0xfe, 0xff, rest @ ..] => {
            let units: Vec<u16> = rest
                .as_chunks::<2>()
                .0
                .iter()
                .map(|c| u16::from_be_bytes([c[0], c[1]]))
                .collect();
            String::from_utf16(&units).ok()
        }
        _ => std::str::from_utf8(bytes)
            .ok()
            .map(|s| s.trim_start_matches('\u{feff}').to_owned()),
    }
}

pub fn load() -> Config {
    load_from(&config_file())
}

fn load_from(path: &Path) -> Config {
    parse(
        &fs::read(path)
            .ok()
            .and_then(|b| decode(&b))
            .unwrap_or_default(),
    )
}

static SAVE_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

/// Save the fields torlink owns, keeping any keys written by hand (indexers, seasonal...).
/// A file that does not parse is set aside as config.json.invalid before it is replaced.
pub fn save(cfg: &Config) -> io::Result<()> {
    save_to(&config_file(), cfg)
}

fn save_to(path: &Path, cfg: &Config) -> io::Result<()> {
    let _guard = SAVE_LOCK.lock().unwrap_or_else(|e| e.into_inner());
    let mut obj = Map::new();
    if let Ok(bytes) = fs::read(path) {
        match decode(&bytes).and_then(|t| serde_json::from_str::<Value>(&t).ok()) {
            Some(Value::Object(m)) => obj = m,
            Some(_) => {}
            // Unlike Node, a failed set-aside stops the save: never overwrite what we could not keep.
            None => write_private(&path.with_extension("json.invalid"), &bytes)?,
        }
    }
    obj.insert(
        "downloadDir".into(),
        cfg.download_dir.to_string_lossy().into(),
    );
    obj.insert("trackers".into(), cfg.trackers.clone().into());
    write_json_atomic(path, &Value::Object(obj))
}

/// Write via a temp file and rename, so a crash never leaves half a file.
pub fn write_json_atomic(path: &Path, value: &Value) -> io::Result<()> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension("tmp");
    write_private(&tmp, &serde_json::to_vec_pretty(value)?)?;
    fs::rename(tmp, path)
}

/// Owner-only on unix: tracker URLs in these files can carry passkeys.
fn write_private(path: &Path, bytes: &[u8]) -> io::Result<()> {
    use std::io::Write;
    let mut opts = fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
    let mut f = opts.open(path)?;
    f.write_all(bytes)?;
    // Flushed before the rename, or a power cut can leave a renamed but empty file.
    f.sync_all()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_falls_back_and_reads_fields() {
        let c = parse("not json");
        assert_eq!(c.download_dir, default_download_dir());
        assert!(c.trackers.is_empty());

        let c = parse(
            "{\"downloadDir\":\"/x\",\"trackers\":[\"udp://a\",\"\",3],\"corners\":\" Square\"}",
        );
        assert_eq!(c.download_dir, PathBuf::from("/x"));
        assert_eq!(c.trackers, vec!["udp://a"]);
        assert!(c.square_corners);
    }

    #[test]
    fn save_keeps_unknown_keys() {
        let dir = env::temp_dir().join(format!("torlink-cfg-{}", std::process::id()));
        // SAFETY: only this test touches TORLINK_STATE_DIR.
        unsafe { env::set_var("TORLINK_STATE_DIR", &dir) };
        let path = config_file();
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(&path, r#"{"indexers":[{"name":"x"}],"downloadDir":"/old"}"#).unwrap();

        save(&Config {
            download_dir: "/new".into(),
            trackers: vec![],
            square_corners: false,
        })
        .unwrap();
        let v: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(v["indexers"][0]["name"], "x");
        assert_eq!(v["downloadDir"], "/new");

        let utf16: Vec<u8> = [0xff, 0xfe]
            .into_iter()
            .chain("{\"x\":1}".encode_utf16().flat_map(u16::to_le_bytes))
            .collect();
        fs::write(&path, utf16).unwrap();
        save(&load()).unwrap();
        let v: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(v["x"], 1, "UTF-16 config is read, not lost");

        fs::write(&path, "{broken").unwrap();
        save(&load()).unwrap();
        assert_eq!(
            fs::read_to_string(path.with_extension("json.invalid")).unwrap(),
            "{broken"
        );
        fs::remove_dir_all(dir).unwrap();
    }
}
