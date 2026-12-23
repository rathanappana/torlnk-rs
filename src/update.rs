//! Update check and `torlnk update`, both driven by the `repository` URL in
//! Cargo.toml. With the placeholder URL both are off.
//!
//! Releases come from .github/workflows/release.yml, which attaches one raw
//! binary per platform, named `torlnk-<target>` (`.exe` on Windows).

use crate::config;
use serde_json::Value;
use sha2::{Digest, Sha256};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub const REPOSITORY: &str = env!("CARGO_PKG_REPOSITORY");
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
const TARGET: &str = env!("TORLNK_TARGET");
const DAY_SECS: u64 = 24 * 60 * 60;

type Error = Box<dyn std::error::Error + Send + Sync>;

/// "owner/name" when the repository is a real GitHub URL; None while it is the placeholder.
pub fn github_repo(url: &str) -> Option<String> {
    let path = url.trim().trim_end_matches('/').trim_end_matches(".git");
    let path = path.strip_prefix("https://github.com/")?;
    let mut parts = path.split('/');
    let (owner, name) = (parts.next()?, parts.next()?);
    let ok = |s: &str| {
        !s.is_empty()
            && s.bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"-_.".contains(&b))
    };
    (ok(owner) && ok(name) && parts.next().is_none() && owner != "OWNER")
        .then(|| format!("{owner}/{name}"))
}

/// "v1.2.3" → (1, 2, 3, 1); "1.2.3-rc1" → (1, 2, 3, 0), so a release outranks
/// its own prereleases. Anything else is None and never counts as newer.
fn parse_version(v: &str) -> Option<(u64, u64, u64, u8)> {
    let v = v.trim().trim_start_matches('v');
    let (core, pre) = match v.split_once('-') {
        Some((c, _)) => (c, true),
        None => (v.split('+').next()?, false),
    };
    let mut it = core.split('.').map(|p| p.parse::<u64>());
    let parsed = (
        it.next()?.ok()?,
        it.next()?.ok()?,
        it.next()?.ok()?,
        u8::from(!pre),
    );
    it.next().is_none().then_some(parsed)
}

pub fn is_newer(latest: &str, current: &str) -> bool {
    matches!((parse_version(latest), parse_version(current)), (Some(l), Some(c)) if l > c)
}

fn now_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map_or(0, |d| d.as_secs())
}

fn client() -> reqwest::Client {
    reqwest::Client::builder()
        .user_agent(format!("torlnk/{VERSION} (+{REPOSITORY})"))
        .timeout(Duration::from_secs(120))
        .build()
        .expect("static client settings are valid")
}

#[derive(Debug, PartialEq)]
struct Release {
    tag: String,
    /// This platform's binary and its .sha256, when the release has both.
    binary: Option<(String, String)>,
}

async fn latest(repo: &str) -> Result<Release, Error> {
    let res = client()
        .get(format!(
            "https://api.github.com/repos/{repo}/releases/latest"
        ))
        .header("Accept", "application/vnd.github+json")
        .send()
        .await?;
    // GitHub answers 404 both before the first release and for a private repo.
    if res.status() == reqwest::StatusCode::NOT_FOUND {
        return Err(format!("{repo} has no published release yet").into());
    }
    let res = res.error_for_status()?;
    parse_release(&res.text().await?, repo, &asset_name())
}

/// Only download URLs under this repo's own releases count.
fn parse_release(json: &str, repo: &str, asset: &str) -> Result<Release, Error> {
    let v: Value = serde_json::from_str(json)?;
    let tag = v["tag_name"]
        .as_str()
        .ok_or("the release has no tag")?
        .to_string();
    let prefix = format!("https://github.com/{repo}/releases/download/");
    let url = |name: &str| {
        v["assets"]
            .as_array()
            .into_iter()
            .flatten()
            .find(|a| a["name"] == name)
            .and_then(|a| a["browser_download_url"].as_str())
            .filter(|u| u.starts_with(&prefix))
            .map(String::from)
    };
    let binary = url(asset).zip(url(&format!("{asset}.sha256")));
    Ok(Release { tag, binary })
}

fn asset_name() -> String {
    format!("torlnk-{TARGET}{}", std::env::consts::EXE_SUFFIX)
}

