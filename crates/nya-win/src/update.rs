//! Updates from GitHub Releases: the latest release of a repository (stable
//! or beta channel), version comparison, and downloading its installer checked
//! against the `.sha256` file published next to it (scripts/release-lib.ps1
//! writes both).
//!
//! Installers are the `*_x64-setup.exe` assets.

use std::path::{Path, PathBuf};

use anyhow::{anyhow, bail, Context, Result};
use serde::{Deserialize, Serialize};

use crate::package;

/// NyaRemoteControl for Windows (the program and the host service are one
/// product). It used to be NyaRemoteControl-server, which GitHub redirects
/// here, so hosts from before the merge still find the new releases.
pub const WINDOWS_REPO: &str = "stevennight/NyaRemoteControl-windows";

/// Release update channel.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Channel {
    /// Stable releases only (skips drafts and pre-releases).
    #[default]
    Stable,
    /// Beta channel: includes both pre-releases and stable releases, picking the highest SemVer.
    Beta,
}

impl Channel {
    pub fn parse(s: &str) -> Option<Self> {
        match s.trim().to_ascii_lowercase().as_str() {
            "stable" => Some(Self::Stable),
            "beta" => Some(Self::Beta),
            _ => None,
        }
    }

    pub fn as_str(self) -> &'static str {
        match self {
            Self::Stable => "stable",
            Self::Beta => "beta",
        }
    }

    /// Smart default when the user has not explicitly chosen a channel:
    /// pre-release builds default to `Beta`; stable builds default to `Stable`.
    pub fn default_for_version(version: &str) -> Self {
        if is_prerelease(version) {
            Self::Beta
        } else {
            Self::Stable
        }
    }

    /// Resolve an optional persisted channel string with smart fallback based on `current_version`.
    pub fn resolve(configured: Option<&str>, current_version: &str) -> Self {
        configured
            .and_then(Self::parse)
            .unwrap_or_else(|| Self::default_for_version(current_version))
    }
}

/// Returns `true` if `version` has a SemVer pre-release suffix (e.g. `0.11.13-beta.1`).
pub fn is_prerelease(version: &str) -> bool {
    parse_version(version).is_some_and(|(_, pre)| pre.is_some())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Release {
    /// Without the leading `v`.
    pub version: String,
    /// Release notes (Markdown).
    pub notes: String,
    /// The release's web page.
    pub page: String,
    pub installer: Asset,
    /// The `<installer>.sha256` asset.
    pub sha256: Asset,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Asset {
    pub name: String,
    pub url: String,
    pub size: u64,
}

#[derive(Deserialize)]
struct GhRelease {
    tag_name: String,
    #[serde(default)]
    body: Option<String>,
    html_url: String,
    #[serde(default)]
    draft: bool,
    #[serde(default)]
    prerelease: bool,
    assets: Vec<GhAsset>,
}

#[derive(Deserialize)]
struct GhAsset {
    name: String,
    browser_download_url: String,
    size: u64,
}

/// The latest regular (stable) release of `repo` ("owner/name").
pub fn latest(repo: &str) -> Result<Release> {
    latest_for_channel(repo, Channel::Stable)
}

/// The latest release of `repo` ("owner/name") on the requested update `channel`.
pub fn latest_for_channel(repo: &str, channel: Channel) -> Result<Release> {
    match channel {
        Channel::Stable => {
            let url = format!("https://api.github.com/repos/{repo}/releases/latest");
            let body = package::fetch(&url, 4 << 20).context("查询最新版本")?;
            parse_release(&body)
        }
        Channel::Beta => {
            let url = format!("https://api.github.com/repos/{repo}/releases?per_page=30");
            let body = package::fetch(&url, 4 << 20).context("查询测试版与最新版本")?;
            parse_latest_for_beta(&body)
        }
    }
}

fn parse_release(json: &[u8]) -> Result<Release> {
    let r: GhRelease = serde_json::from_slice(json).context("解析版本信息")?;
    build_release(r, false)
}

fn parse_latest_for_beta(json: &[u8]) -> Result<Release> {
    let list: Vec<GhRelease> = serde_json::from_slice(json).context("解析版本列表")?;
    let mut best: Option<Release> = None;
    for r in list {
        if r.draft {
            continue;
        }
        let Ok(candidate) = build_release(r, true) else {
            continue;
        };
        let replace = match &best {
            None => true,
            Some(cur) => match (parse_version(&candidate.version), parse_version(&cur.version)) {
                (Some(a), Some(b)) => cmp_version(&a, &b) == std::cmp::Ordering::Greater,
                _ => false,
            },
        };
        if replace {
            best = Some(candidate);
        }
    }
    best.ok_or_else(|| anyhow!("没有找到可用的 Beta 或正式版安装包"))
}

fn build_release(r: GhRelease, allow_prerelease: bool) -> Result<Release> {
    if r.draft {
        bail!("最新版本是草稿");
    }
    let version = r.tag_name.trim().trim_start_matches('v').to_owned();
    let Some((_, pre)) = parse_version(&version) else {
        bail!("发布版本号格式无效：{}", r.tag_name);
    };
    if !allow_prerelease && (r.prerelease || pre.is_some()) {
        bail!("最新版本是草稿或预发布版");
    }
    let asset = |pred: &dyn Fn(&str) -> bool| {
        r.assets.iter().find(|a| pred(&a.name)).map(|a| Asset { name: a.name.clone(), url: a.browser_download_url.clone(), size: a.size })
    };
    let installer = asset(&|n| n.ends_with("_x64-setup.exe")).ok_or_else(|| anyhow!("{} 没有安装包", r.tag_name))?;
    let sha_name = format!("{}.sha256", installer.name);
    let sha256 = asset(&|n| n == sha_name).ok_or_else(|| anyhow!("{} 没有安装包的校验文件", r.tag_name))?;
    Ok(Release {
        version,
        notes: r.body.unwrap_or_default(),
        page: r.html_url,
        installer,
        sha256,
    })
}

/// Is `candidate` a later version than `current`? (`MAJOR.MINOR.PATCH[-PRE]`;
/// a pre-release sorts before its release; unparsable versions never are.)
pub fn is_newer(candidate: &str, current: &str) -> bool {
    match (parse_version(candidate), parse_version(current)) {
        (Some(a), Some(b)) => cmp_version(&a, &b) == std::cmp::Ordering::Greater,
        _ => false,
    }
}

type Version<'a> = ([u64; 3], Option<&'a str>);

fn parse_version(v: &str) -> Option<Version<'_>> {
    let v = v.trim().trim_start_matches('v');
    let v = v.split('+').next()?; // build metadata does not count
    let (core, pre) = match v.split_once('-') {
        Some((_, "")) => return None,
        Some((c, p)) => (c, Some(p)),
        None => (v, None),
    };
    let mut n = [0u64; 3];
    let mut parts = core.split('.');
    for x in &mut n {
        *x = parts.next()?.parse().ok()?;
    }
    if parts.next().is_some() {
        return None;
    }
    Some((n, pre))
}

