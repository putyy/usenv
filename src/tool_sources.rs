use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

use serde::Deserialize;

use crate::brew::Formula;
use crate::language_tools::{DeveloperTool, npm_prefixes};
use crate::runtimes::{Mise, MiseTool, MiseVersions, valid_mise_version};

pub type ToolSources = BTreeMap<String, Vec<ToolSource>>;

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ToolSource {
    pub manager: &'static str,
    pub version: String,
    pub path: Option<PathBuf>,
}

impl ToolSource {
    pub fn label(&self, tool: DeveloperTool) -> &'static str {
        match tool {
            DeveloperTool::Yarn => match self.version.trim_start_matches('v').split('.').next() {
                Some("0" | "1") => "Yarn Classic",
                _ => "Yarn",
            },
            _ => tool.label(),
        }
    }
}

// Parse the same inventory as Mise::installed. Invoking pnpm or Yarn directly
// could trigger a Corepack download or select a project's preferred version.
pub(crate) fn mise_sources(entries: &MiseVersions) -> ToolSources {
    let mut sources = ToolSources::new();
    for (name, versions) in entries {
        let Some(tool) = mise_tool(name) else { continue };
        for entry in versions.iter().filter(|entry| entry.installed && !entry.version.is_empty()) {
            let source = ToolSource {
                manager: "Mise",
                version: entry.version.clone(),
                path: entry.install_path.clone().filter(|path| path.is_absolute()),
            };
            let installed = sources.entry(tool.formula().to_owned()).or_default();
            if !installed.contains(&source) {
                installed.push(source);
            }
        }
    }
    sources
}

fn mise_tool(key: &str) -> Option<DeveloperTool> {
    let name = key.split_once('[').map_or(key, |(name, _)| name);
    // Accept known backend identifiers, not arbitrary packages with a matching basename.
    let formula = match name {
        "npm:pnpm" | "npm:@pnpm/exe" | "npm-pnpm" | "aqua:pnpm/pnpm" => "pnpm",
        "npm:yarn" | "npm:@yarnpkg/cli-dist" | "npm-yarn" | "aqua:yarnpkg/yarn" => "yarn",
        "go:golang.org/x/tools/gopls" => "gopls",
        "dlv" | "go:github.com/go-delve/delve/cmd/dlv" | "aqua:go-delve/delve" => "delve",
        "cargo:cargo-nextest" | "aqua:nextest-rs/nextest" | "ubi:nextest-rs/nextest" => "cargo-nextest",
        "pipx:uv" | "aqua:astral-sh/uv" | "github:astral-sh/uv" => "uv",
        "pipx:ruff" | "aqua:astral-sh/ruff" | "github:astral-sh/ruff" => "ruff",
        "mvn" => "maven",
        _ => match name.split_once(':') {
            Some(("core" | "asdf" | "vfox" | "sdkman", short)) => short,
            _ => name,
        },
    };
    DeveloperTool::ALL.into_iter().find(|tool| tool.formula() == formula)
}

pub fn detect(mise: Option<&Mise>, runtimes: &[MiseTool], formulae: &[Formula]) -> ToolSources {
    npm_sources(npm_prefixes(mise, runtimes, formulae))
}

#[derive(Deserialize)]
struct Package {
    name: String,
    version: String,
}

fn npm_package(directory: &Path, name: &str) -> Option<ToolSource> {
    let path = directory.join(name);
    let manifest = path.join("package.json");
    let metadata = manifest.metadata().ok()?;
    if !metadata.is_file() || metadata.len() > 1024 * 1024 {
        return None;
    }
    let package: Package = serde_json::from_slice(&fs::read(manifest).ok()?).ok()?;
    if package.name != name || !valid_mise_version(&package.version) {
        return None;
    }
    Some(ToolSource { manager: "npm", version: package.version, path: Some(path) })
}

fn npm_sources(prefixes: Vec<PathBuf>) -> ToolSources {
    let mut sources = ToolSources::new();
    let mut seen = BTreeSet::new();
    for prefix in prefixes.into_iter().filter(|path| path.is_absolute()) {
        // On macOS npm places global package manifests under the reported prefix.
        let directory = prefix.join("lib/node_modules");
        let Ok(resolved) = directory.canonicalize() else { continue };
        if !seen.insert(resolved) {
            continue;
        }
        for (name, tool) in [
            ("pnpm", DeveloperTool::Pnpm),
            ("@pnpm/exe", DeveloperTool::Pnpm),
            ("yarn", DeveloperTool::Yarn),
            ("@yarnpkg/cli-dist", DeveloperTool::Yarn),
        ] {
            if let Some(source) = npm_package(&directory, name) {
                sources.entry(tool.formula().to_owned()).or_default().push(source);
            }
        }
    }
    sources
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::symlink;

    #[test]
    fn mise_preserves_versions_and_separates_modern_yarn() -> anyhow::Result<()> {
        let inventory: MiseVersions = serde_json::from_value(serde_json::json!({
            "yarn": [
                {"version":"4.14.1", "installed":true, "install_path":"/custom tools/yarn"},
                {"version":"1.22.22", "installed":true},
                {"version":"latest", "installed":false}
            ],
            "core:pnpm": [{"version":"11.1.2", "installed":true, "install_path":"relative"}],
            "npm:unrelated": [{"version":"3", "installed":true}],
            "pipx:ruff[uv=true]": [{"version":"0.9.2", "installed":true}],
            "go:github.com/go-delve/delve/cmd/dlv": [{"version":"1.24.0", "installed":true}]
        }))?;
        let tools = mise_sources(&inventory);
        assert_eq!(tools.len(), 4);
        let yarn = &tools["yarn"];
        assert_eq!(yarn.len(), 2);
        assert_eq!(yarn[0].label(DeveloperTool::Yarn), "Yarn");
        assert_eq!(yarn[0].path.as_deref(), Some(Path::new("/custom tools/yarn")));
        assert_eq!(yarn[1].label(DeveloperTool::Yarn), "Yarn Classic");
        assert!(tools["pnpm"][0].path.is_none());
        assert_eq!(tools["delve"][0].manager, "Mise");
        assert_eq!(tools["ruff"][0].version, "0.9.2");
        Ok(())
    }

    #[test]
    fn npm_deduplicates_shared_directories_and_ignores_unrelated_manifests() -> anyhow::Result<()> {
        let root = tempfile::tempdir()?;
        let prefix = root.path().join("custom prefix");
        let alias = root.path().join("alias");
        let modules = prefix.join("lib/node_modules");
        for (dir, name, version) in [
            ("pnpm", "pnpm", "10.4.0"),
            ("yarn", "something-else", "1.0.0"),
            ("@yarnpkg/cli-dist", "@yarnpkg/cli-dist", "4.2.1"),
        ] {
            let package = modules.join(dir);
            fs::create_dir_all(&package)?;
            fs::write(package.join("package.json"), serde_json::json!({
                "name": name, "version": version
            }).to_string())?;
        }
        symlink(&prefix, &alias)?;
        let tools = npm_sources(vec![prefix, alias]);
        assert_eq!(tools["pnpm"].len(), 1);
        assert_eq!(tools["pnpm"][0].version, "10.4.0");
        assert_eq!(tools["yarn"].len(), 1);
        assert_eq!(tools["yarn"][0].manager, "npm");
        assert_eq!(tools["yarn"][0].label(DeveloperTool::Yarn), "Yarn");
        assert_eq!(tools["yarn"][0].path, Some(modules.join("@yarnpkg/cli-dist")));
        Ok(())
    }
}
