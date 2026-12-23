//! Where torlink keeps its state, and config.json.
//!
//! Paths match the Node version's env-paths layout so both read the same files.

use serde_json::{Map, Value};
use std::env;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

const APP: &str = "torlink";

fn home() -> PathBuf {
    env::var_os("HOME")
        .or_else(|| env::var_os("USERPROFILE"))
        .map(PathBuf::from)
        .unwrap_or_default()
}

fn xdg(var: &str, fallback: &str) -> PathBuf {
    match env::var_os(var) {
        Some(v) if !v.is_empty() => PathBuf::from(v),
        _ => home().join(fallback),
    }
}

/// (config dir, data dir), as env-paths("torlink", { suffix: "" }) gives them.
fn base_dirs() -> (PathBuf, PathBuf) {
    if let Some(dir) = env::var_os("TORLINK_STATE_DIR") {
        let dir = PathBuf::from(dir);
        return (dir.join("config"), dir.join("data"));
    }
    if cfg!(target_os = "macos") {
        let lib = home().join("Library");
        (lib.join("Preferences").join(APP), lib.join("Application Support").join(APP))
    } else if cfg!(windows) {
        let roaming = env::var_os("APPDATA").map(PathBuf::from).unwrap_or_else(|| home().join("AppData/Roaming"));
        let local = env::var_os("LOCALAPPDATA").map(PathBuf::from).unwrap_or_else(|| home().join("AppData/Local"));
        (roaming.join(APP).join("Config"), local.join(APP).join("Data"))
    } else {
        (xdg("XDG_CONFIG_HOME", ".config").join(APP), xdg("XDG_DATA_HOME", ".local/share").join(APP))
    }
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
    let v: Value = serde_json::from_str(text.trim_start_matches('\u{feff}')).unwrap_or(Value::Null);
    Config {
        download_dir: v["downloadDir"]
            .as_str()
            .filter(|s| !s.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(default_download_dir),
        trackers: v["trackers"]
            .as_array()
            .map(|a| a.iter().filter_map(|t| t.as_str()).filter(|t| !t.is_empty()).map(String::from).collect())
            .unwrap_or_default(),
        square_corners: v["corners"].as_str().is_some_and(|c| c.trim().eq_ignore_ascii_case("square")),
    }
}

pub fn load() -> Config {
    parse(&fs::read_to_string(config_file()).unwrap_or_default())
}

/// Save the fields torlink owns, keeping any keys written by hand (indexers, seasonal...).
/// A file that does not parse is set aside as config.json.invalid before it is replaced.
pub fn save(cfg: &Config) -> io::Result<()> {
    let path = config_file();
    let mut obj = Map::new();
    if let Ok(text) = fs::read_to_string(&path) {
        match serde_json::from_str::<Value>(text.trim_start_matches('\u{feff}')) {
            Ok(Value::Object(m)) => obj = m,
            Ok(_) => {}
            Err(_) => fs::write(path.with_extension("json.invalid"), &text)?,
        }
    }
    obj.insert("downloadDir".into(), cfg.download_dir.to_string_lossy().into());
    obj.insert("trackers".into(), cfg.trackers.clone().into());
    write_json_atomic(&path, &Value::Object(obj))
}

/// Write via a temp file and rename, so a crash never leaves half a file.
pub fn write_json_atomic(path: &Path, value: &Value) -> io::Result<()> {
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    let tmp = path.with_extension("tmp");
    fs::write(&tmp, serde_json::to_vec_pretty(value)?)?;
    fs::rename(tmp, path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parse_falls_back_and_reads_fields() {
        let c = parse("not json");
        assert_eq!(c.download_dir, default_download_dir());
        assert!(c.trackers.is_empty());

        let c = parse("\u{feff}{\"downloadDir\":\"/x\",\"trackers\":[\"udp://a\",\"\",3],\"corners\":\" Square\"}");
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

        save(&Config { download_dir: "/new".into(), trackers: vec![], square_corners: false }).unwrap();
        let v: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(v["indexers"][0]["name"], "x");
        assert_eq!(v["downloadDir"], "/new");

        fs::write(&path, "{broken").unwrap();
        save(&load()).unwrap();
        assert_eq!(fs::read_to_string(path.with_extension("json.invalid")).unwrap(), "{broken");
        fs::remove_dir_all(dir).unwrap();
    }
}
