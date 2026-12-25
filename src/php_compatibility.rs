use std::collections::HashMap;
use std::process::Command;
use std::sync::{Arc, LazyLock, Mutex};
use std::time::{Duration, Instant};

use serde_json::Value;

use crate::command;
use crate::php_extensions::Extension;

#[derive(Clone, Debug)]
pub struct Compatibility(Arc<[Release]>);

#[derive(Debug)]
struct Release {
    version: String,
    requires: Option<String>,
    conflicts: Option<String>,
    php_range: Option<(u32, u32)>,
}

// https://github.com/swoole/swoole-src/blob/master/docs/SUPPORTED.md
// Branches have fixed PHP bounds. Older composer.json files (including 6.1.0)
// only declare a minimum, even when the headers reject newer PHP versions.
fn swoole_range(version: &str) -> Option<(u32, u32)> {
    let ([major, minor, ..], precision) = numeric_version(version.trim_start_matches('v'))?;
    if precision < 2 {
        return None;
    }
    Some(match (major, minor) {
        (1, _) => (504, 702),
        (2, _) => (700, 703),
        (4, 0..=3) => (700, 704),
        (4, 4..=7) => (701, 704),
        (4, 8) => (703, 802),
        (5, 0) => (704, 803),
        (5, 1) => (800, 803),
        (6, 0 | 1) => (801, 804),
        (6, 2 | 3) => (802, 805),
        _ => return None,
    })
}

pub fn installation_block(
    extension: Extension,
    php_version_id: u32,
    requested: Option<&str>,
    metadata: Option<&Compatibility>,
) -> Option<String> {
    if extension != Extension::Swoole {
        return None;
    }
    let php = php_version_id / 100;
    if let Some(version) = requested.map(str::trim).filter(|s| !s.is_empty()) {
        let (min, max) = swoole_range(version)?;
        return (!(min..=max).contains(&php)).then(|| format!(
            "Swoole {version} 支持 PHP {}.{}–{}.{}，当前为 PHP {}.{}",
            min / 100, min % 100, max / 100, max % 100, php / 100, php % 100,
        ));
    }
    // Leave new branches to Packagist and PIE, including explicitly requested
    // releases that aren't in the local cache yet.
    if php >= 806 && !metadata.is_some_and(|info| {
        info.0.iter().any(|release| release.supports(php_version_id) != Some(false))
    }) {
        return Some(format!(
            "暂无兼容 PHP {}.{} 的 Swoole 稳定版，请选用 PHP 8.4 或 8.5",
            php / 100, php % 100,
        ));
    }
    None
}

pub fn fetch(package: &str, proxy: Option<&str>) -> Option<Compatibility> {
    // Application snapshots are cloned often. Share the parsed metadata across PHP versions.
    type Cache = HashMap<String, (Instant, Compatibility)>;
    static CACHE: LazyLock<Mutex<Cache>> = LazyLock::new(|| Mutex::new(HashMap::new()));
    if let Some((time, result)) = CACHE.lock().ok()?.get(package)
        && time.elapsed() < Duration::from_secs(1800)
    {
        return Some(result.clone());
    }

    let mut curl = Command::new("/usr/bin/curl");
    curl.args([
        "-q", "--proto", "=https", "--fail", "--silent", "--compressed",
        "--connect-timeout", "3", "--max-time", "6", "--max-filesize", "4194304",
        "--user-agent", concat!("Usenv/", env!("CARGO_PKG_VERSION")),
    ])
    .arg(format!("https://repo.packagist.org/p2/{package}.json"));
    let body = command::output_with_timeout(
        curl, "查询 PHP 扩展兼容性", proxy, Duration::from_secs(7),
    ).ok()?;
    let result = Compatibility::parse(package, &body)?;
    CACHE.lock().ok()?.insert(package.to_owned(), (Instant::now(), result.clone()));
    Some(result)
}

impl Compatibility {
    fn parse(package: &str, body: &str) -> Option<Self> {
        let data: Value = serde_json::from_str(body).ok()?;
        let minified = match data.get("minified") {
            None => false,
            Some(value) if value == "composer/2.0" => true,
            _ => return None,
        };
        let mut releases = Vec::new();
        let (mut kind, mut requires, mut conflicts) = (None, None, None);
        for row in data["packages"][package].as_array()? {
            // Packagist p2 inherits whole top-level keys, including from prerelease rows.
            // An explicit "__unset" or a new require object drops the previous PHP constraint.
            if !minified || row.get("type").is_some() {
                kind = row["type"].as_str();
            }
            if !minified || row.get("require").is_some() {
                requires = row["require"]["php"].as_str();
            }
            if !minified || row.get("conflict").is_some() {
                conflicts = row["conflict"]["php"].as_str();
            }
            if !matches!(kind, Some("php-ext" | "php-ext-zend")) {
                continue;
            }
            let version = row["version"].as_str()?.trim_start_matches(['v', 'V']);
            let normalized = row["version_normalized"].as_str().unwrap_or(version);
            let Some((order, _)) = numeric_version(normalized) else { continue };
            releases.push((order, Release {
                version: version.to_owned(),
                requires: requires.map(str::to_owned),
                conflicts: conflicts.map(str::to_owned),
                php_range: if package == "swoole/swoole" { swoole_range(version) } else { None },
            }));
        }
        releases.sort_by_key(|(order, _)| std::cmp::Reverse(*order));
        let releases: Vec<_> = releases.into_iter().map(|(_, release)| release).collect();
        (!releases.is_empty()).then(|| Self(releases.into()))
    }

