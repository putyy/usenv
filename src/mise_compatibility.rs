//! Local checks for the archives selected by Usenv's Mise backends.
//! Version aliases, unknown platforms and ambiguous prefixes stay with Mise.
use std::env;

use crate::brew::Environment;

// Mise can run under Rosetta or download for another architecture. Never
// substitute the architecture of the Usenv process for the reported target.
pub(crate) fn target_arm64(mise_version: Option<&str>) -> Option<bool> {
    macos_target(
        mise_version?,
        env::var("MISE_OS").ok().as_deref(),
        env::var("MISE_ARCH").ok().as_deref(),
    )
}

fn macos_target(version: &str, os: Option<&str>, arch: Option<&str>) -> Option<bool> {
    let reported = version.split_whitespace().find_map(|word| {
        word.strip_prefix("macos-").or_else(|| word.strip_prefix("darwin-"))
    })?;
    if !matches!(os, None | Some("" | "macos" | "darwin")) {
        return None;
    }
    match arch.filter(|arch| !arch.is_empty()).unwrap_or(reported) {
        "arm64" | "aarch64" => Some(true),
        "x64" | "x86_64" | "amd64" => Some(false),
        _ => None,
    }
}

pub(crate) fn arm_macos(mise_version: Option<&str>) -> bool {
    target_arm64(mise_version) == Some(true)
}

// Match complete numeric selectors and numeric prefixes only. A missing
// component can still resolve to a newer release, e.g. mysql@8.0 or go@1.
fn numeric(version: &str) -> Option<(u32, Option<u32>, Option<u32>)> {
    let version = version.strip_prefix('v').unwrap_or(version);
    if !version.split('.').all(|part| !part.is_empty() && part.bytes().all(|c| c.is_ascii_digit())) {
        return None;
    }
    let mut parts = version.split('.').map(str::parse::<u32>);
    let major = parts.next()?.ok()?;
    let minor = parts.next().transpose().ok()?;
    let patch = parts.next().transpose().ok()?;
    Some((major, minor, patch))
}

fn old_rust(version: &str) -> bool {
    matches!(numeric(version), Some((1, Some(0..=48), _)))
}

// rust.default_host controls rustup-init. A previously initialized rustup
// can still select a different host, so an unqualified version only warns.
pub(crate) fn rust_warning(version: &str, mise_version: Option<&str>) -> Option<&'static str> {
    if !old_rust(version) {
        return None;
    }
    let arm = rust_arm_host(env::var("MISE_RUST_DEFAULT_HOST").ok().as_deref(), arm_macos(mise_version));
    arm.then_some("Rust 1.49 以前没有 macOS ARM64 原生工具链。安装前请确认 rustup 的默认主机架构。")
}

fn rust_arm_host(host: Option<&str>, default_arm: bool) -> bool {
    match host {
        None | Some("") => default_arm,
        Some(host) => host == "aarch64-apple-darwin",
    }
}

pub(crate) fn restriction(
    environment: Environment,
    version: &str,
    mise_version: Option<&str>,
) -> Option<&'static str> {
    if environment == Environment::Rust {
        let release = version.strip_suffix("-aarch64-apple-darwin")?;
        return old_rust(release).then_some(
            "Rust 1.49 以前没有 aarch64-apple-darwin 工具链。请选择 1.49 或更高版本。",
        );
    }
    if !matches!(environment, Environment::Mysql | Environment::Go | Environment::Elasticsearch)
        || !arm_macos(mise_version)
    {
        return None;
    }
    arm_archive_restriction(environment, version)
}

fn arm_archive_restriction(environment: Environment, version: &str) -> Option<&'static str> {
    match (environment, numeric(version)?) {
        (Environment::Mysql, (0..=7, _, _) | (8, Some(0), Some(0..=25))) => Some(
            "该版本没有适用于 macOS ARM64 的 MySQL 原生安装包。请选择 8.0.26 或更高版本，或在独立的 x86_64 环境中运行旧版。",
        ),
        (Environment::Go, (1, Some(0..=15), _)) => Some(
            "Go 1.16 以前没有 macOS ARM64 原生安装包。请选择 1.16 或更高版本。",
        ),
        // vfox-elasticsearch uses a generic archive before 7.0. Starting
        // with 7.0 it constructs a platform-specific download URL.
        (Environment::Elasticsearch, (7, Some(0..=15), _)) => Some(
            "Elasticsearch 7.0 至 7.15 没有 macOS ARM64 原生安装包。请选择 7.16 或更高版本。",
        ),
        _ => None,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn target_uses_mise_and_respects_platform_overrides() {
        let arm = "2026.5.8 macos-arm64 (2026-05-14)";
        assert_eq!(macos_target(arm, None, None), Some(true));
        assert_eq!(macos_target(arm, None, Some("x86_64")), Some(false));
        assert_eq!(macos_target("mise darwin-x64", None, Some("aarch64")), Some(true));
        assert_eq!(macos_target(arm, Some("linux"), None), None);
        assert_eq!(macos_target(arm, None, Some("unknown")), None);
        assert_eq!(macos_target("2026.5.8", None, None), None);
        assert_eq!(target_arm64(None), None);
    }

    #[test]
    fn numeric_cutoffs_leave_ambiguous_prefixes_and_aliases_available() {
        use Environment::*;
        for (tool, version) in [
            (Mysql, "5.7.31"), (Mysql, "8.0.25"), (Go, "1.15"), (Go, "v1.15.15"),
            (Elasticsearch, "7.0.0"), (Elasticsearch, "7.15.2"),
        ] {
            assert!(arm_archive_restriction(tool, version).is_some());
            assert!(restriction(tool, version, None).is_none());
        }
        for (tool, version) in [
            (Mysql, "8.0"), (Mysql, "8.0.26"), (Mysql, "8.4.13.1"),
            (Go, "1"), (Go, "1.16"), (Go, "latest"), (Go, "1.15-custom"),
            (Elasticsearch, "6.8.23"), (Elasticsearch, "7"), (Elasticsearch, "7.16.0"),
            (Elasticsearch, "8.0.0"), (Node, "1.0.0"),
        ] {
            assert!(arm_archive_restriction(tool, version).is_none());
        }
    }

    #[test]
    fn only_explicit_old_rust_arm_hosts_are_blocked() {
        let arm = Some("2026.5.8 macos-arm64");
        assert!(rust_arm_host(None, true));
        assert!(!rust_arm_host(Some("x86_64-apple-darwin"), true));
        assert!(rust_arm_host(Some("aarch64-apple-darwin"), false));
        assert!(old_rust("1.48.0"));
        assert!(!old_rust("1.49.0"));
        assert!(restriction(Environment::Rust, "1.48.0-aarch64-apple-darwin", None).is_some());
        for version in ["1.48", "1.48.0-x86_64-apple-darwin", "1.49.0-aarch64-apple-darwin",
            "1", "stable", "nightly-2020-03-01"] {
            assert!(restriction(Environment::Rust, version, arm).is_none());
        }
        assert!(rust_warning("1.48.0-x86_64-apple-darwin", arm).is_none());
    }
}
