//! Mise lists GitHub tags before applying its platform-specific asset pattern.
//! A tag outside the first page is unknown until the user requests that release.
use std::collections::BTreeMap;
use std::process::Command;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use serde::Deserialize;

use crate::{command, runtimes::valid_mise_version};

const API: &str = "https://api.github.com/repos/meilisearch/meilisearch/releases";
const TTL: Duration = Duration::from_secs(300);

pub(crate) fn binary(arm64: bool) -> &'static str {
    if arm64 { "meilisearch-macos-apple-silicon" } else { "meilisearch-macos-amd64" }
}

#[derive(Deserialize)]
struct Release {
    tag_name: String,
    draft: bool,
    assets: Vec<Asset>,
}

#[derive(Deserialize)]
struct Asset {
    name: String,
    state: String,
    size: u64,
}

pub(crate) fn exact_version(input: &str) -> Option<&str> {
    let version = input.strip_prefix('v').unwrap_or(input);
    if !valid_mise_version(version) {
        return None;
    }
    let mut parts = version.split(['-', '+']).next()?.split('.');
    for _ in 0..3 {
        parts.next()?.parse::<u32>().ok()?;
    }
    parts.next().is_none().then_some(version)
}

impl Release {
    fn complete(&self) -> bool {
        !self.draft && !self.assets.is_empty()
            && self.assets.iter().all(|asset| {
                !asset.name.is_empty() && asset.state == "uploaded" && asset.size > 0
            })
    }

    fn status(&self, arm64: bool) -> Option<bool> {
        // Do not reject releases that are still being published.
        if !self.complete() {
            return None;
        }
        let name = binary(arm64);
        Some(self.assets.iter().any(|asset| asset.name == name))
    }
}

fn parse(body: &str, version: Option<&str>) -> Option<Vec<Release>> {
    if let Some(version) = version {
        let release: Release = serde_json::from_str(body).ok()?;
        (exact_version(&release.tag_name)? == version).then_some(vec![release])
    } else {
        serde_json::from_str(body).ok()
    }
}

fn releases(version: Option<&str>, proxy: Option<&str>) -> Option<Arc<[Release]>> {
    // Keep per-tag checks separate from the list so a queued install gets
    // its own check even when the catalog was already open.
    type Cache = BTreeMap<String, (Instant, Arc<[Release]>)>;
    static CACHE: LazyLock<Mutex<Cache>> = LazyLock::new(|| Mutex::new(Cache::new()));
    let url = match version {
        Some(version) => format!("{API}/tags/v{version}"),
        None => format!("{API}?per_page=100"),
    };
    if let Some((time, rows)) = CACHE.lock().ok()?.get(&url)
        && time.elapsed() < TTL
    {
        return Some(rows.clone());
    }
    let mut curl = Command::new("/usr/bin/curl");
    curl.args([
        "--disable", "--proto", "=https", "--fail", "--silent", "--compressed",
        "--connect-timeout", "3", "--max-time", "6", "--max-filesize", "8388608",
        "--header", "Accept: application/vnd.github+json",
        "--user-agent", concat!("Usenv/", env!("CARGO_PKG_VERSION")),
    ]).arg(&url);
    let body = command::output_with_timeout(
        curl, "查询 Meilisearch 发布附件", proxy, Duration::from_secs(7),
    ).ok()?;
    let rows: Arc<[Release]> = parse(&body, version)?.into();
    if rows.iter().any(Release::complete) {
        let mut cache = CACHE.lock().ok()?;
        cache.retain(|_, (time, _)| time.elapsed() < TTL);
        cache.insert(url, (Instant::now(), rows.clone()));
    }
    Some(rows)
}

pub(crate) fn available(arm64: bool, proxy: Option<&str>) -> BTreeMap<String, bool> {
    let Some(rows) = releases(None, proxy) else { return BTreeMap::new() };
    rows.iter().filter_map(|row| {
        Some((exact_version(&row.tag_name)?.to_owned(), row.status(arm64)?))
    }).collect()
}

pub(crate) fn check(version: &str, arm64: bool, proxy: Option<&str>) -> Option<bool> {
    let version = exact_version(version)?;
    releases(Some(version), proxy)?.first()?.status(arm64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn release_assets_must_match_the_community_binary_exactly() {
        let release = r#"{"tag_name":"v1.56.2","draft":false,"assets":[
            {"name":"meilisearch-macos-amd64","state":"uploaded","size":123},
            {"name":"meilisearch-enterprise-macos-apple-silicon","state":"uploaded","size":123},
            {"name":"meilisearch-macos-apple-silicon.sha256","state":"uploaded","size":64}
        ]}"#;
        let rows = parse(&format!("[{release}]"), None).unwrap();
        assert_eq!(rows[0].status(false), Some(true));
        assert_eq!(rows[0].status(true), Some(false));
        assert!(parse(release, Some("1.56.1")).is_none());
        let arm = release.replace("macos-amd64", "macos-apple-silicon");
        assert_eq!(parse(&arm, Some("1.56.2")).unwrap()[0].status(true), Some(true));
        let pending = release.replace("uploaded", "starter");
        assert_eq!(parse(&pending, Some("1.56.2")).unwrap()[0].status(true), None);
    }

    #[test]
    fn incomplete_metadata_and_version_selectors_remain_unknown() {
        for input in ["1", "1.2", "latest", "1.2.3/other", "1.2.3?ref=x"] {
            assert_eq!(exact_version(input), None);
        }
        assert_eq!(exact_version("v1.2.3-rc.1"), Some("1.2.3-rc.1"));
        assert!(parse(r#"{"message":"API rate limit exceeded"}"#, None).is_none());
        let empty = r#"{"tag_name":"v1.2.3","draft":false,"assets":[]}"#;
        assert_eq!(parse(empty, Some("1.2.3")).unwrap()[0].status(true), None);
    }
}