    pub fn warning(&self, php_version_id: u32, requested: Option<&str>) -> Option<String> {
        let requested = requested.map(str::trim).filter(|s| !s.is_empty());
        let subject = if let Some(version) = requested {
            let version = version.strip_prefix('v').unwrap_or(version);
            let release = self.0.iter().find(|release| release.version == version)?;
            (release.supports(php_version_id) == Some(false)).then_some("指定版本")?
        } else {
            let latest = self.0.first()?;
            if latest.supports(php_version_id) != Some(false) || self.preferred_version(php_version_id).is_some() {
                return None;
            }
            "最新稳定版"
        };
        Some(format!(
            "{subject}不支持 PHP {}.{}.{}",
            php_version_id / 10000, php_version_id / 100 % 100, php_version_id % 100
        ))
    }

    // Only override PIE's default when every newer stable release explicitly excludes this PHP.
    pub fn preferred_version(&self, php_version_id: u32) -> Option<&str> {
        for (index, release) in self.0.iter().enumerate() {
            if release.supports(php_version_id)? {
                let (_, precision) = numeric_version(&release.version)?;
                return (index > 0 && precision == 3).then_some(release.version.as_str());
            }
        }
        None
    }
}

impl Release {
    fn supports(&self, php_version_id: u32) -> Option<bool> {
        if let Some((min, max)) = self.php_range
            && !(min..=max).contains(&(php_version_id / 100))
        {
            return Some(false);
        }
        let php = [php_version_id / 10000, php_version_id / 100 % 100, php_version_id % 100, 0];
        if let Some(conflict) = &self.conflicts
            && matches_constraint(php, conflict)?
        {
            return Some(false);
        }
        matches_constraint(php, self.requires.as_deref()?)
    }
}

fn numeric_version(text: &str) -> Option<([u32; 4], usize)> {
    let mut version = [0; 4];
    let mut precision = 0;
    for part in text.split('.') {
        *version.get_mut(precision)? = part.parse().ok()?;
        precision += 1;
    }
    Some((version, precision))
}