/// The TUI's once-a-day check. Some(tag) when a newer release is out. Never errors:
/// an update check is not worth a single word on screen when offline.
/// Off with `"updateCheck": false` in config.json or TORLNK_NO_UPDATE_CHECK=1.
pub async fn check() -> Option<String> {
    let repo = github_repo(REPOSITORY)?;
    if std::env::var_os("TORLNK_NO_UPDATE_CHECK").is_some_and(|v| !v.is_empty() && v != "0") {
        return None;
    }
    let cfg: Value = std::fs::read_to_string(config::config_file())
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default();
    if cfg["updateCheck"] == false {
        return None;
    }
    let stamp = config::data_dir().join("update.json");
    let saved: Value = std::fs::read(&stamp)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default();
    let mut tag = saved["latest"].as_str().unwrap_or_default().to_string();
    if !fresh(saved["checkedAt"].as_u64(), now_secs()) {
        // Stamp failures too, so an offline or rate-limited machine asks once a day, not every launch.
        if let Ok(r) = latest(&repo).await {
            tag = r.tag;
        }
        let _ = config::write_json_atomic(
            &stamp,
            &serde_json::json!({ "checkedAt": now_secs(), "latest": tag }),
        );
    }
    is_newer(&tag, VERSION).then_some(tag)
}

/// Checked within the last day. A stamp from the future (clock moved back) is stale.
fn fresh(checked_at: Option<u64>, now: u64) -> bool {
    checked_at.is_some_and(|at| at <= now && now - at < DAY_SECS)
}

/// `torlnk update`: swap this binary for the latest release's.
pub async fn run() -> Result<(), Error> {
    let repo = github_repo(REPOSITORY).ok_or(
        "updates are off in this build: set `repository` in Cargo.toml to the public GitHub URL and rebuild",
    )?;
    let exe = std::env::current_exe()?;
    let managed = ["/Cellar/", "/nix/store/", "/usr/bin/", "/usr/local/Cellar/"];
    if let Some(m) = managed.iter().find(|m| exe.to_string_lossy().contains(*m)) {
        return Err(format!(
            "{} is managed by a package manager ({m}); update torlnk through it",
            exe.display()
        )
        .into());
    }
    let release = latest(&repo).await?;
    if !is_newer(&release.tag, VERSION) {
        println!("torlnk {VERSION} is the latest.");
        return Ok(());
    }
    let tag = release.tag;
    let Some((url, sha_url)) = release.binary else {
        println!(
            "torlnk {tag} is out, but has no prebuilt binary for {TARGET}. Update with:\n  cargo install --git {REPOSITORY} --locked --force"
        );
        return Ok(());
    };
    // Fail on an unwritable folder before downloading anything.
    let (mut file, new) = temp_beside(&exe)?;
    let result = async {
        println!("Downloading torlnk {tag} for {TARGET}…");
        let get = |u: String| async move {
            client()
                .get(u)
                .send()
                .await?
                .error_for_status()?
                .bytes()
                .await
        };
        let (bytes, sha) = (get(url).await?, get(sha_url).await?);
        let want = String::from_utf8_lossy(&sha)
            .split_whitespace()
            .next()
            .unwrap_or_default()
            .to_lowercase();
        if want.len() != 64 || hex(&Sha256::digest(&bytes)) != want {
            return Err::<(), Error>(
                "the download does not match its published sha256; nothing was changed".into(),
            );
        }
        use std::io::Write;
        file.write_all(&bytes)?;
        file.sync_all()?;
        drop(file);
        swap(&new, &exe)?;
        Ok(())
    }
    .await;
    if result.is_err() {
        let _ = std::fs::remove_file(&new);
    }
    result?;
    println!("Updated torlnk {VERSION} → {tag}.");
    Ok(())
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
}

/// A fresh file next to `exe`, created exclusively (never through a planted symlink), mode 0755.
fn temp_beside(exe: &Path) -> std::io::Result<(std::fs::File, PathBuf)> {
    let new = exe.with_extension(format!("new-{}", std::process::id()));
    let mut opts = std::fs::OpenOptions::new();
    opts.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut opts, 0o755);
    Ok((opts.open(&new)?, new))
}

