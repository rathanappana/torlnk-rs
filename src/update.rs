//! Update check and `torlnk update`, both driven by the `repository` URL in
//! Cargo.toml. With the placeholder URL both are off.
//!
//! Releases come from .github/workflows/release.yml, which attaches one raw
//! binary per platform, named `torlnk-<target>` (`.exe` on Windows).

use crate::config;
use serde_json::Value;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

pub const REPOSITORY: &str = env!("CARGO_PKG_REPOSITORY");
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
const TARGET: &str = env!("TORLINK_TARGET");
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

/// "v1.2.3" or "1.2.3" → (1, 2, 3). Anything else is None, so it never counts as newer.
fn parse_version(v: &str) -> Option<(u64, u64, u64)> {
    let mut it = v
        .trim()
        .trim_start_matches('v')
        .split(['.', '-', '+'])
        .map(|p| p.parse::<u64>());
    Some((it.next()?.ok()?, it.next()?.ok()?, it.next()?.ok()?))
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
        .user_agent(format!("torlink/{VERSION} (+{REPOSITORY})"))
        .timeout(Duration::from_secs(30))
        .build()
        .expect("static client settings are valid")
}

/// The latest release: (tag, download URL of this platform's binary, if attached).
async fn latest(repo: &str) -> Result<(String, Option<String>), Error> {
    let res = client()
        .get(format!(
            "https://api.github.com/repos/{repo}/releases/latest"
        ))
        .header("Accept", "application/vnd.github+json")
        .send()
        .await?
        .error_for_status()?;
    parse_release(&res.text().await?, &asset_name())
}

fn parse_release(json: &str, asset: &str) -> Result<(String, Option<String>), Error> {
    let v: Value = serde_json::from_str(json)?;
    let tag = v["tag_name"]
        .as_str()
        .ok_or("the release has no tag")?
        .to_string();
    let url = v["assets"]
        .as_array()
        .into_iter()
        .flatten()
        .find(|a| a["name"] == asset);
    Ok((
        tag,
        url.and_then(|a| a["browser_download_url"].as_str())
            .map(String::from),
    ))
}

fn asset_name() -> String {
    format!("torlnk-{TARGET}{}", std::env::consts::EXE_SUFFIX)
}

/// The TUI's once-a-day check. Some(tag) when a newer release is out. Never errors:
/// an update check is not worth a single word on screen when offline.
/// Off with `"updateCheck": false` in config.json or TORLINK_NO_UPDATE_CHECK=1.
pub async fn check() -> Option<String> {
    let repo = github_repo(REPOSITORY)?;
    if std::env::var_os("TORLINK_NO_UPDATE_CHECK").is_some_and(|v| !v.is_empty() && v != "0") {
        return None;
    }
    let cfg: Value = std::fs::read_to_string(config::config_file())
        .ok()
        .and_then(|t| serde_json::from_str(&t).ok())
        .unwrap_or_default();
    if cfg["updateCheck"] == false {
        return None;
    }
    let stamp = config::data_dir().join("rs").join("update.json");
    let saved: Value = std::fs::read(&stamp)
        .ok()
        .and_then(|b| serde_json::from_slice(&b).ok())
        .unwrap_or_default();
    let tag = match saved["checkedAt"].as_u64() {
        Some(at) if now_secs().saturating_sub(at) < DAY_SECS => {
            saved["latest"].as_str()?.to_string()
        }
        _ => {
            let (tag, _) = latest(&repo).await.ok()?;
            let _ = config::write_json_atomic(
                &stamp,
                &serde_json::json!({ "checkedAt": now_secs(), "latest": tag }),
            );
            tag
        }
    };
    is_newer(&tag, VERSION).then_some(tag)
}