fn cmp_version(a: &Version, b: &Version) -> std::cmp::Ordering {
    use std::cmp::Ordering::*;
    match a.0.cmp(&b.0) {
        Equal => {}
        o => return o,
    }
    match (a.1, b.1) {
        (None, None) => Equal,
        (None, Some(_)) => Greater,
        (Some(_), None) => Less,
        (Some(x), Some(y)) => {
            // Dot-separated identifiers: numeric ones numerically, before alphanumeric ones.
            let (mut xs, mut ys) = (x.split('.'), y.split('.'));
            loop {
                match (xs.next(), ys.next()) {
                    (None, None) => return Equal,
                    (None, Some(_)) => return Less,
                    (Some(_), None) => return Greater,
                    (Some(p), Some(q)) => {
                        let o = match (p.parse::<u64>(), q.parse::<u64>()) {
                            (Ok(m), Ok(n)) => m.cmp(&n),
                            (Ok(_), Err(_)) => Less,
                            (Err(_), Ok(_)) => Greater,
                            (Err(_), Err(_)) => p.cmp(q),
                        };
                        if o != Equal {
                            return o;
                        }
                    }
                }
            }
        }
    }
}

/// Download the release's installer into `dir` and check it against the
/// published SHA-256. A matching file already there is reused.
pub fn download_installer(r: &Release, dir: &Path, progress: package::Progress) -> Result<PathBuf> {
    std::fs::create_dir_all(dir)?;
    let sha = package::fetch(&r.sha256.url, 4096).context("下载校验文件")?;
    let want = parse_sha256_file(&String::from_utf8_lossy(&sha)).ok_or_else(|| anyhow!("校验文件格式不对"))?;
    let dest = dir.join(&r.installer.name);
    if dest.exists() && package::sha256_file(&dest).ok().as_deref() == Some(want.as_str()) {
        return Ok(dest);
    }
    let part = dir.join(format!("{}.part", r.installer.name));
    package::download(&r.installer.url, &part, progress).context("下载安装包")?;
    let got = package::sha256_file(&part)?;
    if got != want {
        let _ = std::fs::remove_file(&part);
        bail!("安装包校验失败（SHA-256 {got}，应为 {want}），已丢弃");
    }
    let _ = std::fs::remove_file(&dest);
    std::fs::rename(&part, &dest)?;
    Ok(dest)
}

