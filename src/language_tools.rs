use std::collections::{BTreeMap, BTreeSet};
use std::env;
use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, bail, ensure};
use serde::Deserialize;

use crate::brew::{Brew, Environment, Formula, is_executable};
use crate::command;
use crate::runtimes::{Mise, MiseTool, home_directory, valid_mise_version};

#[derive(Clone, Copy)]
pub enum DeveloperTool {
    Pnpm,
    Yarn,
    Gopls,
    Delve,
    CargoNextest,
    Uv,
    Ruff,
    Maven,
    Gradle,
}

impl DeveloperTool {
    pub const ALL: [Self; 9] = [
        Self::Pnpm,
        Self::Yarn,
        Self::Gopls,
        Self::Delve,
        Self::CargoNextest,
        Self::Uv,
        Self::Ruff,
        Self::Maven,
        Self::Gradle,
    ];

    pub fn for_environment(environment: Environment) -> &'static [Self] {
        match environment {
            Environment::Node => &[Self::Pnpm, Self::Yarn],
            Environment::Go => &[Self::Gopls, Self::Delve],
            Environment::Rust => &[Self::CargoNextest],
            Environment::Python => &[Self::Uv, Self::Ruff],
            Environment::Java => &[Self::Maven, Self::Gradle],
            _ => &[],
        }
    }

    pub fn formula(self) -> &'static str {
        match self {
            Self::Pnpm => "pnpm",
            Self::Yarn => "yarn",
            Self::Gopls => "gopls",
            Self::Delve => "delve",
            Self::CargoNextest => "cargo-nextest",
            Self::Uv => "uv",
            Self::Ruff => "ruff",
            Self::Maven => "maven",
            Self::Gradle => "gradle",
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Yarn => "Yarn Classic",
            Self::Delve => "Delve",
            Self::Ruff => "Ruff",
            Self::Maven => "Maven",
            Self::Gradle => "Gradle",
            _ => self.formula(),
        }
    }
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ToolRuntime {
    Brew(String),
    Mise { name: String, version: String },
}

impl ToolRuntime {
    fn mise_tool<'a>(
        &self,
        runtimes: &'a [MiseTool],
        environment: Environment,
    ) -> Result<&'a MiseTool> {
        let Self::Mise { name, version } = self else {
            bail!("未选择 Mise 版本");
        };
        runtimes
            .iter()
            .find(|tool| {
                tool.environment == environment && tool.name == *name && tool.version == *version
            })
            .context("未找到该 Mise 版本，请重新检测")
    }

    fn executable(
        &self,
        brew: Option<&Brew>,
        runtimes: &[MiseTool],
        environment: Environment,
        binary: &str,
    ) -> Result<PathBuf> {
        let executable = match self {
            Self::Brew(formula) => {
                ensure!(
                    Environment::from_formula(formula) == Some(environment),
                    "此 Homebrew 公式不属于 {}",
                    environment.label()
                );
                brew.context("未找到 Homebrew")?
                    .opt_path(formula)?
                    .join(environment.brew_bin_dir())
                    .join(binary)
            }
            Self::Mise { .. } => self
                .mise_tool(runtimes, environment)?
                .executable
                .clone()
                .context("Mise 未返回该版本的可执行文件")?,
        };
        ensure!(
            is_executable(&executable),
            "可执行文件不存在或不可执行：{}",
            executable.display()
        );
        Ok(executable)
    }
}

#[derive(Clone, Debug)]
pub struct NpmInfo {
    pub selection: Arc<NpmSelection>,
    pub packages: Vec<NpmPackage>,
}

// Retain what the user saw, including the aliases' resolved destinations,
// until the queued task actually has permission to modify the global tree.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct NpmSelection {
    target: ToolRuntime,
    node: PathBuf,
    npm: PathBuf,
    pub npm_version: String,
    modules: PathBuf,
    pub node_version: String,
    pub prefix: PathBuf,
    pub warning: Option<String>,
}

#[derive(Clone, Debug)]
pub struct NpmPackage {
    pub name: String,
    pub version: String,
}

#[derive(Deserialize)]
struct NpmListing {
    #[serde(default)]
    dependencies: BTreeMap<String, NpmDependency>,
}

#[derive(Deserialize)]
struct NpmDependency {
    version: Option<String>,
}

struct Npm<'a> {
    executable: PathBuf,
    bin: PathBuf,
    home: PathBuf,
    mise: Option<(&'a Mise, String)>,
}