/// `torlnk update`: swap this binary for the latest release's.
pub async fn run() -> Result<(), Error> {
    let repo = github_repo(REPOSITORY).ok_or(
        "updates are off in this build: set `repository` in Cargo.toml to the public GitHub URL and rebuild",
    )?;
    let (tag, url) = latest(&repo).await?;
    if !is_newer(&tag, VERSION) {
        println!("torlnk {VERSION} is the latest.");
        return Ok(());
    }
    let Some(url) = url else {
        println!(
            "torlnk {tag} is out, but has no prebuilt binary for {TARGET}. Update with:\n  cargo install --git {REPOSITORY} --locked --force"
        );
        return Ok(());
    };
    println!("Downloading torlnk {tag} for {TARGET}…");
    let bytes = client()
        .get(&url)
        .send()
        .await?
        .error_for_status()?
        .bytes()
        .await?;
    // ponytail: trusts TLS to GitHub for integrity; add a sha256 asset check if releases move elsewhere.
    if bytes.len() < 1_000_000 {
        return Err(format!(
            "the download is only {} bytes, not a torlnk binary",
            bytes.len()
        )
        .into());
    }
    let exe = std::env::current_exe()?;
    replace(&exe, &bytes)?;
    println!("Updated torlnk {VERSION} → {tag}.");
    Ok(())
}

/// Write beside the binary, then rename over it: the swap is atomic, and a
/// running binary can be replaced this way. Windows will not overwrite a
/// running .exe, but will rename it, so the old one steps aside first.
fn replace(exe: &std::path::Path, bytes: &[u8]) -> std::io::Result<()> {
    let new = exe.with_extension("new");
    std::fs::write(&new, bytes)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&new, std::fs::Permissions::from_mode(0o755))?;
    }
    if cfg!(windows) {
        let old = exe.with_extension("old");
        let _ = std::fs::remove_file(&old);
        std::fs::rename(exe, &old)?;
    }
    std::fs::rename(&new, exe)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn repo_from_url() {
        assert_eq!(
            github_repo("https://github.com/me/torlink-rs").as_deref(),
            Some("me/torlink-rs")
        );
        assert_eq!(
            github_repo("https://github.com/me/torlink-rs.git/").as_deref(),
            Some("me/torlink-rs")
        );
        assert_eq!(github_repo("https://github.com/OWNER/torlink-rs"), None);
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
        assert_eq!(parse_version("v1.2.3-rc1"), Some((1, 2, 3)));
    }

    #[test]
    fn release_json() {
        let json = r#"{"tag_name":"v0.2.0","assets":[
            {"name":"torlnk-x86_64-pc-windows-msvc.exe","browser_download_url":"https://x/w"},
            {"name":"torlnk-x86_64-unknown-linux-gnu","browser_download_url":"https://x/l"}]}"#;
        let (tag, url) = parse_release(json, "torlnk-x86_64-unknown-linux-gnu").unwrap();
        assert_eq!(
            (tag.as_str(), url.as_deref()),
            ("v0.2.0", Some("https://x/l"))
        );
        assert_eq!(
            parse_release(json, "torlnk-aarch64-apple-darwin")
                .unwrap()
                .1,
            None
        );
        assert!(parse_release(r#"{"message":"Not Found"}"#, "x").is_err());
        assert!(parse_release("<html>", "x").is_err());
        assert!(asset_name().starts_with("torlnk-"));
    }

    #[test]
    fn replaces_file_in_place() {
        let dir = std::env::temp_dir().join(format!("torlink-update-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let exe = dir.join("torlnk");
        std::fs::write(&exe, b"old").unwrap();
        replace(&exe, b"new").unwrap();
        assert_eq!(std::fs::read(&exe).unwrap(), b"new");
        assert!(!exe.with_extension("new").exists());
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
        let (tag, asset) = super::latest("ikatson/rqbit").await.unwrap();
        assert!(super::parse_version(&tag).is_some(), "tag {tag}");
        assert!(asset.is_none(), "rqbit does not name assets torlnk-*");
    }
}