/// `<64 hex digits>  <file name>` (sha256sum format).
fn parse_sha256_file(s: &str) -> Option<String> {
    let h = s.split_whitespace().next()?.to_ascii_lowercase();
    (h.len() == 64 && h.bytes().all(|b| b.is_ascii_hexdigit())).then_some(h)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions() {
        assert!(is_newer("0.2.1", "0.2.0"));
        assert!(is_newer("v0.10.0", "0.9.9"));
        assert!(is_newer("1.0.0", "1.0.0-beta.2"));
        assert!(is_newer("1.0.0-beta.10", "1.0.0-beta.2"));
        assert!(is_newer("1.0.0-rc.1", "1.0.0-beta.9"));
        assert!(!is_newer("0.2.0", "0.2.0"));
        assert!(!is_newer("0.2.0", "0.2.0+abc"));
        assert!(!is_newer("0.1.9", "0.2.0"));
        assert!(!is_newer("garbage", "0.2.0"));
        assert!(!is_newer("1.0", "0.2.0"));
    }

    #[test]
    fn release_from_github() {
        let json = br#"{
            "tag_name": "v0.2.1", "body": "fixes", "html_url": "https://github.com/x/y/releases/tag/v0.2.1",
            "draft": false, "prerelease": false,
            "assets": [
                {"name": "NyaRemoteControl-Server_0.2.1_windows_x64.zip", "browser_download_url": "https://e/zip", "size": 1},
                {"name": "NyaRemoteControl-Server_0.2.1_x64-setup.exe", "browser_download_url": "https://e/setup", "size": 2},
                {"name": "NyaRemoteControl-Server_0.2.1_x64-setup.exe.sha256", "browser_download_url": "https://e/sha", "size": 3}
            ]}"#;
        let r = parse_release(json).unwrap();
        assert_eq!(r.version, "0.2.1");
        assert_eq!((r.installer.url.as_str(), r.sha256.url.as_str()), ("https://e/setup", "https://e/sha"));
        let no_sha = br#"{"tag_name": "v1.0.0", "html_url": "", "assets": [{"name": "a_x64-setup.exe", "browser_download_url": "u", "size": 1}]}"#;
        assert!(parse_release(no_sha).is_err());

        // Stable rejects prerelease flag and prerelease tag.
        let pre_flag = br#"{"tag_name": "v1.0.0", "html_url": "", "prerelease": true, "assets": [
            {"name": "a_x64-setup.exe", "browser_download_url": "u", "size": 1},
            {"name": "a_x64-setup.exe.sha256", "browser_download_url": "s", "size": 1}
        ]}"#;
        assert!(parse_release(pre_flag).is_err());
        let pre_tag = br#"{"tag_name": "v1.0.0-beta.1", "html_url": "", "prerelease": false, "assets": [
            {"name": "a_x64-setup.exe", "browser_download_url": "u", "size": 1},
            {"name": "a_x64-setup.exe.sha256", "browser_download_url": "s", "size": 1}
        ]}"#;
        assert!(parse_release(pre_tag).is_err());
    }

    #[test]
    fn channel_defaults_and_serde() {
        assert_eq!(Channel::default_for_version("0.11.13"), Channel::Stable);
        assert_eq!(Channel::default_for_version("0.11.13-beta.1"), Channel::Beta);
        assert_eq!(Channel::default_for_version("v0.11.13-rc.2+abc"), Channel::Beta);
        assert_eq!(Channel::resolve(None, "0.11.13"), Channel::Stable);
        assert_eq!(Channel::resolve(None, "0.11.13-beta.1"), Channel::Beta);
        assert_eq!(Channel::resolve(Some("stable"), "0.11.13-beta.1"), Channel::Stable);
        assert_eq!(Channel::resolve(Some("BETA"), "0.11.13"), Channel::Beta);
        assert_eq!(Channel::resolve(Some("invalid"), "0.11.13-beta.1"), Channel::Beta);
        assert_eq!(Channel::parse(" stable "), Some(Channel::Stable));
        assert_eq!(Channel::parse("Beta"), Some(Channel::Beta));
        assert_eq!(Channel::parse("nightly"), None);
        assert_eq!(Channel::Stable.as_str(), "stable");
        assert_eq!(Channel::Beta.as_str(), "beta");
        assert_eq!(serde_json::to_string(&Channel::Beta).unwrap(), "\"beta\"");
        assert_eq!(serde_json::from_str::<Channel>("\"stable\"").unwrap(), Channel::Stable);
    }

    #[test]
    fn beta_channel_picks_highest_valid_semver() {
        let json = br#"[
            {
                "tag_name": "v9.9.9-beta.1", "body": "draft", "html_url": "https://e/draft",
                "draft": true, "prerelease": true,
                "assets": [
                    {"name": "app_9.9.9-beta.1_x64-setup.exe", "browser_download_url": "https://e/d", "size": 1},
                    {"name": "app_9.9.9-beta.1_x64-setup.exe.sha256", "browser_download_url": "https://e/ds", "size": 1}
                ]
            },
            {
                "tag_name": "v0.12.0-beta.2", "body": "b2", "html_url": "https://e/b2",
                "draft": false, "prerelease": true,
                "assets": [
                    {"name": "app_0.12.0-beta.2_x64-setup.exe", "browser_download_url": "https://e/b2.exe", "size": 1},
                    {"name": "app_0.12.0-beta.2_x64-setup.exe.sha256", "browser_download_url": "https://e/b2.sha", "size": 1}
                ]
            },
            {
                "tag_name": "v0.12.0-beta.10", "body": "b10", "html_url": "https://e/b10",
                "draft": false, "prerelease": true,
                "assets": [
                    {"name": "app_0.12.0-beta.10_x64-setup.exe", "browser_download_url": "https://e/b10.exe", "size": 2},
                    {"name": "app_0.12.0-beta.10_x64-setup.exe.sha256", "browser_download_url": "https://e/b10.sha", "size": 2}
                ]
            },
            {
                "tag_name": "v0.13.0-beta.1", "body": "missing sha", "html_url": "https://e/nosha",
                "draft": false, "prerelease": true,
                "assets": [
                    {"name": "app_0.13.0-beta.1_x64-setup.exe", "browser_download_url": "https://e/nosha.exe", "size": 2}
                ]
            },
            {
                "tag_name": "v0.11.13", "body": "stable", "html_url": "https://e/s",
                "draft": false, "prerelease": false,
                "assets": [
                    {"name": "app_0.11.13_x64-setup.exe", "browser_download_url": "https://e/s.exe", "size": 3},
                    {"name": "app_0.11.13_x64-setup.exe.sha256", "browser_download_url": "https://e/s.sha", "size": 3}
                ]
            }
        ]"#;
        let r = parse_latest_for_beta(json).unwrap();
        assert_eq!(r.version, "0.12.0-beta.10");
        assert_eq!(r.installer.url, "https://e/b10.exe");

        // Stable release beats pre-release of the same major.minor.patch.
        let json2 = br#"[
            {
                "tag_name": "v0.12.0-beta.10", "html_url": "https://e/b10", "draft": false, "prerelease": true,
                "assets": [
                    {"name": "app_0.12.0-beta.10_x64-setup.exe", "browser_download_url": "https://e/b10.exe", "size": 2},
                    {"name": "app_0.12.0-beta.10_x64-setup.exe.sha256", "browser_download_url": "https://e/b10.sha", "size": 2}
                ]
            },
            {
                "tag_name": "v0.12.0", "html_url": "https://e/rel", "draft": false, "prerelease": false,
                "assets": [
                    {"name": "app_0.12.0_x64-setup.exe", "browser_download_url": "https://e/rel.exe", "size": 2},
                    {"name": "app_0.12.0_x64-setup.exe.sha256", "browser_download_url": "https://e/rel.sha", "size": 2}
                ]
            }
        ]"#;
        assert_eq!(parse_latest_for_beta(json2).unwrap().version, "0.12.0");
        assert!(parse_latest_for_beta(b"[]").is_err());
    }

    #[test]
    fn sha256_file_format() {
        let h = "ab".repeat(32);
        assert_eq!(parse_sha256_file(&format!("{h}  file.exe\n")), Some(h.clone()));
        assert_eq!(parse_sha256_file(&h.to_uppercase()), Some(h));
        assert_eq!(parse_sha256_file("xyz  file"), None);
    }

    /// Talks to GitHub: `cargo test -p nya-win -- --ignored live`.
    #[test]
    #[ignore]
    fn live_latest_release() {
        for repo in [WINDOWS_REPO] {
            let r = latest(repo).unwrap();
            println!("{repo}: {} {} ({} bytes)", r.version, r.installer.name, r.installer.size);
            let sha = package::fetch(&r.sha256.url, 4096).unwrap();
            assert!(parse_sha256_file(&String::from_utf8_lossy(&sha)).is_some());
        }
    }
}
