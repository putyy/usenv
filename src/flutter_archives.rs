use std::collections::BTreeMap;
use std::process::Command;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::command;

const RELEASES: &str = "https://storage.googleapis.com/flutter_infra_release/releases/releases_macos.json";
const CACHE_TTL: Duration = Duration::from_secs(15 * 60);

#[derive(Default)]
struct Builds {
    arm64: bool,
    x64: bool,
    unknown: bool,
}

type Catalog = BTreeMap<String, Builds>;

// The http:flutter backend lists Linux releases and constructs a macOS URL
// only when installing. Missing versions remain unknown to allow new releases.
pub(crate) fn available(arm64: bool, proxy: Option<&str>) -> BTreeMap<String, bool> {
    static CACHE: Mutex<Option<(Instant, Catalog)>> = Mutex::new(None);
    let Ok(mut cache) = CACHE.lock() else { return BTreeMap::new() };
    if cache.as_ref().is_none_or(|(time, _)| time.elapsed() >= CACHE_TTL) {
        let Some(catalog) = fetch(proxy) else { return BTreeMap::new() };
        *cache = Some((Instant::now(), catalog));
    }
    let Some((_, catalog)) = cache.as_ref() else { return BTreeMap::new() };
    catalog.iter()
        .filter(|(_, builds)| !builds.unknown)
        .map(|(version, builds)| (version.clone(), if arm64 { builds.arm64 } else { builds.x64 }))
        .collect()
}

fn fetch(proxy: Option<&str>) -> Option<Catalog> {
    let mut curl = Command::new("/usr/bin/curl");
    curl.args([
        "-q", "--proto", "=https", "--fail", "--silent", "--compressed",
        "--connect-timeout", "3", "--max-time", "6", "--max-filesize", "4194304",
        "--user-agent", concat!("Usenv/", env!("CARGO_PKG_VERSION")), RELEASES,
    ]);
    let body = command::output_with_timeout(
        curl, "查询 Flutter macOS 安装包", proxy, Duration::from_secs(7),
    ).ok()?;
    parse(&body)
}

pub(crate) fn number(value: &str) -> Option<&str> {
    let value = value.strip_prefix('v').unwrap_or(value);
    let value = value.strip_suffix("-stable").unwrap_or(value);
    let mut parts = value.split('.');
    for _ in 0..3 {
        parts.next()?.parse::<u32>().ok()?;
    }
    parts.next().is_none().then_some(value)
}

fn parse(body: &str) -> Option<Catalog> {
    let manifest: Value = serde_json::from_str(body).ok()?;
    let current = manifest["current_release"]["stable"].as_str().filter(|hash| !hash.is_empty())?;
    let mut catalog = Catalog::new();
    let mut current_builds = Builds::default();
    for row in manifest["releases"].as_array()? {
        if row["channel"].as_str()? != "stable" {
            continue;
        }
        let Some(version) = number(row["version"].as_str()?) else { continue };
        let builds = catalog.entry(version.to_owned()).or_default();
        let archive = row["archive"].as_str()?;
        let name = archive.strip_prefix("stable/macos/flutter_macos_")
            .and_then(|name| name.strip_suffix("-stable.zip"));
        let latest = row["hash"].as_str() == Some(current);
        match name {
            Some(name) if name.strip_prefix("arm64_").and_then(number) == Some(version) => {
                builds.arm64 = true;
                current_builds.arm64 |= latest;
            }
            Some(name) if number(name) == Some(version) => {
                builds.x64 = true;
                current_builds.x64 |= latest;
            }
            _ => builds.unknown = true,
        }
    }
    // A release can be published in stages. Avoid caching an incomplete feed.
    (current_builds.arm64 && current_builds.x64).then_some(catalog)
}

#[cfg(test)]
mod tests {
    use super::*;

    const MANIFEST: &str = r#"{
        "current_release":{"stable":"current"},
        "releases":[
            {"hash":"current","channel":"stable","version":"3.50.4","archive":"stable/macos/flutter_macos_3.50.4-stable.zip"},
            {"hash":"current","channel":"stable","version":"3.50.4","archive":"stable/macos/flutter_macos_arm64_3.50.4-stable.zip"},
            {"channel":"stable","version":"v1.0.0-stable","archive":"stable/macos/flutter_macos_v1.0.0-stable.zip"},
            {"channel":"beta","version":"1.0.0","archive":"stable/macos/flutter_macos_arm64_1.0.0-stable.zip"},
            {"channel":"stable","version":"2.0.0","archive":"stable/macos/flutter_macos_2.0.0-stable.zip"},
            {"channel":"stable","version":"2.0.0","archive":"stable/macos/flutter_macos_universal_2.0.0-stable.zip"}
        ]
    }"#;

    #[test]
    fn separates_stable_archives_by_filename() {
        let catalog = parse(MANIFEST).unwrap();
        assert!(catalog["3.50.4"].arm64 && catalog["3.50.4"].x64);
        assert!(!catalog["1.0.0"].arm64 && catalog["1.0.0"].x64);
        assert!(catalog["2.0.0"].unknown);
        assert!(!catalog.contains_key("3.50.5"));
    }

    #[test]
    fn incomplete_or_malformed_catalogs_are_not_cached() {
        assert!(parse("{}").is_none());
        assert!(parse(&MANIFEST.replace("arm64_3.50.4", "arm64_3.50.3")).is_none());
        assert!(parse(&MANIFEST.replace("\"stable\":\"current\"", "\"stable\":\"pending\"")).is_none());
    }
}