impl<'a> Npm<'a> {
    fn resolve(
        brew: Option<&Brew>,
        mise: Option<&'a Mise>,
        runtimes: &[MiseTool],
        target: &ToolRuntime,
    ) -> Result<Self> {
        let node = target.executable(brew, runtimes, Environment::Node, "node")?;
        Self::for_node(mise, target, &node)
    }

    fn for_node(mise: Option<&'a Mise>, target: &ToolRuntime, node: &Path) -> Result<Self> {
        ensure!(node.is_absolute() && is_executable(node), "无法定位所选 Node.js");
        let bin = node.parent().context("无法识别该 Node.js 的安装目录")?;
        let executable = bin.join("npm");
        ensure!(is_executable(&executable), "该 Node.js 版本没有可用的 npm");
        let mise = match target {
            ToolRuntime::Brew(_) => None,
            ToolRuntime::Mise { name, version } => {
                ensure!(valid_mise_version(version), "无法识别该 Mise 版本");
                Some((mise.context("未找到 Mise")?, format!("{name}@{version}")))
            }
        };
        Ok(Self {
            executable,
            bin: bin.into(),
            home: home_directory().context("无法确定当前用户的主目录")?,
            mise,
        })
    }

    fn command(&self, args: &[&str], offline: bool) -> Result<Command> {
        self.command_for(&self.executable, args, offline)
    }

    fn command_for(&self, program: &Path, args: &[&str], offline: bool) -> Result<Command> {
        let mut command = if let Some((mise, tool)) = &self.mise {
            let mut command = mise.command(&["exec", tool, "--"], offline);
            command.arg(program);
            command
        } else {
            let path = env::join_paths(
                std::iter::once(self.bin.clone()).chain(
                    env::split_paths(&env::var_os("PATH").unwrap_or_default())
                        .filter(|path| path.is_absolute()),
                ),
            )
            .context("无法为该 npm 版本设置 PATH")?;
            let mut command = Command::new(program);
            command.env("PATH", path);
            command
        };
        command
            .current_dir(&self.home)
            .env("NPM_CONFIG_UPDATE_NOTIFIER", "false")
            .args(args);
        if offline {
            command.env("NPM_CONFIG_OFFLINE", "true");
        }
        Ok(command)
    }

    fn version(&self) -> Result<String> {
        let output = command::output_with_timeout(
            self.command(&["--version"], true)?, "读取 npm 版本", None, Duration::from_secs(5),
        )?;
        let version = output.trim();
        ensure!(!version.is_empty(), "npm 未返回版本号");
        Ok(version.to_owned())
    }

    fn prefix(&self, timeout: Duration) -> Result<PathBuf> {
        let output = command::output_with_timeout(
            self.command(&["prefix", "--global"], true)?,
            "读取 npm 全局安装前缀",
            None,
            timeout,
        )?;
        normalized_prefix(Path::new(output.trim_end_matches(['\r', '\n'])))
    }

    fn selection(
        &self,
        mise: Option<&Mise>,
        runtimes: &[MiseTool],
        formulae: &[Formula],
        target: &ToolRuntime,
    ) -> Result<NpmSelection> {
        // npm's env shebang resolves node via PATH. Check that the selected
        // Homebrew or Mise environment actually runs the expected executable.
        let output = command::output_with_timeout(
            self.command_for(Path::new("node"), &["-p", "JSON.stringify([process.execPath,process.versions.node])"], true)?,
            "核对 Node.js 运行环境", None, Duration::from_secs(5),
        )?;
        let (node, node_version): (PathBuf, String) = serde_json::from_str(output.trim())
            .context("无法识别 Node.js 版本和路径")?;
        ensure!(node.is_absolute() && !node_version.is_empty(), "Node.js 未返回有效的版本与可执行路径");
        let node = node.canonicalize()?;
        ensure!(node == self.bin.join("node").canonicalize()?,
            "npm 使用的 Node.js 与所选版本不一致，请刷新后重试");
        let prefix = self.prefix(Duration::from_secs(5))?;
        let modules = normalized_prefix(&prefix.join("lib/node_modules"))?;
        let mut shared = BTreeSet::new();
        let mut unknown = BTreeSet::new();
        for (other, path) in global_prefixes(mise, runtimes, formulae, Some(target)) {
            let name = match other {
                ToolRuntime::Brew(formula) => format!("Homebrew {formula}"),
                ToolRuntime::Mise { name, version } => format!("Mise {name}@{version}"),
            };
            match path.and_then(|dir| normalized_prefix(&dir.join("lib/node_modules")).ok()) {
                Some(dir) if dir == modules => { shared.insert(name); }
                None => { unknown.insert(name); }
                _ => (),
            }
        }
        let mut warnings = Vec::new();
        if !shared.is_empty() {
            warnings.push(format!("与 {} 共用全局目录，安装或卸载将同时影响这些版本",
                shared.into_iter().collect::<Vec<_>>().join("、")));
        }
        if !unknown.is_empty() {
            warnings.push(format!("无法确认 {} 是否共用此目录",
                unknown.into_iter().collect::<Vec<_>>().join("、")));
        }
        Ok(NpmSelection {
            target: target.clone(), node, node_version, prefix, modules,
            npm: self.executable.canonicalize()?, npm_version: self.version()?,
            warning: (!warnings.is_empty()).then(|| warnings.join("。")),
        })
    }
}