// Handle common Composer PHP constraints only. Leave unknown syntax to PIE.
fn matches_constraint(php: [u32; 4], constraint: &str) -> Option<bool> {
    let mut matched = false;
    for clause in constraint.replace("||", "|").split('|') {
        let mut terms = clause.split(|c: char| c.is_whitespace() || c == ',')
            .filter(|term| !term.is_empty()).peekable();
        terms.peek()?;
        let mut satisfies = true;
        while let Some(term) = terms.next() {
            let operator = [">=", "<=", "!=", "==", ">", "<", "=", "^", "~"]
                .into_iter().find(|&op| term.starts_with(op)).unwrap_or("");
            let mut value = &term[operator.len()..];
            if value.is_empty() {
                value = terms.next()?;
            }
            if operator.is_empty() {
                if matches!(value, "*" | "x" | "X") {
                    continue;
                }
                if let Some((prefix, "*" | "x" | "X")) = value.rsplit_once('.') {
                    let (version, precision) = numeric_version(prefix)?;
                    satisfies &= php[..precision] == version[..precision];
                    continue;
                }
            }
            let (version, precision) = numeric_version(value)?;
            satisfies &= match operator {
                ">=" => php >= version,
                "<=" => php <= version,
                ">" => php > version,
                "<" => php < version,
                "!=" => php != version,
                "" | "=" | "==" => php == version,
                "^" if version[0] > 0 => php >= version && php[0] == version[0],
                "~" => {
                    let fixed = precision.saturating_sub(1).max(1);
                    php >= version && php[..fixed] == version[..fixed]
                }
                _ => return None,
            };
        }
        matched |= satisfies;
    }
    Some(matched)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn swoole_does_not_fall_back_to_releases_missing_the_php_ceiling() {
        let metadata = Compatibility::parse("swoole/swoole", r#"{
            "minified":"composer/2.0",
            "packages":{"swoole/swoole":[
                {"version":"v6.3.2","type":"php-ext","require":{"php":">=8.2 <8.6"}},
                {"version":"v6.1.14","require":{"php":">=8.1 <8.5"}},
                {"version":"v6.1.0","require":{"php":">= 8.1"}},
                {"version":"v6.0.2"},
                {"version":"v5.1.8","require":{"php":">= 8.0"}}
            ]}
        }"#).unwrap();
        assert_eq!(metadata.preferred_version(80129), Some("6.1.14"));
        assert_eq!(metadata.preferred_version(80600), None);
        assert!(installation_block(Extension::Swoole, 80600, None, Some(&metadata)).is_some());
        assert!(installation_block(Extension::Swoole, 80501, None, Some(&metadata)).is_none());
        assert!(installation_block(Extension::Swoole, 80600, None, None).is_some());
        assert!(installation_block(Extension::Swoole, 80500, Some("v6.1.0"), None).is_some());
        assert!(installation_block(Extension::Swoole, 80418, Some("6.0.2"), None).is_none());
        assert!(installation_block(Extension::Swoole, 80100, Some("6.2.4"), None).is_some());
        assert!(installation_block(Extension::Redis, 80600, Some("6.1.0"), None).is_none());
    }

    #[test]
    fn new_swoole_branches_can_add_php_support() {
        let metadata = Compatibility::parse("swoole/swoole", r#"{
            "packages":{"swoole/swoole":[
                {"version":"v7.0.0","type":"php-ext","require":{"php":">=8.3 <8.7"}}
            ]}
        }"#).unwrap();
        assert!(installation_block(Extension::Swoole, 80600, None, Some(&metadata)).is_none());
        assert!(installation_block(Extension::Swoole, 80600, Some("7.0.0"), None).is_none());
    }

    #[test]
    fn evaluates_php_constraints_conservatively() {
        let php = [8, 5, 2, 0];
        assert_eq!(matches_constraint(php, ">= 8.2, <8.6"), Some(true));
        assert_eq!(matches_constraint(php, ">=8.2 <8.5"), Some(false));
        assert_eq!(matches_constraint(php, "^7.4 || ~8.5.1"), Some(true));
        assert_eq!(matches_constraint(php, "8.5.* !=8.5.2"), Some(false));
        assert_eq!(matches_constraint(php, ">=8.6 || unknown"), None);
    }

    #[test]
    fn expands_before_filtering_and_prefers_the_latest_compatible_extension() {
        let metadata = Compatibility::parse("test/ext", r#"{
            "minified":"composer/2.0",
            "packages":{"test/ext":[
                {"version":"v6.10.0","type":"php-ext","require":{"php":">=8.5"}},
                {"version":"v6.9.0-RC1","require":{"php":">=8.2 <8.5"}},
                {"version":"v6.9.0"},
                {"version":"v6.8.0","type":"library","require":{"php":"*"}}
            ]}
        }"#).unwrap();
        assert_eq!(metadata.preferred_version(80400), Some("6.9.0"));
        assert_eq!(metadata.preferred_version(80500), None);
        assert!(metadata.warning(80400, None).is_none());
        assert!(metadata.warning(80100, None).is_some());
        assert!(metadata.warning(80400, Some("v6.10.0")).is_some());
        assert!(metadata.warning(80400, Some("9.0.0")).is_none());
    }

    #[test]
    fn missing_or_unknown_requirements_never_force_a_version() {
        let metadata = Compatibility::parse("test/ext", r#"{
            "minified":"composer/2.0",
            "packages":{"test/ext":[
                {"version":"3.0.0","type":"php-ext-zend","require":{"php":"<8.6"}},
                {"version":"2.0.0","require":"__unset"},
                {"version":"1.0.0","require":{"php":"^8"}}
            ]}
        }"#).unwrap();
        assert!(metadata.warning(80600, Some("3.0.0")).is_some());
        assert!(metadata.warning(80600, Some("2.0.0")).is_none());
        assert_eq!(metadata.warning(80600, None).as_deref(), Some("最新稳定版不支持 PHP 8.6.0"));
        assert_eq!(metadata.preferred_version(80600), None);
    }

    #[test]
    fn respects_patch_conflicts_and_does_not_inherit_uncompressed_fields() {
        let metadata = Compatibility::parse("test/ext", r#"{
            "packages":{"test/ext":[
                {"version":"2.0.0","type":"php-ext","require":{"php":"^8"},"conflict":{"php":"8.5.1"}},
                {"version":"1.0.0","type":"php-ext","require":{"php":"^8"}}
            ]}
        }"#).unwrap();
        assert_eq!(metadata.preferred_version(80501), Some("1.0.0"));
        assert_eq!(metadata.preferred_version(80502), None);
    }
}
