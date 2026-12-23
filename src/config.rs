//! Where torlnk keeps its state, and config.json.
//!
//! Platform folders laid out as env-paths lays them (XDG on Linux, Library on macOS), named torlnk.
//! The port keeps its own folders, so it can sit beside the Node torlink.

use serde_json::{Map, Value};
use std::env;
use std::ffi::OsString;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

const APP: &str = "torlnk";

/// An environment lookup that treats an empty variable as unset, as env-paths does.
type Env<'a> = &'a dyn Fn(&str) -> Option<OsString>;

fn var(name: &str) -> Option<OsString> {
    env::var_os(name).filter(|v| !v.is_empty())
}

/// Print why torlnk cannot start safely, and stop.
fn die(msg: &str) -> ! {
    eprintln!("torlnk: {msg}");
    std::process::exit(2)
}

/// Without a home folder there is no private place for state. The shared temp
/// folder is not one: another user could plant a config there, proxy included.
fn no_home() -> PathBuf {
    die("HOME is not set; set it, or point TORLNK_STATE_DIR at a private folder")
}

fn home_in(get: Env) -> Option<PathBuf> {
    get("HOME").map(PathBuf::from)
}

fn home() -> PathBuf {
    home_in(&var).unwrap_or_else(no_home)
}

/// (config dir, data dir), as env-paths("torlnk", { suffix: "" }) gives them.
fn base_dirs_in(get: Env, os: &str) -> (PathBuf, PathBuf) {
    if let Some(dir) = get("TORLNK_STATE_DIR") {
        let dir = PathBuf::from(dir);
        return (dir.join("config"), dir.join("data"));
    }
    let home = || home_in(get).unwrap_or_else(no_home);
    let or_home =
        |v: &str, fallback: &str| get(v).map_or_else(|| home().join(fallback), PathBuf::from);
    match os {
        "macos" => {
            let lib = home().join("Library");
            (
                lib.join("Preferences").join(APP),
                lib.join("Application Support").join(APP),
            )
        }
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

/// The SOCKS5 proxy every connection goes through, when one is set:
/// TORLNK_PROXY, else `"proxy"` in config.json.
///
/// A value that is set but unusable ends the program. A privacy setting must
/// fail closed: a typo must never mean "connect directly".
pub fn proxy() -> Option<String> {
    static PROXY: std::sync::OnceLock<Option<String>> = std::sync::OnceLock::new();
    PROXY
        .get_or_init(|| {
            // Tests must not pick up the developer's own proxy.
            if cfg!(test) {
                return None;
            }
            let env = |n| var(n).map(|v| v.to_string_lossy().into_owned());
            let file = config_file();
            let text = match fs::read(&file) {
                Ok(bytes) => {
                    // It may hold the proxy password; a hand-made file is often 0644.
                    #[cfg(unix)]
                    let _ = fs::set_permissions(
                        &file,
                        std::os::unix::fs::PermissionsExt::from_mode(0o600),
                    );
                    Some(decode(&bytes))
                }
                Err(e) if e.kind() == io::ErrorKind::NotFound => None,
                Err(e) => die(&format!("cannot read {}: {e}", file.display())),
            };
            let raw = env("TORLNK_PROXY")
                .map(Ok)
                .or_else(|| config_proxy(text.as_ref().map(|t| t.as_deref())).transpose())
                // The usual variable for a SOCKS proxy. Without this, the search
                // requests would honour it and the torrent traffic would not.
                .or_else(|| {
                    ["ALL_PROXY", "all_proxy"]
                        .into_iter()
                        .find_map(env)
                        .filter(|p| p.trim_start().starts_with("socks5"))
                        .map(Ok)
                })
                .transpose()
                .and_then(|raw| parse_proxy(raw.as_deref().unwrap_or("")));
            raw.unwrap_or_else(|e| die(&format!("{e} (config: {})", file.display())))
        })
        .clone()
}

/// The `"proxy"` value of config.json. `None` is "no file", `Some(None)` is a
/// file that is not text.
///
/// A file that cannot be understood is an error, not "no proxy": the user may
/// have set one in it, and connecting directly would betray that.
fn config_proxy(text: Option<Option<&str>>) -> Result<Option<String>, String> {
    let Some(text) = text else {
        return Ok(None);
    };
    let unreadable = "config.json is not valid JSON, so its proxy setting is unknown; \
                      fix or remove the file";
    let v: Value = serde_json::from_str(text.ok_or(unreadable)?).map_err(|_| unreadable)?;
    match &v["proxy"] {
        Value::Null => Ok(None),
        Value::String(s) => Ok(Some(s.clone())),
        _ => Err("\"proxy\" in config.json must be text, like \"socks5://host:port\"".into()),
    }
}

/// `socks5://[user:pass@]host:port`, normalised to `socks5h://` so that host
/// names are resolved by the proxy and never by the local DNS. Empty is "no proxy".
fn parse_proxy(raw: &str) -> Result<Option<String>, String> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Ok(None);
    }
    let bad = || {
        // The value may hold a password, so the message does not echo it.
        "the proxy setting must look like socks5://host:port \
         or socks5://user:password@host:port; refusing to connect without it"
            .to_string()
    };
    let rest = raw
        .strip_prefix("socks5h://")
        .or_else(|| raw.strip_prefix("socks5://"))
        .ok_or_else(bad)?;
    let host_port = rest.rsplit_once('@').map_or(rest, |(_, hp)| hp);
    let (host, port) = host_port.rsplit_once(':').ok_or_else(bad)?;
    if host.is_empty() || port.parse::<u16>().map_or(true, |p| p == 0) || rest.contains(['/', ' '])
    {
        return Err(bad());
    }
    Ok(Some(format!("socks5h://{rest}")))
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

/// Save the fields torlnk owns, keeping any keys written by hand (indexers, seasonal...).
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
        private_dir(dir)?;
    }
    let tmp = path.with_extension("tmp");
    write_private(&tmp, &serde_json::to_vec_pretty(value)?)?;
    fs::rename(tmp, path)
}