// An npm prefix may not exist until the first installation. Resolve its
// existing ancestors so aliases still compare equal before that first write.
fn normalized_prefix(prefix: &Path) -> Result<PathBuf> {
    ensure!(prefix.is_absolute() && !prefix.as_os_str().as_encoded_bytes().contains(&b'\n'),
        "npm 未返回有效的全局安装前缀");
    for ancestor in prefix.ancestors() {
        if ancestor.try_exists()? {
            ensure!(ancestor.is_dir(), "{} 不是目录", ancestor.display());
            let suffix = prefix.strip_prefix(ancestor)?;
            ensure!(suffix.components().all(|part| matches!(part, std::path::Component::Normal(_))),
                "无法确定 npm 全局安装前缀");
            let mut resolved = ancestor.canonicalize()?;
            if !suffix.as_os_str().is_empty() {
                resolved.push(suffix);
            }
            return Ok(resolved);
        }
        ensure!(ancestor.symlink_metadata().is_err(), "npm 全局安装路径中有失效的符号链接");
    }
    bail!("无法定位 npm 全局安装目录")
}

fn global_prefixes(
    mise: Option<&Mise>,
    runtimes: &[MiseTool],
    formulae: &[Formula],
    exclude: Option<&ToolRuntime>,
) -> Vec<(ToolRuntime, Option<PathBuf>)> {
    let brew = formulae.iter()
        .filter(|formula| formula.environment == Environment::Node && !formula.installed_versions.is_empty())
        .map(|formula| (
            ToolRuntime::Brew(formula.name.clone()),
            formula.install_path.as_ref().map(|root| root.join("bin/node")),
        ));
    let managed = runtimes.iter().filter(|tool| tool.environment == Environment::Node)
        .map(|tool| (
            ToolRuntime::Mise { name: tool.name.clone(), version: tool.version.clone() },
            tool.executable.clone(),
        ));
    let deadline = Instant::now() + Duration::from_secs(6);
    brew.chain(managed)
        .filter(|(target, _)| Some(target) != exclude)
        .map(|(target, node)| {
            let prefix = node.and_then(|node| {
                let remaining = deadline.checked_duration_since(Instant::now())?;
                Npm::for_node(mise, &target, &node).ok()?
                    .prefix(remaining.min(Duration::from_secs(3))).ok()
            });
            (target, prefix)
        }).collect()
}

pub(crate) fn npm_prefixes(mise: Option<&Mise>, runtimes: &[MiseTool], formulae: &[Formula]) -> Vec<PathBuf> {
    global_prefixes(mise, runtimes, formulae, None).into_iter()
        .filter_map(|(_, prefix)| prefix).collect::<BTreeSet<_>>().into_iter().collect()
}

pub fn npm_info(
    brew: Option<&Brew>,
    mise: Option<&Mise>,
    runtimes: &[MiseTool],
    formulae: &[Formula],
    target: &ToolRuntime,
) -> Result<NpmInfo> {
    let npm = Npm::resolve(brew, mise, runtimes, target)?;
    let selection = npm.selection(mise, runtimes, formulae, target)?;
    let mut list = npm.command(&["ls", "--global", "--depth=0", "--json", "--prefix"], true)?;
    list.arg(&selection.prefix);
    let listing = command::output_with_timeout(
        list, "读取 npm 全局包", None, Duration::from_secs(15),
    )?;
    let listing: NpmListing = serde_json::from_str(&listing).context("无法读取 npm 全局包列表")?;
    let packages = listing
        .dependencies
        .into_iter()
        .filter(|(name, _)| !protected_npm_package(name))
        .map(|(name, package)| NpmPackage {
            name,
            version: package.version.unwrap_or_else(|| "未知版本".into()),
        })
        .collect();
    Ok(NpmInfo {
        selection: Arc::new(selection),
        packages,
    })
}