/// Rename `new` over `exe`: atomic, and allowed while `exe` runs. Windows will not
/// replace a running .exe but will rename it, so the old one steps aside first,
/// and comes back if the swap fails.
fn swap(new: &Path, exe: &Path) -> std::io::Result<()> {
    if cfg!(windows) {
        let old = exe.with_extension("old");
        let _ = std::fs::remove_file(&old);
        std::fs::rename(exe, &old)?;
        if let Err(e) = std::fs::rename(new, exe) {
            let _ = std::fs::rename(&old, exe);
            return Err(e);
        }
        return Ok(());
    }
    std::fs::rename(new, exe)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repo_from_url() {
        assert_eq!(
            github_repo("https://github.com/me/torlnk").as_deref(),
            Some("me/torlnk")
        );
        assert_eq!(
            github_repo("https://github.com/me/torlnk.git/").as_deref(),
            Some("me/torlnk")
        );
        assert_eq!(github_repo("https://github.com/OWNER/torlnk"), None);
        assert_eq!(github_repo("https://gitlab.com/me/x"), None);
        assert_eq!(github_repo("https://github.com/me"), None);
        assert_eq!(github_repo("https://github.com/me/x/tree/main"), None);
        assert_eq!(github_repo("https://github.com/me/x?y=1"), None);
        assert_eq!(github_repo(""), None);
    }

    #[test]
    fn versions() {
        assert!(is_newer("v0.2.0", "0.1.9"));
        assert!(is_newer("1.0.0", "0.99.99"));
        assert!(!is_newer("v0.1.0", "0.1.0"));
        assert!(!is_newer("v0.1.0", "0.2.0"));
        assert!(!is_newer("latest", "0.1.0"));
        assert!(!is_newer("v1.2", "0.1.0"));
        assert!(!is_newer("v1.2.3.4", "0.1.0"));
        assert!(
            is_newer("v0.2.0", "0.2.0-rc1"),
            "a release outranks its prerelease"
        );
        assert!(!is_newer("v0.2.0-rc1", "0.2.0"));
        assert_eq!(parse_version("v1.2.3+build5"), Some((1, 2, 3, 1)));
    }

    #[test]
    fn stamp_freshness() {
        assert!(fresh(Some(1000), 1000 + DAY_SECS - 1));
        assert!(!fresh(Some(1000), 1000 + DAY_SECS));
        assert!(!fresh(Some(5000), 1000), "a stamp from the future is stale");
        assert!(!fresh(None, 1000));
    }

    #[test]
    fn release_json() {
        let d = "https://github.com/me/t/releases/download/v0.2.0";
        let json = format!(
            r#"{{"tag_name":"v0.2.0","assets":[
            {{"name":"torlnk-x","browser_download_url":"{d}/torlnk-x"}},
            {{"name":"torlnk-x.sha256","browser_download_url":"{d}/torlnk-x.sha256"}},
            {{"name":"torlnk-y","browser_download_url":"{d}/torlnk-y"}},
            {{"name":"torlnk-z","browser_download_url":"https://evil.example/torlnk-z"}},
            {{"name":"torlnk-z.sha256","browser_download_url":"https://evil.example/torlnk-z.sha256"}}]}}"#
        );
        let r = parse_release(&json, "me/t", "torlnk-x").unwrap();
        assert_eq!(r.tag, "v0.2.0");
        assert_eq!(
            r.binary,
            Some((format!("{d}/torlnk-x"), format!("{d}/torlnk-x.sha256")))
        );
        assert_eq!(
            parse_release(&json, "me/t", "torlnk-y").unwrap().binary,
            None,
            "no checksum, no binary"
        );
        assert_eq!(
            parse_release(&json, "me/t", "torlnk-z").unwrap().binary,
            None,
            "foreign host"
        );
        assert!(parse_release(r#"{"message":"Not Found"}"#, "me/t", "x").is_err());
        assert!(parse_release("<html>", "me/t", "x").is_err());
        assert!(asset_name().starts_with("torlnk-"));
    }

    #[test]
    fn swaps_file_in_place() {
        let dir = std::env::temp_dir().join(format!("torlnk-update-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let exe = dir.join("torlnk");
        std::fs::write(&exe, b"old").unwrap();
        let (mut f, new) = temp_beside(&exe).unwrap();
        assert!(temp_beside(&exe).is_err(), "never reuses an existing file");
        std::io::Write::write_all(&mut f, b"new").unwrap();
        drop(f);
        swap(&new, &exe).unwrap();
        assert_eq!(std::fs::read(&exe).unwrap(), b"new");
        assert!(!new.exists());
        assert_eq!(hex(&Sha256::digest(b"abc"))[..8], *"ba7816bf");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn placeholder_disables_updates() {
        // Until the repository is set, nothing may reach the network.
        if github_repo(REPOSITORY).is_none() {
            assert!(
                tokio::runtime::Runtime::new()
                    .unwrap()
                    .block_on(check())
                    .is_none()
            );
        }
    }
}

#[cfg(test)]
mod live {
    /// Real network: `cargo test -- --ignored latest_release`. Reads a public repo's latest release.
    #[tokio::test]
    #[ignore]
    async fn latest_release() {
        let r = super::latest("ikatson/rqbit").await.unwrap();
        assert!(super::parse_version(&r.tag).is_some(), "tag {}", r.tag);
        assert!(r.binary.is_none(), "rqbit does not name assets torlnk-*");
    }
}