/// Create a state folder that only its owner can enter, and tighten one that
/// exists. librqbit writes its own files (session, DHT table) with default
/// permissions; a closed folder covers those too.
pub fn private_dir(dir: &Path) -> io::Result<()> {
    fs::create_dir_all(dir)?;
    #[cfg(unix)]
    fs::set_permissions(dir, std::os::unix::fs::PermissionsExt::from_mode(0o700))?;
    Ok(())
}

/// Owner-only on unix: tracker URLs in these files can carry passkeys.
fn write_private(path: &Path, bytes: &[u8]) -> io::Result<()> {
    use std::io::Write;
    let mut opts = fs::OpenOptions::new();
    opts.write(true).create(true).truncate(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o600);
    let mut f = opts.open(path)?;
    // The mode above only applies to a new file; tighten one that existed.
    #[cfg(unix)]
    f.set_permissions(std::os::unix::fs::PermissionsExt::from_mode(0o600))?;
    f.write_all(bytes)?;
    // Flushed before the rename, or a power cut can leave a renamed but empty file.
    f.sync_all()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn env_of(vars: &'static [(&'static str, &'static str)]) -> impl Fn(&str) -> Option<OsString> {
        move |k| {
            vars.iter()
                .find(|(n, v)| *n == k && !v.is_empty())
                .map(|(_, v)| v.into())
        }
    }

    fn scratch(name: &str) -> PathBuf {
        let d = env::temp_dir().join(format!("torlnk-cfg-{name}-{}", std::process::id()));
        let _ = fs::remove_dir_all(&d);
        fs::create_dir_all(&d).unwrap();
        d
    }

    fn cfg(dir: &str) -> Config {
        Config {
            download_dir: dir.into(),
            trackers: vec!["udp://t".into()],
            square_corners: false,
        }
    }

    #[test]
    fn linux_paths_follow_xdg_then_home() {
        let e = env_of(&[("HOME", "/h")]);
        assert_eq!(
            base_dirs_in(&e, "linux"),
            ("/h/.config/torlnk".into(), "/h/.local/share/torlnk".into())
        );
        let e = env_of(&[
            ("HOME", "/h"),
            ("XDG_CONFIG_HOME", "/c"),
            ("XDG_DATA_HOME", ""),
        ]);
        assert_eq!(
            base_dirs_in(&e, "linux"),
            ("/c/torlnk".into(), "/h/.local/share/torlnk".into()),
            "an empty XDG var falls back to home"
        );
        let e = env_of(&[
            ("HOME", "/h"),
            ("TORLNK_STATE_DIR", "/s"),
            ("XDG_CONFIG_HOME", "/c"),
        ]);
        assert_eq!(
            base_dirs_in(&e, "linux"),
            ("/s/config".into(), "/s/data".into()),
            "the override wins on every OS"
        );
    }

    #[test]
    fn macos_paths() {
        let e = env_of(&[("HOME", "/h")]);
        assert_eq!(
            base_dirs_in(&e, "macos"),
            (
                "/h/Library/Preferences/torlnk".into(),
                "/h/Library/Application Support/torlnk".into()
            )
        );
    }

    #[test]
    fn home_is_never_guessed() {
        assert_eq!(home_in(&env_of(&[("HOME", "/h")])), Some("/h".into()));
        assert_eq!(home_in(&env_of(&[("HOME", "")])), None);
        assert_eq!(
            home_in(&env_of(&[])),
            None,
            "no fallback to a shared folder"
        );
    }

    #[test]
    fn unreadable_config_is_an_error_not_no_proxy() {
        assert_eq!(config_proxy(None), Ok(None), "no file");
        assert_eq!(config_proxy(Some(Some("{}"))), Ok(None));
        assert_eq!(config_proxy(Some(Some(r#"{"proxy":null}"#))), Ok(None));
        assert_eq!(
            config_proxy(Some(Some(r#"{"proxy":"socks5://h:1"}"#))),
            Ok(Some("socks5://h:1".into()))
        );
        for bad in [
            Some(r#"{"proxy":"socks5://h:1""#),
            Some(r#"{"proxy":1080}"#),
            Some(r#"{"proxy":["socks5://h:1"]}"#),
            Some(""),
            None,
        ] {
            assert!(config_proxy(Some(bad)).is_err(), "{bad:?}");
        }
    }

    #[cfg(unix)]
    #[test]
    fn state_folders_and_files_are_owner_only() {
        use std::os::unix::fs::PermissionsExt;
        let dir = env::temp_dir().join(format!("torlnk-private-{}", std::process::id()));
        fs::create_dir_all(&dir).unwrap();
        fs::set_permissions(&dir, fs::Permissions::from_mode(0o755)).unwrap();
        let file = dir.join("f");
        fs::write(&file, "old").unwrap();
        fs::set_permissions(&file, fs::Permissions::from_mode(0o644)).unwrap();
        private_dir(&dir).unwrap();
        write_private(&file, b"new").unwrap();
        let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
        assert_eq!((mode(&dir), mode(&file)), (0o700, 0o600));
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn proxy_is_validated_and_resolves_names_remotely() {
        assert_eq!(parse_proxy("  "), Ok(None));
        for (raw, want) in [
            ("socks5://127.0.0.1:9050", "socks5h://127.0.0.1:9050"),
            (" socks5h://host:1080 ", "socks5h://host:1080"),
            ("socks5://u:p@ss@[::1]:1080", "socks5h://u:p@ss@[::1]:1080"),
        ] {
            assert_eq!(parse_proxy(raw), Ok(Some(want.into())), "{raw}");
        }
        for raw in [
            "127.0.0.1:9050",
            "http://h0st:8080",
            "socks4://h0st:1080",
            "socks5://h0st",
            "socks5://:1080",
            "socks5://h0st:0",
            "socks5://h0st:99999",
            "socks5://h0st:1080/path",
        ] {
            let e = parse_proxy(raw).unwrap_err();
            assert!(!e.contains(raw), "message never echoes the value: {e}");
        }
    }

    #[test]
    fn parse_falls_back_and_reads_fields() {
        let c = parse("not json");
        assert_eq!(c.download_dir, default_download_dir());
        assert!(c.trackers.is_empty());
        assert!(!c.square_corners);

        let c = parse(r#"{"downloadDir":"","trackers":"udp://a","corners":"round"}"#);
        assert_eq!(c.download_dir, default_download_dir());
        assert!(c.trackers.is_empty());
        assert!(!c.square_corners);

        let c = parse(
            "{\"downloadDir\":\"/x\",\"trackers\":[\"udp://a\",\"\",3],\"corners\":\" Square\"}",
        );
        assert_eq!(c.download_dir, PathBuf::from("/x"));
        assert_eq!(c.trackers, vec!["udp://a"]);
        assert!(c.square_corners);
    }

    #[test]
    fn decode_handles_boms_and_rejects_garbage() {
        let utf16 = |le: bool| -> Vec<u8> {
            let bom = if le { [0xff, 0xfe] } else { [0xfe, 0xff] };
            bom.into_iter()
                .chain(
                    "{\"é\":1}"
                        .encode_utf16()
                        .flat_map(|u| if le { u.to_le_bytes() } else { u.to_be_bytes() }),
                )
                .collect()
        };
        assert_eq!(decode(&utf16(true)).unwrap(), "{\"é\":1}");
        assert_eq!(decode(&utf16(false)).unwrap(), "{\"é\":1}");
        assert_eq!(decode("\u{feff}{}".as_bytes()).unwrap(), "{}");
        assert_eq!(decode(b"").unwrap(), "");
        assert_eq!(decode(&[0xff, 0xfe, 0x00, 0xd8]), None, "lone surrogate");
        assert_eq!(decode(&[b'{', 0xc3, 0x28]), None, "invalid UTF-8");
    }

    #[test]
    fn save_merges_and_is_owner_only() {
        let dir = scratch("merge");
        let path = dir.join("sub/config.json");
        save_to(&path, &cfg("/a")).unwrap();
        assert_eq!(load_from(&path).download_dir, PathBuf::from("/a"));

        fs::write(
            &path,
            r#"{"indexers":[{"name":"x"}],"downloadDir":"/old","corners":"square"}"#,
        )
        .unwrap();
        save_to(&path, &cfg("/new")).unwrap();
        let v: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(v["indexers"][0]["name"], "x");
        assert_eq!(v["downloadDir"], "/new");
        assert_eq!(v["trackers"][0], "udp://t");
        assert_eq!(
            v["corners"], "square",
            "hand-set keys torlnk reads are kept too"
        );
        assert!(!path.with_extension("tmp").exists());
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(&path).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }

        fs::write(&path, "[1]").unwrap();
        save_to(&path, &cfg("/b")).unwrap();
        assert_eq!(
            load_from(&path).download_dir,
            PathBuf::from("/b"),
            "valid non-object JSON is replaced, as in Node"
        );
        fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn save_reads_utf16_and_sets_aside_garbage() {
        let dir = scratch("aside");
        let path = dir.join("config.json");
        let utf16: Vec<u8> = [0xff, 0xfe]
            .into_iter()
            .chain("{\"x\":1}".encode_utf16().flat_map(u16::to_le_bytes))
            .collect();
        fs::write(&path, utf16).unwrap();
        save_to(&path, &load_from(&path)).unwrap();
        let v: Value = serde_json::from_str(&fs::read_to_string(&path).unwrap()).unwrap();
        assert_eq!(v["x"], 1, "UTF-16 config is read, not lost");

        fs::write(&path, "{broken").unwrap();
        save_to(&path, &load_from(&path)).unwrap();
        let aside = path.with_extension("json.invalid");
        assert_eq!(fs::read_to_string(&aside).unwrap(), "{broken");
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            assert_eq!(
                fs::metadata(&aside).unwrap().permissions().mode() & 0o777,
                0o600
            );
        }

        // Set-aside that cannot be written stops the save instead of losing the file.
        fs::write(&path, "{broken again").unwrap();
        fs::remove_file(&aside).unwrap();
        fs::create_dir(&aside).unwrap();
        assert!(save_to(&path, &cfg("/c")).is_err());
        assert_eq!(fs::read_to_string(&path).unwrap(), "{broken again");
        fs::remove_dir_all(dir).unwrap();
    }
}