pub fn npm_change(
    brew: Option<&Brew>,
    mise: Option<&Mise>,
    runtimes: &[MiseTool],
    formulae: &[Formula],
    target: &ToolRuntime,
    expected: &NpmSelection,
    package: &str,
    install: bool,
    proxy: Option<&str>,
    log: &(dyn Fn(&str) + Sync),
) -> Result<()> {
    let (name, version) = npm_package_spec(package.trim())?;
    ensure!(!protected_npm_package(name), "请通过 Node.js 管理随附的 {name}");
    let npm = Npm::resolve(brew, mise, runtimes, target)?;
    let selection = npm.selection(mise, runtimes, formulae, target)?;
    ensure!(&selection == expected,
        "Node.js 版本、npm 路径或全局目录共享情况已改变，请刷新后重新确认");
    // Pin only this invocation. Updating the user's npmrc would also affect
    // their terminal and other Node versions.
    let (operation, spec, args) = if install {
        let spec = format!("{name}@{}", version.unwrap_or("latest"));
        (
            format!("安装 npm 全局包 {spec}"),
            spec,
            &["install", "--global", "--foreground-scripts", "--prefix"][..],
        )
    } else {
        ensure!(version.is_none(), "卸载 npm 全局包时只需提供包名");
        (format!("卸载 npm 全局包 {name}"), name.to_owned(), &["uninstall", "--global", "--prefix"][..])
    };
    let mut process = npm.command(args, false)?;
    process.arg(&selection.prefix).arg("--").arg(spec);
    log(&format!("Node.js {} · npm 全局目录 {}", selection.node_version, selection.prefix.display()));
    stream_install(process, &operation, proxy, log, || {
        format!(
            "无法写入 npm 全局安装位置 {}。请在终端检查目录权限或配置可写的 npm 全局路径，再重试",
            selection.prefix.display()
        )
    })
}

fn npm_package_spec(input: &str) -> Result<(&str, Option<&str>)> {
    let version_start = input
        .get(1..)
        .and_then(|suffix| suffix.find('@'))
        .map(|index| index + 1);
    let (name, version) = match version_start {
        Some(index) => (&input[..index], Some(&input[index + 1..])),
        None => (input, None),
    };
    let valid_part = |part: &str| {
        part.as_bytes()
            .first()
            .is_some_and(u8::is_ascii_alphanumeric)
            && part
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || b"-_.".contains(&byte))
    };
    let valid_name = name.strip_prefix('@').map_or_else(
        || valid_part(name),
        |scope| {
            scope
                .split_once('/')
                .is_some_and(|(owner, package)| valid_part(owner) && valid_part(package))
        },
    );
    ensure!(
        name.len() <= 214 && valid_name && version.is_none_or(valid_mise_version),
        "请输入 npm 包名，可附加版本或标签，例如 pnpm、pnpm@10.0.0 或 @scope/tool"
    );
    Ok((name, version))
}

fn protected_npm_package(name: &str) -> bool {
    ["npm", "npx", "corepack"]
        .into_iter()
        .any(|package| name.eq_ignore_ascii_case(package))
}

#[derive(Clone, Debug)]
pub struct RustComponents {
    pub rustfmt: bool,
    pub clippy: bool,
    pub installable: bool,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RustComponent {
    Rustfmt,
    Clippy,
}

impl RustComponent {
    pub fn label(self) -> &'static str {
        match self {
            Self::Rustfmt => "rustfmt",
            Self::Clippy => "clippy",
        }
    }
}

pub fn rust_components(
    brew: Option<&Brew>,
    mise: Option<&Mise>,
    runtimes: &[MiseTool],
    target: &ToolRuntime,
) -> Result<RustComponents> {
    let rustc = target.executable(brew, runtimes, Environment::Rust, "rustc")?;
    if let Some(rustup) = Rustup::resolve(mise, runtimes, target, &rustc)
        && let Ok(output) = command::output(
            rustup.command(
                &["component", "list", "--installed", "--toolchain", &rustup.version],
                true,
            ),
            "读取 Rust 工具链组件",
            None,
        )
    {
        let installed = |component: RustComponent| {
            output.lines().map(str::trim).any(|line| {
                line == component.label()
                    || line
                        .strip_prefix(component.label())
                        .is_some_and(|suffix| suffix.starts_with('-'))
            })
        };
        return Ok(RustComponents {
            rustfmt: installed(RustComponent::Rustfmt),
            clippy: installed(RustComponent::Clippy),
            installable: true,
        });
    }
    let bin = rustc.parent().context("无法识别该 Rust 的安装目录")?;
    Ok(RustComponents {
        rustfmt: is_executable(&bin.join("rustfmt")),
        clippy: is_executable(&bin.join("cargo-clippy")),
        installable: false,
    })
}

pub fn install_rust_component(
    brew: Option<&Brew>,
    mise: Option<&Mise>,
    runtimes: &[MiseTool],
    target: &ToolRuntime,
    component: RustComponent,
    proxy: Option<&str>,
    log: &(dyn Fn(&str) + Sync),
) -> Result<()> {
    let rustc = target.executable(brew, runtimes, Environment::Rust, "rustc")?;
    let rustup = Rustup::resolve(mise, runtimes, target, &rustc)
        .context("此 Rust 版本不由 Rustup 管理，无法单独安装组件")?;
    let process = rustup.command(
        &["component", "add", "--toolchain", &rustup.version, component.label()],
        false,
    );
    stream_install(
        process,
        &format!("安装 Rust 组件 {}", component.label()),
        proxy,
        log,
        || "无法写入该 Rust 工具链。在终端检查工具链目录权限后重试".into(),
    )
}

struct Rustup<'a> {
    mise: &'a Mise,
    tool: String,
    version: String,
    executable: String,
}

impl<'a> Rustup<'a> {
    fn resolve(
        mise: Option<&'a Mise>,
        runtimes: &[MiseTool],
        target: &ToolRuntime,
        rustc: &Path,
    ) -> Option<Self> {
        let mise = mise?;
        let runtime = target.mise_tool(runtimes, Environment::Rust).ok()?;
        if !matches!(runtime.name.as_str(), "rust" | "core:rust")
            || !valid_mise_version(&runtime.version)
        {
            return None;
        }
        let version = runtime.version.clone();
        let tool = format!("{}@{version}", runtime.name);
        let selector = format!("--tool={tool}");
        let executable = command::output(
            mise.command(&["which", "rustup", &selector], true),
            "查找该版本的 Rustup",
            None,
        )
        .ok()
        .map(|output| PathBuf::from(output.trim()))
        .filter(|path| path.is_absolute() && is_executable(path))
        .or_else(|| {
            let rustup = runtime.install_path.as_ref()?.join("rustup");
            is_executable(&rustup).then_some(rustup)
        })?;
        let rustup = Self {
            mise,
            tool,
            version,
            executable: executable.into_os_string().into_string().ok()?,
        };
        let resolved = command::output(
            rustup.command(&["which", "--toolchain", &rustup.version, "rustc"], true),
            "匹配 Rustup 工具链",
            None,
        )
        .ok()?;
        let resolved = Path::new(resolved.trim());
        if !resolved.is_absolute()
            || fs::canonicalize(resolved).ok()? != fs::canonicalize(rustc).ok()?
        {
            return None;
        }
        Some(rustup)
    }

    fn command(&self, args: &[&str], offline: bool) -> Command {
        let mut mise_args = vec!["exec", self.tool.as_str(), "--", self.executable.as_str()];
        mise_args.extend_from_slice(args);
        let mut command = self.mise.command(&mise_args, offline);
        command.env("RUSTUP_AUTO_INSTALL", "0");
        command
    }
}

fn stream_install(
    process: Command,
    operation: &str,
    proxy: Option<&str>,
    log: &(dyn Fn(&str) + Sync),
    hint: impl FnOnce() -> String,
) -> Result<()> {
    let permission_error = |message: &str| {
        let message = message.to_ascii_lowercase();
        ["eacces", "eperm", "permission denied", "operation not permitted"]
            .into_iter()
            .any(|pattern| message.contains(pattern))
    };
    let requires_permission = AtomicBool::new(false);
    command::stream(process, operation, proxy, &|line| {
        if !line.starts_with("$ ") && permission_error(line) {
            requires_permission.store(true, Ordering::Relaxed);
        }
        log(line);
    })
    .map_err(|error| {
        if requires_permission.load(Ordering::Relaxed) || permission_error(&format!("{error:#}")) {
            error.context(hint())
        } else {
            error
        }
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::os::unix::fs::{PermissionsExt, symlink};

    #[test]
    fn npm_resolves_aliases_even_before_the_first_install() -> Result<()> {
        let root = tempfile::tempdir()?;
        let alias = root.path().join("alias");
        symlink(root.path(), &alias)?;
        assert_eq!(normalized_prefix(&alias.join("new prefix"))?,
            normalized_prefix(&root.path().join("new prefix"))?);
        assert!(normalized_prefix(Path::new("relative")).is_err());
        symlink(root.path().join("missing"), root.path().join("broken"))?;
        assert!(normalized_prefix(&root.path().join("broken/global")).is_err());
        Ok(())
    }

    #[test]
    fn npm_rechecks_the_selected_version_prefix_and_shared_installations() -> Result<()> {
        let temp = tempfile::Builder::new().prefix("usenv npm ").tempdir()?;
        let root = temp.path();
        let script = |path: &Path, commands: &str| -> Result<()> {
            fs::write(path, format!("#!/bin/sh\nset -eu\n{commands}\n"))?;
            fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
            Ok(())
        };
        let bin = root.join("bin");
        let other = root.join("brew");
        let prefix = root.join("global packages");
        fs::create_dir_all(&prefix)?;
        symlink(&prefix, root.join("alias"))?;
        let brew_bin = other.join("bin");
        for directory in [&bin, &brew_bin] {
            fs::create_dir_all(directory)?;
            script(&directory.join("node"), r#"printf '["%s","%s"]\n' "$0" "$(cat "${0%/*}/version")""#)?;
            script(&directory.join("npm"), r#"
                case "$1" in
                    --version) echo 11.0.0 ;;
                    prefix) cat "${0%/*}/prefix" ;;
                    ls) echo '{"dependencies":{}}' ;;
                    *) printf '%s\n' "$@" > "${0%/*}/write" ;;
                esac
            "#)?;
        }
        script(&root.join("mise"), r#"
            [ "$1" = exec ] && [ "$2" = node@24.1.0 ] && [ "$3" = -- ] || exit 1
            shift 3
            export PATH="${0%/*}/bin:/usr/bin:/bin"
            exec "$@"
        "#)?;
        fs::write(bin.join("version"), "24.1.0")?;
        fs::write(bin.join("prefix"), prefix.as_os_str().as_encoded_bytes())?;
        fs::write(brew_bin.join("prefix"), root.join("alias").as_os_str().as_encoded_bytes())?;
        let mise = Mise::for_test(root);
        let target = ToolRuntime::Mise { name: "node".into(), version: "24.1.0".into() };
        let tools = [MiseTool {
            environment: Environment::Node, name: "node".into(), version: "24.1.0".into(),
            install_path: Some(root.to_owned()), executable: Some(bin.join("node")),
            active: None, cargo_executable: None,
        }];
        let formulae = [Formula {
            environment: Environment::Node, name: "node@22".into(), version: None,
            install_path: Some(other), installed_versions: vec!["22.1.0".into()], installable: false,
        }];
        let info = npm_info(None, Some(&mise), &tools, &formulae, &target)?;
        assert_eq!(info.selection.node_version, "24.1.0");
        assert!(info.selection.warning.as_deref().unwrap().contains("node@22"));
        let change = || npm_change(None, Some(&mise), &tools, &formulae, &target,
            &info.selection, "example", false, None, &|_| {});
        fs::write(brew_bin.join("prefix"), root.as_os_str().as_encoded_bytes())?;
        assert!(change().is_err());
        fs::write(brew_bin.join("prefix"), prefix.as_os_str().as_encoded_bytes())?;
        fs::write(bin.join("version"), "24.2.0")?;
        assert!(change().is_err());
        fs::write(bin.join("version"), "24.1.0")?;
        fs::write(bin.join("prefix"), root.as_os_str().as_encoded_bytes())?;
        assert!(change().is_err());
        assert!(!bin.join("write").exists());
        fs::write(bin.join("prefix"), prefix.as_os_str().as_encoded_bytes())?;
        change()?;
        assert_eq!(fs::read_to_string(bin.join("write"))?,
            format!("uninstall\n--global\n--prefix\n{}\n--\nexample\n", prefix.canonicalize()?.display()));
        Ok(())
    }
}
