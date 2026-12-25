use std::collections::{BTreeMap, VecDeque};
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::{Arc, Mutex, mpsc};
use std::time::{Duration, Instant, SystemTime};

use anyhow::{Context, Result, ensure};
use serde::{Deserialize, Serialize};

use crate::brew::{Brew, CatalogUpdate, Environment, Formula, PackageChange};
use crate::service::{Service, ServiceAction, ServiceBackend};
use crate::brew_preferences::{self, BrewConfig, BrewPreferences};
use crate::cache;
use crate::config::{self, ConfigKind, ServicePaths};
use crate::diagnostics::{self, CurrentJava, ServiceReport};
use crate::elasticsearch::{Elasticsearch, launch_domain};
use crate::instance::Instance;
use crate::language_tools::{self, NpmInfo, NpmSelection, RustComponent, RustComponents, ToolRuntime};
use crate::login;
use crate::php_compatibility::{self, Compatibility};
use crate::php_extensions::{self, Extension, ExtensionInfo, Operation as ExtensionOperation};
use crate::runtimes::{Mise, MiseTool};
use crate::settings::{MAX_PARALLEL_INSTALLS, MIN_PARALLEL_INSTALLS, Settings, SettingsStore, ShellFile, Theme};
use crate::setup;
use crate::sites::{self, Site};
use crate::tool_sources::{self, ToolSources};
use crate::updates::{self, UpdatePhase, UpdateStatus};
pub use crate::language_tools::DeveloperTool;

mod history;

#[derive(Clone, Default)]
pub struct Snapshot {
    pub generation: u64,
    pub managers_checked: bool,
    brew_inventory_revision: u64,
    mise_inventory_revision: u64,
    pub brew_path: Option<PathBuf>,
    pub brew_detection_failed: bool,
    pub brew_inventory_error: Option<String>,
    pub mise_inventory_errors: BTreeMap<Environment, String>,
    pub brew_details: Option<BrewDetails>,
    pub mise: Option<Mise>,
    pub mise_version: Option<String>,
    pub mise_configs: Option<Vec<PathBuf>>,
    pub formulae: Vec<Formula>,
    pub mise_tools: Vec<MiseTool>,
    pub services: Vec<Service>,
    // A full Homebrew scan can overlap a restart, even if the final status is unchanged.
    brew_service_revisions: BTreeMap<String, u64>,
    pub settings: Settings,
    pub service_paths: Option<(String, ServicePaths)>,
    cached_service_paths: BTreeMap<(String, bool), CachedServicePaths>,
    pub app_login: login::LoginStatus,
    pub busy: Option<String>,
    pub service_operation: Option<(Service, ServiceAction)>,
    pub notice: Option<String>,
    pub error: Option<String>,
    pub output_tasks: VecDeque<OutputTask>,
    history: Option<history::Recorder>,
    pub runtime_details: Option<(RuntimeTarget, RuntimeDetails)>,
    pub php_compatibility: BTreeMap<Extension, PhpCompatibility>,
    pub developer_tools: BTreeMap<String, String>,
    pub mise_developer_tools: ToolSources,
    pub npm_developer_tools: ToolSources,
    npm_scan_revision: u64,
    npm_scan_running: bool,
    pub terminal_report: Option<(Environment, String)>,
    pub current_java: CurrentJavaStatus,
    service_report: Option<(String, ServiceReport)>,
    pub update: UpdateStatus,
    pub dismissed_update_version: Option<String>,
    pub site: Option<Site>,
    pending_visibility: BTreeMap<Environment, (u64, bool)>,
    pending_theme: Option<(u64, Theme)>,
    pending_parallel_installs: Option<(u64, u8)>,
}

#[derive(PartialEq, Eq)]
pub struct MenuSnapshot {
    pub busy: Option<String>,
    pub has_error: bool,
    pub can_refresh: bool,
    pub installation_counts: (usize, usize),
    pub services: Vec<MenuService>,
}

#[derive(PartialEq, Eq)]
pub struct MenuService {
    pub formula: String,
    pub environment: Environment,
    pub running: bool,
    pub toggle: ServiceAction,
    pub enabled: bool,
    pub can_restart: bool,
}

#[derive(Clone, Default)]
pub enum CurrentJavaStatus {
    #[default]
    Idle,
    Checking(u64),
    Ready(Option<CurrentJava>),
    Failed(String),
}

#[derive(Clone)]
pub struct BrewDetails {
    pub version: Option<String>,
    pub prefix: PathBuf,
    pub config: Result<BrewConfig, String>,
}

impl BrewDetails {
    fn read(brew: &Brew) -> Self {
        Self {
            version: brew.version().ok(),
            prefix: brew.prefix().to_owned(),
            config: BrewConfig::discover(brew.prefix()).map_err(|error| format!("{error:#}")),
        }
    }
}

#[derive(Clone)]
struct CachedServicePaths {
    paths: ServicePaths,
    config_modified: Option<SystemTime>,
}

impl CachedServicePaths {
    fn config_modified(paths: &ServicePaths) -> Option<SystemTime> {
        paths.config.as_ref()?.metadata().ok()?.modified().ok()
    }
}

const INVENTORY_FILE: &str = "installed-inventory-v1.json";

#[derive(Default, Deserialize, Serialize)]
struct SavedInventory {
    brew: Option<SavedBrewInventory>,
    mise: Option<SavedMiseInventory>,
}

#[derive(Deserialize, Serialize)]
struct SavedBrewInventory {
    path: PathBuf,
    formulae: Vec<Formula>,
    developer_tools: BTreeMap<String, String>,
}

#[derive(Deserialize, Serialize)]
struct SavedMiseInventory {
    path: PathBuf,
    tools: Vec<MiseTool>,
}

impl SavedInventory {
    fn restore(&self, snapshot: &mut Snapshot) {
        if let Some(saved) = &self.brew
            && snapshot.brew_path.as_ref() == Some(&saved.path)
        {
            snapshot.formulae = saved.formulae.clone();
            snapshot.developer_tools = saved.developer_tools.clone();
        }
        if let Some(saved) = &self.mise
            && snapshot.mise.as_ref().map(Mise::path) == Some(saved.path.as_path())
        {
            snapshot.mise_tools = saved.tools.clone();
        }
    }

    fn update(&mut self, snapshot: &Snapshot) {
        if snapshot.brew_inventory_error.is_none() {
            self.brew = snapshot.brew_path.clone().map(|path| SavedBrewInventory {
                path,
                formulae: snapshot.formulae
                    .iter()
                    .filter(|formula| !formula.installed_versions.is_empty())
                    .cloned()
                    .map(|mut formula| {
                        formula.version = None;
                        formula.installable = false;
                        formula
                    })
                    .collect(),
                developer_tools: snapshot.developer_tools.clone(),
            });
        }
        if let Some(mise) = &snapshot.mise {
            let previous = self.mise.as_ref().filter(|saved| saved.path == mise.path());
            let mut tools: Vec<_> = snapshot.mise_tools.iter()
                .filter(|tool| !snapshot.mise_inventory_errors.contains_key(&tool.environment))
                .cloned()
                .collect();
            if let Some(previous) = previous {
                tools.extend(previous.tools.iter()
                    .filter(|tool| snapshot.mise_inventory_errors.contains_key(&tool.environment))
                    .cloned());
            }
            self.mise = Some(SavedMiseInventory { path: mise.path().to_owned(), tools });
        } else {
            self.mise = None;
        }
    }

    fn save(&self) {
        let _ = cache::write(INVENTORY_FILE, self);
    }
}

#[derive(Clone)]
pub struct OutputTask {
    pub id: u64,
    pub title: String,
    pub status: TaskStatus,
    pub submitted_at: SystemTime,
    started: Option<Instant>,
    elapsed: Option<Duration>,
    pub lines: Arc<VecDeque<Arc<str>>>,
    pub omitted_lines: usize,
    pub terminal_install: Option<TerminalInstall>,
    pub command_line_tools_required: bool,
    scope: Option<InstallScope>,
    action: Option<Action>,
    refresh: Option<RefreshQuery>,
    // Completion order can differ from submission order, and refresh retries reuse the task ID.
    unread_failure: Option<u64>,
}

impl OutputTask {
    const MAX_LINES: usize = 1200;

    fn new(id: u64, title: String, action: Action, scope: Option<InstallScope>, status: TaskStatus) -> Self {
        Self {
            id, title, action: Some(action), scope, status,
            submitted_at: SystemTime::now(),
            started: (status == TaskStatus::Running).then(Instant::now),
            elapsed: None,
            lines: Arc::default(),
            omitted_lines: 0,
            terminal_install: None,
            command_line_tools_required: false,
            refresh: None,
            unread_failure: None,
        }
    }

    pub fn elapsed(&self) -> Option<Duration> {
        self.started.map(|started| started.elapsed()).or(self.elapsed)
    }

    pub fn archived(&self) -> bool {
        self.action.is_none()
    }

    fn finish(&mut self, status: TaskStatus) {
        self.elapsed = self.started.take().map(|started| started.elapsed());
        self.status = status;
    }

    fn append(&mut self, line: &str) {
        const MAX_LINE_BYTES: usize = 8192;
        let line = if line.len() > MAX_LINE_BYTES {
            let mut end = MAX_LINE_BYTES;
            while !line.is_char_boundary(end) {
                end -= 1;
            }
            Arc::<str>::from(format!("{}…", &line[..end]))
        } else {
            Arc::from(line)
        };
        let lines = Arc::make_mut(&mut self.lines);
        if lines.len() == Self::MAX_LINES {
            lines.pop_front();
            self.omitted_lines += 1;
        }
        lines.push_back(line);
    }
}

#[derive(Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum TaskStatus {
    Queued,
    Running,
    Finished,
    Failed,
    RefreshFailed,
    Cancelled,
    Unconfirmed,
}

impl TaskStatus {
    pub fn active(self) -> bool {
        matches!(self, Self::Queued | Self::Running)
    }
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum InstallScope {
    Brew,
    MiseSetup,
    Mise(Environment),
    NpmBrew,
    NpmMise,
}

impl InstallScope {
    fn conflicts(self, other: Self) -> bool {
        use InstallScope::*;
        match (self, other) {
            (NpmBrew | NpmMise, Brew | MiseSetup | Mise(Environment::Node) | NpmBrew | NpmMise)
            | (Brew | MiseSetup | Mise(Environment::Node), NpmBrew | NpmMise) => true,
            (MiseSetup, Mise(_)) | (Mise(_), MiseSetup) => true,
            _ => self == other,
        }
    }
}

fn service_install_scope(service: &Service) -> InstallScope {
    match service.backend {
        ServiceBackend::Homebrew => InstallScope::Brew,
        ServiceBackend::MiseLaunchd => InstallScope::Mise(service.environment),
    }
}

enum InstallWait<'a> {
    Foreground,
    Service(&'a str),
    Install(&'a str),
    Limit,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RuntimeTarget {
    Php(String),
    Npm(ToolRuntime),
    Rust(ToolRuntime),
}

#[derive(Clone, Debug)]
enum RefreshQuery {
    BrewInventory,
    BrewSetup,
    BrewUpdate,
    MiseInventory,
    MiseSetup,
    Runtime(RuntimeTarget),
}

impl std::fmt::Display for RefreshQuery {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("操作已完成，重新读取状态时出错")
    }
}

impl RefreshQuery {
    fn run(self, brew: &mut Option<Brew>, snapshot: &mut Snapshot) -> Result<()> {
        self.read(brew, snapshot).context(self)
    }

    fn read(&self, brew: &mut Option<Brew>, snapshot: &mut Snapshot) -> Result<()> {
        match self {
            Self::BrewInventory => refresh_brew_inventory(brew.as_ref().context("未检测到 Homebrew")?, snapshot),
            Self::BrewSetup | Self::BrewUpdate => {
                if matches!(self, Self::BrewSetup) {
                    *brew = None;
                    *brew = Some(Brew::detect()?.context("安装结束后未检测到 Homebrew")?);
                }
                let current = brew.as_ref().context("未检测到 Homebrew")?;
                snapshot.brew_path = Some(current.path().to_owned());
                snapshot.brew_detection_failed = false;
                snapshot.brew_details = Some(BrewDetails::read(current));
                refresh_brew_inventory(current, snapshot)?;
                refresh_brew_catalog(current, snapshot, matches!(self, Self::BrewUpdate));
                Ok(())
            }
            Self::MiseInventory => refresh_mise(snapshot),
            Self::MiseSetup => {
                snapshot.mise = Mise::detect();
                snapshot.mise_version = None;
                let mise = snapshot.mise.as_ref().context("安装结束后未检测到 Mise")?;
                snapshot.mise_version = Some(mise.version()?);
                refresh_mise(snapshot)
            }
            Self::Runtime(target) => inspect_runtime(brew.as_ref(), snapshot, target.clone()),
        }
    }
}

#[derive(Clone)]
pub enum RuntimeDetails {
    Php(Vec<ExtensionInfo>),
    Npm(NpmInfo),
    Rust(RustComponents),
}

#[derive(Clone)]
pub enum PhpCompatibility {
    Checking,
    Available(Compatibility),
    Unavailable,
}

#[derive(Clone)]
pub enum TerminalInstall {
    Formula(String),
    DeveloperTool(DeveloperTool),
    PackageChange(String, PackageChange),
}

impl TerminalInstall {
    fn label(&self) -> &str {
        match self {
            Self::Formula(formula) | Self::PackageChange(formula, _) => formula,
            Self::DeveloperTool(tool) => tool.label(),
        }
    }
}

impl Snapshot {
    fn record_output(&self) {
        if let Some(history) = &self.history {
            history.changed();
        }
    }

    fn menu_snapshot(&self) -> MenuSnapshot {
        MenuSnapshot {
            busy: self.busy.clone(),
            has_error: self.error.is_some() || self.unread_failure().is_some(),
            can_refresh: self.action_available(&Action::Refresh),
            installation_counts: self.installation_counts(),
            services: self.services.iter().map(|service| {
                let toggle = service.toggle_action();
                MenuService {
                    formula: service.formula.clone(),
                    environment: service.environment,
                    running: service.running,
                    toggle,
                    enabled: self.action_available(&Action::Service(service.formula.clone(), toggle)),
                    can_restart: service.can_perform(ServiceAction::Restart),
                }
            }).collect(),
        }
    }

    fn service(&self, formula: &str) -> Option<&Service> {
        self.services.iter().find(|service| service.formula == formula)
    }

    pub fn service_report_for(&self, formula: &str) -> Option<&ServiceReport> {
        self.service_report.as_ref()
            .filter(|(selected, _)| selected == formula)
            .map(|(_, report)| report)
    }

    fn closes_service_report(&self, action: &Action) -> bool {
        matches!(action, Action::DiagnoseService(formula) if self.service_report_for(formula).is_some())
    }

    fn finish_java_check(&mut self, id: u64, result: Result<Option<CurrentJava>, String>) {
        if matches!(self.current_java, CurrentJavaStatus::Checking(current) if current == id) {
            self.current_java = match result {
                Ok(java) => CurrentJavaStatus::Ready(java),
                Err(error) => CurrentJavaStatus::Failed(error),
            };
        }
    }

    pub fn brew_available(&self) -> bool {
        self.brew_path.is_some() && !self.brew_detection_failed
    }

    fn mark_mise_inventory_stale(&mut self, reason: String) {
        self.mise_inventory_errors = Environment::ALL.into_iter()
            .filter(|env| Mise::supports(*env))
            .map(|environment| (environment, reason.clone()))
            .collect();
    }

    fn mise_tools_for_operation(&self, environment: Environment) -> Result<std::borrow::Cow<'_, [MiseTool]>> {
        if self.mise_inventory_errors.contains_key(&environment) {
            let mise = self.mise.as_ref().context("请先刷新以检测 Mise")?;
            return Ok(std::borrow::Cow::Owned(mise.installed()
                .context("无法确认 Mise 安装清单，请刷新后重试")?));
        }
        Ok(std::borrow::Cow::Borrowed(&self.mise_tools))
    }

    pub fn brew_preferences(&self) -> Option<&BrewPreferences> {
        self.brew_details.as_ref()?.config.as_ref().ok()?.preferences.as_ref().ok()
    }

    fn paths_key(&self, formula: &str) -> (String, bool) {
        (formula.to_owned(), self.settings.managed_services.contains(formula))
    }

    fn toggle_cached_paths(&mut self, formula: &str) -> bool {
        if self.service_paths.as_ref().is_some_and(|(selected, _)| selected == formula) {
            self.service_paths = None;
            return true;
        }
        if let Some(cached) = self.cached_service_paths.get(&self.paths_key(formula))
            && cached.config_modified == CachedServicePaths::config_modified(&cached.paths)
        {
            self.service_paths = Some((formula.to_owned(), cached.paths.clone()));
            return true;
        }
        false
    }

    fn invalidate_paths(&mut self, formula: &str) {
        self.cached_service_paths.retain(|(cached, _), _| cached != formula);
        if self.service_paths.as_ref().is_some_and(|(selected, _)| selected == formula) {
            self.service_paths = None;
        }
        if self.service_report_for(formula).is_some() {
            self.service_report = None;
        }
    }

    fn replace_brew_formulae(&mut self, formulae: Vec<Formula>) {
        let changed: Vec<_> = self.formulae.iter().filter(|old| {
            !old.installed_versions.is_empty() && !formulae.iter().any(|new| {
                old.name == new.name && old.installed_versions == new.installed_versions
                    && old.install_path == new.install_path
            })
        }).map(|formula| formula.name.clone()).collect();
        for formula in changed {
            self.invalidate_paths(&formula);
        }
        self.formulae = formulae;
    }

    pub fn environment_visible(&self, environment: Environment) -> bool {
        self.pending_visibility.get(&environment).map_or_else(
            || self.settings.environment_visible(environment),
            |(_, visible)| *visible,
        )
    }

    pub fn theme(&self) -> Theme {
        self.pending_theme
            .map_or(self.settings.theme, |(_, theme)| theme)
    }

    pub fn parallel_installs(&self) -> u8 {
        self.pending_parallel_installs.map_or(self.settings.parallel_installs, |(_, limit)| limit)
    }

    pub fn unread_failure(&self) -> Option<&OutputTask> {
        self.output_tasks.iter()
            .filter(|task| task.unread_failure.is_some())
            .max_by_key(|task| task.unread_failure)
    }

    pub fn installation_counts(&self) -> (usize, usize) {
        self.output_tasks.iter().filter(|task| task.scope.is_some()).fold((0, 0), |(running, queued), task| match task.status {
            TaskStatus::Running => (running + 1, queued),
            TaskStatus::Queued => (running, queued + 1),
            _ => (running, queued),
        })
    }

    pub fn install_controls_enabled(&self) -> bool {
        self.busy.is_none() || self.service_operation.is_some()
    }

    fn running_installs(&self) -> impl Iterator<Item = &OutputTask> {
        self.output_tasks.iter().filter(|task| task.status == TaskStatus::Running && task.scope.is_some())
    }

    fn install_wait<'a>(
        &'a self,
        action: &Action,
        scope: InstallScope,
        running: &[&'a OutputTask],
    ) -> Option<InstallWait<'a>> {
        if !self.install_controls_enabled() {
            return Some(InstallWait::Foreground);
        }
        if let Some((service, _)) = &self.service_operation
            && action.install_conflicts_with_service(scope, service)
        {
            return Some(InstallWait::Service(&service.formula));
        }
        if let Some(task) = running.iter().copied()
            .find(|task| task.scope.is_some_and(|other| scope.conflicts(other)))
        {
            return Some(InstallWait::Install(&task.title));
        }
        let limit = self.settings.parallel_installs.min(self.parallel_installs());
        (running.len() >= usize::from(limit)).then_some(InstallWait::Limit)
    }

    pub fn install_wait_message(&self, task: &OutputTask) -> Option<String> {
        if task.status != TaskStatus::Queued {
            return None;
        }
        let running: Vec<_> = self.running_installs().collect();
        Some(match self.install_wait(task.action.as_ref()?, task.scope?, &running) {
            Some(InstallWait::Foreground) => "等待当前操作结束".into(),
            Some(InstallWait::Service(formula)) => format!("等待 {formula} 服务操作结束"),
            Some(InstallWait::Install(title)) => format!("等待「{title}」结束"),
            Some(InstallWait::Limit) => "等待空出的并行安装名额".into(),
            None => "等待开始安装".into(),
        })
    }

    fn finish_service_operation(&mut self, result: Result<()>) {
        if let Some((service, _)) = self.service_operation.take() {
            if service.backend == ServiceBackend::Homebrew {
                self.brew_service_revisions.insert(service.formula.clone(), self.generation + 1);
            }
            self.invalidate_paths(&service.formula);
            self.busy = None;
            match result {
                Ok(()) => self.notice = Some(format!("已更新 {} 服务", service.formula)),
                Err(error) => self.error = Some(format!("{error:#}")),
            }
            self.generation += 1;
        }
    }

    pub fn active_install(&self, action: &Action) -> Option<TaskStatus> {
        let scope = action.install_scope()?;
        let title = action.log_title()?;
        self.output_tasks.iter().find(|task| {
            task.scope == Some(scope) && task.title == title && task.status.active()
        }).map(|task| task.status)
    }

    fn set_update_phase(&mut self, next: UpdatePhase) {
        if let UpdateStatus::InProgress(_, phase) = &mut self.update
            && *phase != next
        {
            *phase = next;
            self.generation += 1;
        }
    }

    pub fn action_available(&self, action: &Action) -> bool {
        if self.update.phase() == Some(UpdatePhase::Installing) {
            return false;
        }
        if self.closes_service_report(action) {
            return true;
        }
        if self.brew_detection_failed
            && matches!(action.install_scope().or_else(|| action.foreground_scope(self)),
                Some(InstallScope::Brew | InstallScope::NpmBrew))
        {
            return false;
        }
        if let Action::Service(formula, operation) = action {
            return self.busy.is_none() && self.service(formula).is_some_and(|service| {
                service.can_perform(*operation) && !self.running_installs().any(|task| {
                    task.scope.is_some_and(|scope| {
                        task.action.as_ref().is_some_and(|action| action.install_conflicts_with_service(scope, service))
                    })
                })
            });
        }
        if matches!(action, Action::CheckUpdate) {
            return !matches!(self.update, UpdateStatus::Checking) && self.update.phase().is_none();
        }
        if matches!(action, Action::ReadCurrentJava) {
            return !matches!(self.current_java, CurrentJavaStatus::Checking(_));
        }
        if matches!(action, Action::CheckTerminal(..)) {
            return !self.output_tasks.iter().any(|task| task.scope.is_none() && task.status.active());
        }
        if action.install_scope().is_some() {
            return self.active_install(action).is_none();
        }
        self.busy.is_none() && action.foreground_scope(self).is_none_or(|scope| {
            !self.running_installs().any(|task| task.scope.is_some_and(|running| running.conflicts(scope)))
        })
    }
}

#[derive(Clone)]
pub enum Action {
    Refresh,
    OpenHomebrewInstaller,
    UpdateHomebrew,
    OpenBrewConfig,
    SaveBrewPreferences(BrewPreferences),
    OpenTerminalInstall(TerminalInstall),
    InstallCommandLineTools(u64),
    InstallMiseManager,
    OpenMiseGlobalConfig,
    ToggleMiseConfigs,
    OpenMiseConfig(PathBuf),
    Install(String),
    InstallMise(Environment, String),
    ChangeBrew(String, PackageChange),
    UninstallMise(Environment, String, String),
    CheckTerminal(Environment, Option<PathBuf>),
    ReadCurrentJava,
    DiagnoseService(String),
    CheckUpdate,
    CreateSite { nginx: String, php: String, root: PathBuf, port: u16 },
    OpenSite,
    InspectRuntime(RuntimeTarget),
    PhpExtension(String, u32, Extension, ExtensionOperation),
    OpenPhpExtensionConfig(String, Extension),
    NpmChange(ToolRuntime, Arc<NpmSelection>, String, bool),
    InstallRustComponent(ToolRuntime, RustComponent),
    InstallDeveloperTool(DeveloperTool),
    SetMiseGlobal(Environment, String, String),
    SetDefault(String),
    ClearDefault(String),
    Service(String, ServiceAction),
    OpenConfig(String, ConfigKind),
    EditShellFile(ShellFile),
    ShowPaths(String),
    SetManaged(String, bool),
    OpenInstance(String),
    OpenCredentials(String),
    SetProxy(String),
    AppLogin(bool),
    SetQuietLogin(bool),
}

impl Action {
    fn install_scope(&self) -> Option<InstallScope> {
        match self {
            Self::OpenHomebrewInstaller | Self::UpdateHomebrew | Self::OpenTerminalInstall(_) | Self::Install(_)
            | Self::ChangeBrew(..)
            | Self::InstallDeveloperTool(_) | Self::PhpExtension(_, _, _, ExtensionOperation::Install(_)) => Some(InstallScope::Brew),
            Self::InstallMiseManager => Some(InstallScope::MiseSetup),
            Self::InstallMise(environment, _) | Self::UninstallMise(environment, ..) => {
                Some(InstallScope::Mise(*environment))
            }
            Self::NpmChange(ToolRuntime::Brew(_), ..) => Some(InstallScope::NpmBrew),
            Self::NpmChange(ToolRuntime::Mise { .. }, ..) => Some(InstallScope::NpmMise),
            Self::InstallRustComponent(ToolRuntime::Mise { .. }, _) => Some(InstallScope::Mise(Environment::Rust)),
            Self::InstallRustComponent(ToolRuntime::Brew(_), _) => Some(InstallScope::Brew),
            _ => None,
        }
    }

    fn foreground_scope(&self, snapshot: &Snapshot) -> Option<InstallScope> {
        match self {
            Self::SetMiseGlobal(..) => Some(InstallScope::MiseSetup),
            Self::Service(formula, _) | Self::DiagnoseService(formula) => {
                snapshot.service(formula).map(service_install_scope)
            }
            Self::SetDefault(_) | Self::SetManaged(..) | Self::SaveBrewPreferences(_)
            | Self::PhpExtension(..) => {
                Some(InstallScope::Brew)
            }
            Self::CreateSite { .. } => Some(InstallScope::Brew),
            _ => None,
        }
    }

    fn install_conflicts_with_service(&self, scope: InstallScope, service: &Service) -> bool {
        if !scope.conflicts(service_install_scope(service)) {
            return false;
        }
        let package = match self {
            Self::Install(package) | Self::OpenTerminalInstall(TerminalInstall::Formula(package))
            | Self::PhpExtension(package, ..) => package,
            Self::InstallDeveloperTool(_) | Self::OpenTerminalInstall(TerminalInstall::DeveloperTool(_))
            | Self::NpmChange(..) | Self::InstallRustComponent(..) => return false,
            _ => return true,
        };
        let Some(package) = Environment::from_formula(package) else {
            return true;
        };
        service.environment == package || matches!((service.environment, package),
            (Environment::Mysql, Environment::Mariadb) | (Environment::Mariadb, Environment::Mysql)
        )
    }

    fn log_title(&self) -> Option<String> {
        match self {
            Self::OpenHomebrewInstaller => Some("安装 Homebrew".into()),
            Self::UpdateHomebrew => Some("更新 Homebrew".into()),
            Self::OpenTerminalInstall(TerminalInstall::PackageChange(formula, change)) => {
                Some(format!("在终端{}{formula}", change.label()))
            }
            Self::OpenTerminalInstall(install) => Some(format!("终端安装 {}", install.label())),
            Self::InstallMiseManager => Some("安装 Mise".into()),
            Self::Install(formula) => Some(format!("安装 {formula}")),
            Self::InstallMise(environment, version) => {
                Some(format!("安装 {} {version}", environment.label()))
            }
            Self::ChangeBrew(formula, change) => Some(format!("{} {formula}", change.label())),
            Self::UninstallMise(_, name, version) => Some(format!("卸载 {name} {version}（Mise）")),
            Self::PhpExtension(formula, _, extension, ExtensionOperation::Install(_)) => {
                Some(format!("为 {formula} 安装 {}", extension.label()))
            }
            Self::NpmChange(target, _, package, install) => {
                let verb = if *install { "安装" } else { "卸载" };
                Some(format!("{} · npm {verb} {package}", runtime_install_label(target)))
            }
            Self::InstallRustComponent(target, component) => Some(format!(
                "{} · 安装 {}", runtime_install_label(target), component.label()
            )),
            Self::InstallDeveloperTool(tool) => Some(format!("安装 {}", tool.label())),
            _ => None,
        }
    }

    fn progress(&self) -> String {
        match self {
            Self::Refresh => "正在读取开发环境…".into(),
            Self::OpenHomebrewInstaller => "正在打开 Homebrew 安装…".into(),
            Self::UpdateHomebrew => "正在更新 Homebrew…".into(),
            Self::OpenBrewConfig => "正在打开 Homebrew 配置…".into(),
            Self::SaveBrewPreferences(_) => "正在保存 Homebrew 配置…".into(),
            Self::OpenTerminalInstall(_) => "正在打开终端安装…".into(),
            Self::InstallCommandLineTools(_) => "正在打开 macOS 安装提示…".into(),
            Self::InstallMiseManager => "正在下载安装 Mise…".into(),
            Self::OpenMiseGlobalConfig | Self::OpenMiseConfig(_) => "正在打开 Mise 配置…".into(),
            Self::ToggleMiseConfigs => "正在读取 Mise 配置文件…".into(),
            Self::Install(formula) => format!("正在安装 {formula}…"),
            Self::InstallMise(environment, version) => {
                format!("Mise 正在安装 {} {version}…", environment.label())
            }
            Self::ChangeBrew(..) | Self::UninstallMise(..) => {
                format!("正在{}…", self.log_title().unwrap_or_default())
            }
            Self::CheckTerminal(environment, _) => format!("正在检查终端中的 {}…", environment.label()),
            Self::ReadCurrentJava => "正在读取终端中的 Java…".into(),
            Self::DiagnoseService(formula) => format!("正在读取 {formula} 服务详情…"),
            Self::CheckUpdate => "正在检查应用更新…".into(),
            Self::CreateSite { .. } => "正在生成本地站点配置…".into(),
            Self::OpenSite => "正在打开站点配置…".into(),
            Self::InspectRuntime(_) => "正在读取工具和扩展…".into(),
            Self::PhpExtension(_, _, extension, _) => format!("正在更新 {} 扩展…", extension.label()),
            Self::OpenPhpExtensionConfig(_, extension) => {
                format!("正在打开 {} 配置…", extension.label())
            }
            Self::NpmChange(..)
            | Self::InstallRustComponent(_, _)
            | Self::InstallDeveloperTool(_) => format!("正在{}…", self.log_title().unwrap_or_default()),
            Self::SetMiseGlobal(..) => "正在更新 Mise 全局版本…".into(),
            Self::SetDefault(_) | Self::ClearDefault(_) => "正在更新终端默认版本…".into(),
            Self::Service(formula, _) => format!("正在更新 {formula} 服务…"),
            Self::OpenConfig(formula, _) => format!("正在打开 {formula} 配置…"),
            Self::EditShellFile(file) => format!("正在打开 {}…", file.name()),
            Self::ShowPaths(formula) => format!("正在读取 {formula} 路径…"),
            Self::SetManaged(formula, true) => format!("正在为 {formula} 准备独立实例…"),
            Self::SetManaged(formula, false) => format!("正在恢复 {formula} 的 Homebrew 配置…"),
            Self::OpenInstance(formula) => format!("正在打开 {formula} 目录…"),
            Self::OpenCredentials(formula) => format!("正在打开 {formula} 初始凭据…"),
            Self::SetProxy(_) => "正在保存代理…".into(),
            Self::AppLogin(_) => "正在更新登录项…".into(),
            Self::SetQuietLogin(_) => "正在保存登录启动偏好…".into(),
        }
    }
}

fn runtime_install_label(runtime: &ToolRuntime) -> String {
    match runtime {
        ToolRuntime::Brew(formula) => formula.clone(),
        ToolRuntime::Mise { name, version } => format!("{name} {version}"),
    }
}

#[derive(Clone, Copy)]
pub enum Preference {
    Visibility(Environment, bool),
    Theme(Theme),
    ParallelInstalls(u8),
}

enum Request {
    Action(Action, mpsc::Sender<Request>),
    Refresh(mpsc::Sender<Request>),
    FinishRefresh {
        sender: mpsc::Sender<Request>,
        started: u64,
        source: Option<Brew>,
        login: login::LoginStatus,
        result: Result<()>,
    },
    RunService(mpsc::Sender<Request>),
    FinishService(Option<Service>, Result<()>, Option<String>),
    RememberProject(PathBuf, u64),
    Catalog(u64, Brew, CatalogUpdate),
    PhpCompatibility(Extension, Option<Compatibility>),
    QueueInstall(QueuedInstall),
    FinishInstall(Box<FinishedInstall>),
    Preference {
        preference: Preference,
        revision: u64,
    },
}

struct QueuedInstall {
    id: u64,
    action: Action,
    scope: InstallScope,
    sender: mpsc::Sender<Request>,
}

struct FinishedInstall {
    id: u64,
    action: Action,
    brew: Option<Brew>,
    snapshot: Snapshot,
    result: Result<()>,
    brew_services: Option<Result<Vec<Service>>>,
}

#[derive(Clone)]
pub struct Controller {
    state: Arc<Mutex<Snapshot>>,
    sender: mpsc::Sender<Request>,
}

impl Controller {
    pub fn new() -> Self {
        let mut snapshot = Snapshot {
            settings: load_settings().unwrap_or_default(),
            brew_path: Brew::find_path(),
            mise: Mise::detect(),
            ..Snapshot::default()
        };
        let saved = cache::read::<SavedInventory>(INVENTORY_FILE).unwrap_or_default();
        saved.restore(&mut snapshot);
        if let Some(path) = &snapshot.brew_path {
            Brew::restore_catalog_for_display(path, &mut snapshot.formulae);
        }
        let state = Arc::new(Mutex::new(snapshot));
        if let Ok(store) = SettingsStore::discover() {
            history::start(&state, store.history_file());
        }
        let (sender, receiver) = mpsc::channel();
        let worker_state = state.clone();
        let startup_sender = sender.clone();
        std::thread::spawn(move || run_worker(worker_state, receiver, startup_sender, saved));
        Self { state, sender }
    }

    pub fn snapshot(&self) -> Snapshot {
        self.state.lock().unwrap().clone()
    }

    pub fn flush_history(&self) {
        let recorder = self.state.lock().unwrap().history.clone();
        if let Some(recorder) = recorder {
            recorder.flush(&self.state);
        }
    }

    pub fn clear_finished_logs(&self, confirmed: &[u64]) {
        let mut state = self.state.lock().unwrap();
        state.output_tasks.retain(|task| task.status.active() || !confirmed.contains(&task.id));
        state.generation += 1;
        state.record_output();
    }

    pub fn menu_snapshot(&self) -> (u64, MenuSnapshot) {
        let state = self.state.lock().unwrap();
        (state.generation, state.menu_snapshot())
    }

    pub fn menu_snapshot_if_changed(&self, generation: u64) -> Option<(u64, MenuSnapshot)> {
        let state = self.state.lock().unwrap();
        (state.generation != generation).then(|| (state.generation, state.menu_snapshot()))
    }

    pub fn dismiss_update_notice(&self, version: &str) {
        let mut state = self.state.lock().unwrap();
        state.dismissed_update_version = Some(version.to_owned());
        state.generation += 1;
    }

    /// Called on the background executor. A successful launch lets the UI quit the old process.
    pub fn install_update(&self, version: &str) -> bool {
        let (release, address) = {
            let mut state = self.state.lock().unwrap();
            let Some(release) = state.update.offer().filter(|r| r.version == version).cloned() else {
                return false;
            };
            let Some(asset) = &release.dmg else { return false };
            state.update = UpdateStatus::InProgress(
                release.clone(), UpdatePhase::Downloading { received: 0, total: asset.size },
            );
            state.generation += 1;
            (release, state.settings.proxy.clone())
        };
        let report = |phase| self.state.lock().unwrap().set_update_phase(phase);
        let result = updates::prepare(&release, Some(&address), report).and_then(|prepared| {
            loop {
                let mut state = self.state.lock().unwrap();
                let pending = state.busy.is_some() || state.output_tasks.iter().any(|task| task.status.active())
                    || !state.pending_visibility.is_empty() || state.pending_theme.is_some()
                    || state.pending_parallel_installs.is_some();
                if !pending {
                    state.set_update_phase(UpdatePhase::Installing);
                    break;
                }
                state.set_update_phase(UpdatePhase::Waiting);
                drop(state);
                std::thread::sleep(Duration::from_millis(250));
            }
            prepared.install()
        });
        if let Err(error) = result {
            let mut state = self.state.lock().unwrap();
            state.update = UpdateStatus::InstallFailed(release, format!("{error:#}"));
            state.dismissed_update_version = None;
            state.generation += 1;
            return false;
        }
        true
    }

    pub fn snapshot_if_changed(&self, generation: u64) -> Option<Snapshot> {
        let state = self.state.lock().unwrap();
        (state.generation != generation).then(|| state.clone())
    }

    pub fn submit(&self, action: Action) {
        let mut state = self.state.lock().unwrap();
        if !state.action_available(&action) {
            return;
        }
        state.generation += 1;
        if state.closes_service_report(&action) {
            state.service_report = None;
            return;
        }
        if matches!(&action, Action::CheckUpdate) {
            state.dismissed_update_version = None;
            state.update = UpdateStatus::Checking;
            let address = state.settings.proxy.clone();
            let update_state = self.state.clone();
            if let Err(error) = std::thread::Builder::new().spawn(move || {
                let proxy = (!address.is_empty()).then_some(address.as_str());
                let result = updates::check(proxy);
                let mut snapshot = update_state.lock().unwrap();
                snapshot.update = result;
                snapshot.generation += 1;
            }) {
                state.update = UpdateStatus::Failed(format!("无法启动更新检查：{error}"));
            }
            return;
        }
        if let Action::ShowPaths(formula) = &action
            && state.toggle_cached_paths(formula)
        {
            state.notice = None;
            state.error = None;
            return;
        }
        if matches!(&action, Action::ReadCurrentJava) {
            let id = state.generation;
            state.current_java = CurrentJavaStatus::Checking(id);
            let worker_state = self.state.clone();
            if let Err(error) = std::thread::Builder::new().spawn(move || {
                let result = diagnostics::current_java().map_err(|error| format!("{error:#}"));
                let mut state = worker_state.lock().unwrap();
                state.finish_java_check(id, result);
                state.generation += 1;
            }) {
                state.finish_java_check(id, Err(format!("无法开始读取 Java：{error}")));
            }
            return;
        }
        if let Action::CheckTerminal(environment, directory) = &action {
            let (environment, directory) = (*environment, directory.clone());
            if state.busy.is_none() {
                state.notice = None;
                state.error = None;
            }
            state.terminal_report = None;
            let id = state.generation;
            let check_current_java = environment == Environment::Java && directory.is_none();
            if check_current_java {
                state.current_java = CurrentJavaStatus::Checking(id);
            }
            let mut title = format!("检查终端 · {}", environment.label());
            if let Some(project) = directory.as_deref().and_then(Path::file_name) {
                title.push_str(" · ");
                title.push_str(&project.to_string_lossy());
            }
            state.output_tasks.push_back(OutputTask::new(id, title, action, None, TaskStatus::Running));
            state.record_output();
            let mut defaults = Vec::new();
            if let Some(formula) = state.settings.defaults.get(environment.key()) {
                defaults.push(format!("Homebrew 终端默认  {formula}"));
            }
            for tool in state.mise_tools.iter().filter(|tool| tool.environment == environment && tool.active == Some(true)) {
                defaults.push(format!("Mise 全局  {} {}", tool.name, tool.version));
            }
            let worker_state = self.state.clone();
            let project = directory.clone();
            if let Err(error) = std::thread::Builder::new().spawn(move || {
                run_terminal_check(&worker_state, id, environment, directory, defaults);
            }) {
                if check_current_java {
                    state.finish_java_check(id, Err(format!("无法启动终端检测：{error}")));
                }
                fail_task(&mut state, id, format!("无法启动终端检测：{error}"));
            } else if let Some(directory) = project
                && self.sender.send(Request::RememberProject(directory, id)).is_err()
            {
                state.error = Some("后台操作已停止，无法保存最近检查的项目。".into());
            }
            return;
        }
        if let (Some(scope), Some(title)) = (action.install_scope(), action.log_title()) {
            if state.busy.is_none() {
                state.notice = None;
                state.error = None;
            }
            let id = state.generation;
            state.output_tasks.push_back(OutputTask::new(
                id, title, action.clone(), Some(scope), TaskStatus::Queued,
            ));
            state.record_output();
            let request = Request::QueueInstall(QueuedInstall {
                id,
                action,
                scope,
                sender: self.sender.clone(),
            });
            if self.sender.send(request).is_err() {
                fail_task(&mut state, id, "安装队列已停止，请重新打开应用。".into());
            }
            return;
        }
        state.notice = None;
        state.error = None;
        if matches!(&action, Action::Refresh) {
            state.terminal_report = None;
            state.current_java = CurrentJavaStatus::Idle;
        }
        let progress = action.progress();
        let request = match action {
            Action::Refresh => Request::Refresh(self.sender.clone()),
            Action::Service(formula, operation) => {
                let Some(service) = state.service(&formula).cloned() else {
                    return;
                };
                state.service_operation = Some((service, operation));
                Request::RunService(self.sender.clone())
            }
            action => Request::Action(action, self.sender.clone()),
        };
        state.busy = Some(progress);
        if self.sender.send(request).is_err() {
            state.busy = None;
            state.service_operation = None;
            state.error = Some("后台操作已停止，请重新打开应用。".into());
        }
    }

    pub fn acknowledge_failure(&self, id: u64, displayed_generation: u64) {
        let mut state = self.state.lock().unwrap();
        if let Some(task) = state.output_tasks.iter_mut().find(|task| task.id == id)
            && task.unread_failure.is_some_and(|generation| generation <= displayed_generation)
        {
            task.unread_failure = None;
            state.generation += 1;
        }
    }

    pub fn cancel_install(&self, id: u64) {
        let mut state = self.state.lock().unwrap();
        if let Some(task) = state.output_tasks.iter_mut()
            .find(|task| task.id == id && task.status == TaskStatus::Queued)
        {
            task.status = TaskStatus::Cancelled;
            task.append("已取消排队");
            prune_task_history(&mut state, id);
            state.generation += 1;
        }
    }

    pub fn retry_task(&self, id: u64) {
        let mut state = self.state.lock().unwrap();
        if state.update.phase() == Some(UpdatePhase::Installing) {
            return;
        }
        let Some(index) = state.output_tasks.iter().position(|task| task.id == id) else {
            return;
        };
        let task = &state.output_tasks[index];
        let Some(action) = task.action.clone() else { return };
        if task.status == TaskStatus::RefreshFailed {
            let Some(scope) = task.scope else {
                return;
            };
            if state.active_install(&action).is_some() {
                return;
            }
            let task = &mut state.output_tasks[index];
            task.status = TaskStatus::Queued;
            task.elapsed = None;
            task.unread_failure = None;
            task.append("已排队重新读取状态");
            state.record_output();
            state.generation += 1;
            let job = QueuedInstall { id, scope, action, sender: self.sender.clone() };
            if self.sender.send(Request::QueueInstall(job)).is_err() {
                fail_task(&mut state, id, "后台任务已停止，请重新打开应用。".into());
            }
        } else if task.status == TaskStatus::Failed && state.action_available(&action) {
            state.output_tasks[index].unread_failure = None;
            state.generation += 1;
            drop(state);
            self.submit(action);
        }
    }

    pub fn set_preference(&self, preference: Preference) {
        let mut state = self.state.lock().unwrap();
        if state.update.phase() == Some(UpdatePhase::Installing) {
            return;
        }
        if let Preference::ParallelInstalls(limit) = preference
            && (!(MIN_PARALLEL_INSTALLS..=MAX_PARALLEL_INSTALLS).contains(&limit)
                || state.parallel_installs() == limit)
        {
            return;
        }
        state.generation += 1;
        let revision = state.generation;
        if self
            .sender
            .send(Request::Preference {
                preference,
                revision,
            })
            .is_ok()
        {
            match preference {
                Preference::Visibility(environment, visible) => {
                    state
                        .pending_visibility
                        .insert(environment, (revision, visible));
                }
                Preference::Theme(theme) => state.pending_theme = Some((revision, theme)),
                Preference::ParallelInstalls(limit) => {
                    state.pending_parallel_installs = Some((revision, limit));
                }
            }
        } else {
            state.error = Some("后台操作已停止，请重新打开应用。".into());
        }
    }
}

fn run_terminal_check(
    state: &Mutex<Snapshot>,
    id: u64,
    environment: Environment,
    directory: Option<PathBuf>,
    mut defaults: Vec<String>,
) {
    let log = |line: &str| append_task_line(state, id, line);
    for line in &defaults {
        log(line);
    }
    let result = diagnostics::terminal(environment, directory.as_deref(), &log);
    let mut snapshot = state.lock().unwrap();
    if environment == Environment::Java && directory.is_none() {
        let java = result.as_ref().map(|report| report.java.clone())
            .map_err(|error| format!("{error:#}"));
        snapshot.finish_java_check(id, java);
    }
    match result {
        Ok(report) => {
            defaults.push(report.summary);
            snapshot.terminal_report = Some((environment, defaults.join("\n")));
            if let Some(task) = snapshot.output_tasks.iter_mut().find(|task| task.id == id) {
                task.finish(TaskStatus::Finished);
                task.append("终端检测完成");
            }
            prune_task_history(&mut snapshot, id);
            snapshot.generation += 1;
        }
        Err(error) => fail_task(&mut snapshot, id, format!("{error:#}")),
    }
}

fn run_worker(
    state: Arc<Mutex<Snapshot>>,
    receiver: mpsc::Receiver<Request>,
    startup_sender: mpsc::Sender<Request>,
    mut saved: SavedInventory,
) {
    let mut brew = None;
    let mut pending_catalog = startup_inventory(&state, &mut brew, startup_sender, &mut saved);
    request_npm_sources(&state);
    let mut queued = VecDeque::new();
    let mut poll: Option<std::thread::JoinHandle<()>> = None;
    loop {
        match receiver.recv_timeout(Duration::from_secs(15)) {
            Ok(Request::Refresh(sender)) => {
                pending_catalog = None;
                if let Err(error) = start_refresh(&state, brew.clone(), sender) {
                    let mut snapshot = state.lock().unwrap();
                    snapshot.busy = None;
                    snapshot.error = Some(format!("{error:#}"));
                    snapshot.generation += 1;
                }
            }
            Ok(Request::FinishRefresh { sender, started, source, login, result }) => {
                let mut snapshot = state.lock().unwrap();
                if snapshot.brew_inventory_revision <= started {
                    brew = source;
                }
                snapshot.app_login = login;
                snapshot.busy = None;
                if let Err(error) = result {
                    snapshot.error.get_or_insert_with(|| format!("{error:#}"));
                }
                snapshot.generation += 1;
                let address = snapshot.settings.proxy.clone();
                saved.update(&snapshot);
                drop(snapshot);
                saved.save();
                request_npm_sources(&state);
                pending_catalog = brew.as_ref().and_then(|source| {
                    request_catalog(sender, source.clone(), address, started, true)
                });
            }
            Ok(Request::Action(action, sender)) => {
                let mut snapshot = state.lock().unwrap().clone();
                let refresh_catalog = matches!(
                    &action, Action::SetProxy(_) | Action::SaveBrewPreferences(_)
                );
                let save_inventory = matches!(&action, Action::SetMiseGlobal(..));
                let diagnosing = matches!(&action, Action::DiagnoseService(_));
                let inspect_php = matches!(&action, Action::InspectRuntime(RuntimeTarget::Php(_))
                    | Action::PhpExtension(_, _, _, ExtensionOperation::Uninstall));
                let java_changed = matches!(&action, Action::SetMiseGlobal(Environment::Java, ..));
                let tools_task = match &action {
                    Action::InstallCommandLineTools(id) => Some(*id),
                    _ => None,
                };
                let result = execute(action, &mut brew, &mut snapshot, &|_| {});
                if inspect_php && result.is_ok() {
                    request_php_compatibility(&mut snapshot, &sender);
                }
                if refresh_catalog && result.is_ok() {
                    pending_catalog = brew.as_ref().and_then(|source| {
                        request_catalog(sender, source.clone(), snapshot.settings.proxy.clone(), snapshot.generation, true)
                    });
                }
                if save_inventory {
                    saved.update(&snapshot);
                }
                let tools_task = tools_task.filter(|_| result.is_ok());
                if let Err(error) = &result {
                    snapshot.error = Some(format!("{error:#}"));
                }
                snapshot.busy = None;
                let mut live = state.lock().unwrap();
                snapshot.generation = live.generation + 1;
                snapshot.pending_visibility = std::mem::take(&mut live.pending_visibility);
                snapshot.pending_theme = live.pending_theme;
                snapshot.pending_parallel_installs = live.pending_parallel_installs;
                snapshot.output_tasks = std::mem::take(&mut live.output_tasks);
                snapshot.terminal_report = live.terminal_report.clone();
                // A report can be collapsed while another foreground command runs.
                if !diagnosing && live.service_report.is_none() {
                    snapshot.service_report = None;
                }
                snapshot.npm_developer_tools = std::mem::take(&mut live.npm_developer_tools);
                snapshot.npm_scan_running = live.npm_scan_running;
                snapshot.current_java = if java_changed && result.is_ok() {
                    CurrentJavaStatus::Idle
                } else {
                    live.current_java.clone()
                };
                snapshot.update = live.update.clone();
                snapshot.dismissed_update_version = live.dismissed_update_version.clone();
                if let Some(id) = tools_task
                    && let Some(task) = snapshot.output_tasks.iter_mut().find(|task| task.id == id)
                {
                    task.command_line_tools_required = false;
                }
                *live = snapshot;
                drop(live);
                if save_inventory {
                    saved.save();
                    request_npm_sources(&state);
                }
            }
            Ok(Request::RunService(sender)) => {
                let mut snapshot = state.lock().unwrap().clone();
                let Some((service, operation)) = snapshot.service_operation.take() else {
                    continue;
                };
                let service_brew = brew.clone();
                let started = std::thread::Builder::new().spawn(move || {
                    let mut notice = None;
                    let (service, result) = operate_service(&service, operation, service_brew.as_ref(), &snapshot, &mut notice)
                        .unwrap_or_else(|error| (None, Err(error)));
                    let _ = sender.send(Request::FinishService(service, result, notice));
                });
                if let Err(error) = started {
                    state.lock().unwrap().finish_service_operation(Err(anyhow::anyhow!(
                        "无法启动服务操作：{error}"
                    )));
                }
            }
            Ok(Request::FinishService(service, result, notice)) => {
                let mut snapshot = state.lock().unwrap();
                if let Some(service) = service {
                    if let Some(current) = snapshot.services.iter_mut().find(|current| {
                        current.backend == service.backend && current.formula == service.formula
                    }) {
                        *current = service;
                    } else {
                        snapshot.services.push(service);
                    }
                }
                let succeeded = result.is_ok();
                snapshot.finish_service_operation(result);
                if succeeded && let (Some(message), Some(detail)) = (&mut snapshot.notice, notice) {
                    message.push('。');
                    message.push_str(&detail);
                }
            }
            Ok(Request::Catalog(revision, source, update)) => {
                if pending_catalog != Some(revision) {
                    continue;
                }
                pending_catalog = None;
                if let Some(current) = brew.as_ref().filter(|brew| brew.same_installation(&source))
                {
                    let mut formulae = state.lock().unwrap().formulae.clone();
                    let warning = current.apply_catalog(update, &mut formulae);
                    let mut snapshot = state.lock().unwrap();
                    snapshot.formulae = formulae;
                    if snapshot.error.is_none() && snapshot.busy.is_none() {
                        snapshot.error = warning;
                    }
                    snapshot.generation += 1;
                }
            }
            Ok(Request::PhpCompatibility(extension, result)) => {
                let mut snapshot = state.lock().unwrap();
                snapshot.php_compatibility.insert(extension, match result {
                    Some(info) => PhpCompatibility::Available(info),
                    None => PhpCompatibility::Unavailable,
                });
                snapshot.generation += 1;
            }
            Ok(Request::QueueInstall(job)) => queued.push_back(job),
            Ok(Request::RememberProject(directory, id)) => {
                match SettingsStore::discover().and_then(|store| store.remember_project(directory)) {
                    Ok(settings) => {
                        let mut snapshot = state.lock().unwrap();
                        snapshot.settings = settings;
                        snapshot.generation += 1;
                    }
                    Err(error) => append_task_line(&state, id, &format!("无法保存最近检查的项目：{error:#}")),
                }
            }
            Ok(Request::FinishInstall(job)) => {
                let npm_changed = matches!(job.action, Action::NpmChange(..));
                let inventory_changed = finish_install(&state, &mut brew, *job);
                if inventory_changed {
                    saved.update(&state.lock().unwrap());
                    saved.save();
                }
                if npm_changed || inventory_changed {
                    request_npm_sources(&state);
                }
            }
            Ok(Request::Preference {
                preference,
                revision,
            }) => {
                let result = SettingsStore::discover().and_then(|store| match preference {
                    Preference::Visibility(environment, visible) => {
                        store.set_environment_visible(environment, visible)
                    }
                    Preference::Theme(theme) => store.set_theme(theme),
                    Preference::ParallelInstalls(limit) => store.set_parallel_installs(limit),
                });
                let mut state = state.lock().unwrap();
                if let Ok(settings) = result.as_ref() {
                    state.settings = settings.clone();
                }
                let completed = match preference {
                    Preference::Visibility(environment, _)
                        if state
                            .pending_visibility
                            .get(&environment)
                            .is_some_and(|pending| pending.0 == revision) =>
                    {
                        state.pending_visibility.remove(&environment);
                        true
                    }
                    Preference::Theme(_)
                        if state
                            .pending_theme
                            .is_some_and(|pending| pending.0 == revision) =>
                    {
                        state.pending_theme = None;
                        true
                    }
                    Preference::ParallelInstalls(_)
                        if state.pending_parallel_installs.is_some_and(|pending| pending.0 == revision) =>
                    {
                        state.pending_parallel_installs = None;
                        true
                    }
                    _ => false,
                };
                if completed {
                    if let Err(error) = result {
                        let setting = match preference {
                            Preference::Visibility(..) => "侧栏设置",
                            Preference::Theme(_) => "主题设置",
                            Preference::ParallelInstalls(_) => "同时安装数量",
                        };
                        state.error = Some(format!("无法保存{setting}：{error:#}"));
                    }
                    state.generation += 1;
                }
            }
            Err(mpsc::RecvTimeoutError::Timeout) => {
                if poll.as_ref().is_none_or(std::thread::JoinHandle::is_finished) {
                    poll = poll_services(&state, brew.clone());
                }
            }
            Err(mpsc::RecvTimeoutError::Disconnected) => break,
        }
        start_installs(&state, &brew, &mut queued, &mut pending_catalog);
    }
}

fn poll_services(state: &Arc<Mutex<Snapshot>>, brew: Option<Brew>) -> Option<std::thread::JoinHandle<()>> {
    let (generation, tools) = {
        let snapshot = state.lock().unwrap();
        if snapshot.busy.is_some() {
            return None;
        }
        (snapshot.generation, snapshot.mise_tools.clone())
    };
    let state = state.clone();
    std::thread::Builder::new().spawn(move || {
        let login = login::status();
        let services = brew.and_then(|brew| brew.services().ok());
        let elastic = elasticsearch_services(&tools);
        let mut snapshot = state.lock().unwrap();
        // Never publish an idle poll over a more recent user action or inventory.
        if snapshot.generation != generation {
            return;
        }
        let mut changed = replace_services(&mut snapshot, elastic, ServiceBackend::MiseLaunchd);
        if let Some(services) = services {
            changed |= replace_services(&mut snapshot, services, ServiceBackend::Homebrew);
        }
        if changed || snapshot.app_login != login {
            snapshot.app_login = login;
            snapshot.generation += 1;
        }
    }).ok()
}

fn startup_inventory(
    state: &Arc<Mutex<Snapshot>>,
    brew: &mut Option<Brew>,
    sender: mpsc::Sender<Request>,
    saved: &mut SavedInventory,
) -> Option<u64> {
    let mut detected = state.lock().unwrap().clone();
    let result = scan_local(state, brew, &mut detected);
    let address = detected.settings.proxy.clone();
    {
        let mut snapshot = state.lock().unwrap();
        saved.update(&snapshot);
        snapshot.managers_checked = true;
        snapshot.app_login = detected.app_login;
        if snapshot.busy.is_none() && snapshot.error.is_none() {
            snapshot.error = result.err().map(|error| format!("{error:#}"));
        }
        snapshot.generation += 1;
    }
    saved.save();
    let source = brew.as_ref().filter(|brew| brew.catalog_needs_refresh())?;
    request_catalog(sender, source.clone(), address, 0, false)
}

// Only the latest request may publish, including after proxy or mirror changes.
fn request_catalog(
    sender: mpsc::Sender<Request>,
    source: Brew,
    address: String,
    revision: u64,
    force: bool,
) -> Option<u64> {
    std::thread::Builder::new().spawn(move || {
        let proxy = (!address.is_empty()).then_some(address.as_str());
        let update = source.fetch_catalog(proxy, force);
        let _ = sender.send(Request::Catalog(revision, source, update));
    }).ok().map(|_| revision)
}

// Coalesce refreshes during installations. A slow prefix query must not replace
// newer results or hold up the foreground worker.
fn request_npm_sources(state: &Arc<Mutex<Snapshot>>) {
    let mut snapshot = state.lock().unwrap();
    snapshot.npm_scan_revision += 1;
    if snapshot.npm_scan_running {
        return;
    }
    let worker = state.clone();
    snapshot.npm_scan_running = std::thread::Builder::new().spawn(move || loop {
        let (revision, mise, tools, formulae) = {
            let state = worker.lock().unwrap();
            let tools: Vec<_> = state.mise_tools.iter()
                .filter(|tool| tool.environment == Environment::Node).cloned().collect();
            let formulae: Vec<_> = state.formulae.iter()
                .filter(|formula| formula.environment == Environment::Node && !formula.installed_versions.is_empty())
                .cloned().collect();
            (state.npm_scan_revision, state.mise.clone(), tools, formulae)
        };
        let sources = tool_sources::detect(mise.as_ref(), &tools, &formulae);
        let mut state = worker.lock().unwrap();
        if state.npm_scan_revision == revision {
            state.npm_developer_tools = sources;
            state.npm_scan_running = false;
            state.generation += 1;
            break;
        }
    }).is_ok();
}

// Packagist data describes all PHP versions. Reuse in-flight queries when the
// user switches formulae, and publish each result without delaying local inspection.
fn request_php_compatibility(snapshot: &mut Snapshot, sender: &mpsc::Sender<Request>) {
    let Some((_, RuntimeDetails::Php(entries))) = &snapshot.runtime_details else { return };
    let pending: Vec<_> = entries.iter().filter_map(|entry| {
        let extension = entry.extension;
        if entry.management_warning.is_some()
            || !matches!(entry.state, php_extensions::ExtensionState::Missing | php_extensions::ExtensionState::Broken)
            || matches!(snapshot.php_compatibility.get(&extension), Some(PhpCompatibility::Checking))
        {
            return None;
        }
        Some((extension, extension.package()?))
    }).collect();
    for group in pending.chunks(pending.len().div_ceil(3).max(1)) {
        let sender = sender.clone();
        let address = snapshot.settings.proxy.clone();
        let packages = group.to_vec();
        let started = std::thread::Builder::new().spawn(move || {
            let proxy = (!address.is_empty()).then_some(address.as_str());
            for (extension, package) in packages {
                let result = php_compatibility::fetch(package, proxy);
                if sender.send(Request::PhpCompatibility(extension, result)).is_err() {
                    break;
                }
            }
        });
        for &(extension, _) in group {
            snapshot.php_compatibility.insert(extension, if started.is_ok() {
                PhpCompatibility::Checking
            } else {
                PhpCompatibility::Unavailable
            });
        }
    }
}

fn runnable_install(
    queued: &VecDeque<QueuedInstall>,
    snapshot: &Snapshot,
) -> Option<usize> {
    let running: Vec<_> = snapshot.running_installs().collect();
    queued.iter().position(|job| snapshot.install_wait(&job.action, job.scope, &running).is_none())
}

fn start_installs(
    state: &Arc<Mutex<Snapshot>>,
    brew: &Option<Brew>,
    queued: &mut VecDeque<QueuedInstall>,
    pending_catalog: &mut Option<u64>,
) {
    while !queued.is_empty() {
        let mut current = state.lock().unwrap();
        let Some(index) = runnable_install(queued, &current) else {
            return;
        };
        let Some(QueuedInstall { id, action, sender, .. }) = queued.remove(index) else {
            return;
        };
        let Some(task) = current.output_tasks.iter_mut()
            .find(|task| task.id == id && task.status == TaskStatus::Queued) else {
            continue;
        };
        task.status = TaskStatus::Running;
        task.started = Some(Instant::now());
        let refresh = task.refresh.clone();
        current.record_output();
        if matches!(&action, Action::UpdateHomebrew) {
            *pending_catalog = None;
        }
        current.generation += 1;
        let mut snapshot = current.clone();
        drop(current);
        snapshot.output_tasks.clear();
        snapshot.notice = None;
        snapshot.error = None;

        let mut brew = brew.clone();
        let worker_state = state.clone();
        let worker = std::thread::Builder::new().spawn(move || {
            let log = |line: &str| append_task_line(&worker_state, id, line);
            let result = match refresh {
                Some(query) => {
                    let result = query.run(&mut brew, &mut snapshot);
                    if result.is_ok() {
                        snapshot.notice = Some("已重新读取状态".into());
                    }
                    result
                }
                None => execute(action.clone(), &mut brew, &mut snapshot, &log),
            };
            let brew_services = brew.as_ref()
                .filter(|_| brew_inventory_changed(&action, &result, snapshot.notice.is_some()))
                .map(|brew| {
                    // Compare with the start of this read, not a possibly long installation.
                    snapshot.generation = worker_state.lock().unwrap().generation;
                    read_brew_services(brew)
                });
            let _ = sender.send(Request::FinishInstall(Box::new(FinishedInstall {
                id, action, brew, snapshot, result, brew_services,
            })));
        });
        if let Err(error) = worker {
            fail_task(&mut state.lock().unwrap(), id, format!("无法启动安装任务：{error}"));
        }
    }
}

fn brew_inventory_changed(action: &Action, result: &Result<()>, has_notice: bool) -> bool {
    match action {
        Action::OpenHomebrewInstaller | Action::UpdateHomebrew | Action::Install(_)
        | Action::InstallDeveloperTool(_) | Action::OpenTerminalInstall(TerminalInstall::Formula(_)
            | TerminalInstall::DeveloperTool(_)) => result.is_ok(),
        Action::ChangeBrew(..) | Action::OpenTerminalInstall(TerminalInstall::PackageChange(..)) => {
            result.is_ok() || (!result.as_ref().is_err_and(|error| error.is::<RefreshQuery>()) && has_notice)
        }
        _ => false,
    }
}

fn finish_install(state: &Mutex<Snapshot>, brew: &mut Option<Brew>, job: FinishedInstall) -> bool {
    let FinishedInstall { id, action, brew: job_brew, mut snapshot, result, brew_services } = job;
    let failed_query = result.as_ref().err().and_then(|error| error.downcast_ref::<RefreshQuery>());
    let refresh_failed = failed_query.is_some();
    let brew_inventory_changed = brew_services.is_some();
    let brew_services = brew_services.and_then(|services| match services {
        Ok(services) => Some(services),
        Err(error) => {
            snapshot.error.get_or_insert_with(|| format!("{error:#}"));
            None
        }
    });
    let mut current = state.lock().unwrap();
    let state = &mut *current;
    if result.is_ok() || refresh_failed {
        let java_changed = match &action {
            Action::InstallMise(Environment::Java, _) | Action::UninstallMise(Environment::Java, ..) => true,
            Action::Install(formula) | Action::ChangeBrew(formula, _)
            | Action::OpenTerminalInstall(TerminalInstall::Formula(formula)
                | TerminalInstall::PackageChange(formula, _)) => {
                Environment::from_formula(formula) == Some(Environment::Java)
            }
            _ => false,
        };
        if java_changed {
            state.current_java = CurrentJavaStatus::Idle;
        }
    }
    if let (Err(error), Some(query)) = (&result, failed_query) {
        let reason = format!("{error:#}");
        match query {
            RefreshQuery::BrewInventory | RefreshQuery::BrewSetup | RefreshQuery::BrewUpdate => {
                state.brew_inventory_error = Some(reason);
            }
            RefreshQuery::MiseInventory => {
                if let Action::InstallMise(environment, _) | Action::UninstallMise(environment, ..) = &action {
                    state.mise_inventory_errors.insert(*environment, reason);
                }
            }
            RefreshQuery::MiseSetup => {
                state.mark_mise_inventory_stale(reason);
            }
            RefreshQuery::Runtime(_) => {}
        }
    }
    let mut inventory_changed = false;
    match &action {
        Action::OpenHomebrewInstaller | Action::UpdateHomebrew | Action::Install(_) | Action::ChangeBrew(..) | Action::InstallDeveloperTool(_)
        | Action::OpenTerminalInstall(_) if result.is_ok() || snapshot.notice.is_some() => {
            if matches!(&action, Action::OpenHomebrewInstaller) && job_brew.is_some() {
                *brew = job_brew;
                state.brew_path = snapshot.brew_path.clone();
                state.brew_detection_failed = snapshot.brew_detection_failed;
                state.brew_details = snapshot.brew_details.clone();
            } else if matches!(&action, Action::UpdateHomebrew) && job_brew.is_some() {
                state.brew_details = snapshot.brew_details.clone();
            }
            if let Action::Install(formula)
                | Action::OpenTerminalInstall(TerminalInstall::Formula(formula)) = &action
            {
                state.invalidate_paths(formula);
            }
            if let Action::ChangeBrew(formula, _)
                | Action::OpenTerminalInstall(TerminalInstall::PackageChange(formula, _)) = &action
            {
                state.invalidate_paths(formula);
                if state.runtime_details.as_ref().is_some_and(|(target, _)| match target {
                    RuntimeTarget::Php(name)
                    | RuntimeTarget::Npm(ToolRuntime::Brew(name))
                    | RuntimeTarget::Rust(ToolRuntime::Brew(name)) => name == formula,
                    _ => false,
                }) {
                    state.runtime_details = None;
                }
            }
            inventory_changed = brew_inventory_changed;
            if inventory_changed {
                let mut formulae = snapshot.formulae.clone();
                if let Some(brew) = brew.as_ref() {
                    brew.use_cached_catalog(&mut formulae);
                }
                state.replace_brew_formulae(formulae);
                state.developer_tools = snapshot.developer_tools.clone();
                if let Some(services) = brew_services {
                    merge_install_services(state, services, snapshot.generation);
                }
                state.brew_inventory_error = None;
            }
        }
        Action::InstallMiseManager if result.is_ok() || snapshot.notice.is_some() => {
            if let Some(mise) = &snapshot.mise {
                state.mise = Some(mise.clone());
                state.mise_version = snapshot.mise_version.clone();
                state.mise_configs = None;
            }
            inventory_changed = result.is_ok();
            if inventory_changed {
                state.mise_tools = snapshot.mise_tools.clone();
                state.mise_developer_tools = snapshot.mise_developer_tools.clone();
                replace_services(state, snapshot.services.iter().filter(|service| {
                    service.backend == ServiceBackend::MiseLaunchd
                }).cloned().collect(), ServiceBackend::MiseLaunchd);
                state.mise_inventory_errors.clear();
            }
        }
        Action::InstallMise(environment, _) | Action::UninstallMise(environment, ..)
            if result.is_ok() =>
        {
            state.mise_inventory_errors.remove(environment);
            state.mise_developer_tools = snapshot.mise_developer_tools.clone();
            state.mise_tools.retain(|tool| tool.environment != *environment);
            state.mise_tools.extend(snapshot.mise_tools.iter().filter(|tool| {
                tool.environment == *environment
            }).cloned());
            if let Action::UninstallMise(_, name, version) = &action
                && state.runtime_details.as_ref().is_some_and(|(target, _)| match target {
                    RuntimeTarget::Npm(ToolRuntime::Mise { name: current, version: selected })
                    | RuntimeTarget::Rust(ToolRuntime::Mise { name: current, version: selected }) => {
                        current == name && selected == version
                    }
                    _ => false,
                })
            {
                state.runtime_details = None;
            }
            let belongs = |service: &Service| {
                service.backend == ServiceBackend::MiseLaunchd && service.environment == *environment
            };
            let old_names: Vec<_> = state.services.iter().filter(|s| belongs(s))
                .map(|service| service.formula.clone()).collect();
            for name in old_names {
                state.invalidate_paths(&name);
            }
            let services = snapshot.services.iter().filter(|s| belongs(s)).cloned().collect();
            replace_services_matching(state, services, belongs);
            inventory_changed = true;
        }
        Action::PhpExtension(formula, ..) if !refresh_failed => merge_runtime_details(
            state, &snapshot, RuntimeTarget::Php(formula.clone()),
        ),
        Action::NpmChange(target, ..) if !refresh_failed => merge_runtime_details(
            state, &snapshot, RuntimeTarget::Npm(target.clone()),
        ),
        Action::InstallRustComponent(target, _) if !refresh_failed => merge_runtime_details(
            state, &snapshot, RuntimeTarget::Rust(target.clone()),
        ),
        _ => (),
    }

    let failed_inventory = failed_query.is_some_and(|query| !matches!(query, RefreshQuery::Runtime(_)));
    if inventory_changed || failed_inventory {
        match action.install_scope() {
            Some(InstallScope::Brew) => state.brew_inventory_revision = state.generation + 1,
            Some(InstallScope::MiseSetup | InstallScope::Mise(_)) => {
                state.mise_inventory_revision = state.generation + 1;
            }
            _ => (),
        }
    }
    if let Some(task) = state.output_tasks.iter_mut().find(|task| task.id == id) {
        match result {
            Ok(()) => {
                task.finish(TaskStatus::Finished);
                task.append(snapshot.notice.as_deref().unwrap_or("已完成"));
                if let Some(warning) = snapshot.error {
                    for line in warning.lines() {
                        task.append(line);
                    }
                }
            }
            Err(error) => {
                if let Some(query) = error.downcast_ref::<RefreshQuery>() {
                    task.refresh = Some(query.clone());
                    if let Some(notice) = &snapshot.notice {
                        task.append(notice);
                    }
                } else if error.is::<crate::command::NeedsTerminal>() {
                    task.terminal_install = match &action {
                        Action::Install(formula) => Some(TerminalInstall::Formula(formula.clone())),
                        Action::InstallDeveloperTool(tool) => Some(TerminalInstall::DeveloperTool(*tool)),
                        Action::ChangeBrew(formula, change) => {
                            Some(TerminalInstall::PackageChange(formula.clone(), *change))
                        }
                        _ => None,
                    };
                }
                task.command_line_tools_required = error.is::<php_extensions::CommandLineToolsRequired>();
                task_failed(task, format!("{error:#}"), state.generation + 1);
            }
        }
    }
    prune_task_history(state, id);
    state.generation += 1;
    inventory_changed
}

fn merge_runtime_details(state: &mut Snapshot, source: &Snapshot, target: RuntimeTarget) {
    if state.runtime_details.as_ref().is_some_and(|(current, _)| *current == target) {
        state.runtime_details = source.runtime_details.clone();
    }
}

fn append_task_line(state: &Mutex<Snapshot>, id: u64, line: &str) {
    let mut state = state.lock().unwrap();
    if let Some(task) = state.output_tasks.iter_mut().find(|task| task.id == id) {
        task.append(line);
        state.record_output();
        state.generation += 1;
    }
}

fn fail_task(state: &mut Snapshot, id: u64, error: String) {
    if let Some(task) = state.output_tasks.iter_mut().find(|task| task.id == id) {
        task_failed(task, error, state.generation + 1);
    }
    prune_task_history(state, id);
    state.generation += 1;
}

fn task_failed(task: &mut OutputTask, error: String, generation: u64) {
    task.unread_failure = Some(generation);
    task.finish(if task.refresh.is_some() {
        TaskStatus::RefreshFailed
    } else {
        TaskStatus::Failed
    });
    for line in error.lines() {
        task.append(line);
    }
}

fn prune_task_history(state: &mut Snapshot, latest: u64) {
    let completed = state.output_tasks.iter().filter(|task| !task.status.active()).count();
    if completed > history::KEEP_FINISHED
        && let Some(index) = state.output_tasks.iter().position(|task| {
            task.id != latest && !task.status.active()
        })
    {
        state.output_tasks.remove(index);
    }
    state.record_output();
}

fn merge_install_services(state: &mut Snapshot, mut services: Vec<Service>, started: u64) {
    for current in state.services.iter().filter(|s| s.backend == ServiceBackend::Homebrew) {
        let pending = state.service_operation.as_ref().is_some_and(|(target, _)| {
            target.backend == current.backend && target.formula == current.formula
        });
        let newer = state.brew_service_revisions.get(&current.formula).is_some_and(|rev| *rev > started);
        if !pending && !newer {
            continue;
        }
        if let Some(entry) = services.iter_mut().find(|s| s.formula == current.formula) {
            *entry = current.clone();
        } else {
            services.push(current.clone());
        }
    }
    replace_services(state, services, ServiceBackend::Homebrew);
}

fn replace_services(snapshot: &mut Snapshot, services: Vec<Service>, backend: ServiceBackend) -> bool {
    replace_services_matching(snapshot, services, |service| service.backend == backend)
}

fn replace_services_matching(
    snapshot: &mut Snapshot,
    services: Vec<Service>,
    belongs_to_group: impl Fn(&Service) -> bool,
) -> bool {
    if services.iter().eq(snapshot.services.iter().filter(|service| belongs_to_group(service))) {
        return false;
    }
    let changed_paths: Vec<_> = snapshot.services.iter().filter(|service| {
        belongs_to_group(service) && !services.iter().any(|current| {
            current.formula == service.formula && current.loaded == service.loaded
                && current.manageable == service.manageable
        })
    }).map(|service| service.formula.clone()).collect();
    for formula in changed_paths {
        snapshot.invalidate_paths(&formula);
    }
    snapshot
        .services
        .retain(|service| !belongs_to_group(service));
    snapshot.services.extend(services);
    true
}

fn execute(
    action: Action,
    brew: &mut Option<Brew>,
    snapshot: &mut Snapshot,
    log: &(dyn Fn(&str) + Sync),
) -> Result<()> {
    match action {
        Action::Refresh => unreachable!("refresh publishes each manager as it finishes"),
        Action::OpenHomebrewInstaller => {
            if Brew::detect()?.is_none() {
                setup::install_homebrew_in_terminal(proxy(&snapshot.settings), log)?;
            }
            snapshot.notice = Some("Homebrew 安装步骤已完成".into());
            RefreshQuery::BrewSetup.run(brew, snapshot)?;
        }
        Action::UpdateHomebrew => {
            brew.as_ref().context("请先检测 Homebrew")?.update(proxy(&snapshot.settings), log)?;
            snapshot.notice = Some("Homebrew 更新完成".into());
            RefreshQuery::BrewUpdate.run(brew, snapshot)?;
        }
        Action::OpenBrewConfig => {
            let brew = brew.as_ref().context("请先检测 Homebrew")?;
            config::open_or_create(&brew_preferences::config_path(brew.prefix())?)?;
        }
        Action::SaveBrewPreferences(preferences) => {
            let brew = brew.as_ref().context("请先检测 Homebrew")?;
            let path = brew_preferences::config_path(brew.prefix())?;
            let preferences = preferences.save(&path)?;
            let details = snapshot.brew_details.get_or_insert_with(|| BrewDetails::read(brew));
            details.config = Ok(BrewConfig {
                path,
                preferences: Ok(preferences),
            });
            snapshot.notice = Some("已保存 Homebrew 配置".into());
        }
        Action::OpenTerminalInstall(install) => {
            let brew = brew.as_ref().context("请先检测 Homebrew")?;
            match install {
                TerminalInstall::PackageChange(formula, change) => {
                    change_brew_package(brew, snapshot, &formula, change, true, log)?;
                }
                install => {
                    let (formula, developer_tool) = match &install {
                        TerminalInstall::Formula(formula) => (formula.as_str(), false),
                        TerminalInstall::DeveloperTool(tool) => (tool.formula(), true),
                        TerminalInstall::PackageChange(..) => unreachable!(),
                    };
                    brew.install_in_terminal(formula, proxy(&snapshot.settings), developer_tool, log)?;
                    snapshot.notice = Some(format!("已在终端安装 {formula}"));
                    refresh_brew_inventory(brew, snapshot).context(RefreshQuery::BrewInventory)?;
                }
            }
        }
        Action::InstallCommandLineTools(_) => {
            let mut command = Command::new("/usr/bin/xcode-select");
            command.arg("--install");
            crate::command::output(command, "打开 Xcode 命令行工具安装", None)?;
            snapshot.notice = Some("请在 macOS 提示中完成安装，再重试 PHP 扩展安装。".into());
        }
        Action::InstallMiseManager => {
            if Mise::detect().is_none() {
                setup::install_mise(proxy(&snapshot.settings), log)?;
            }
            snapshot.notice = Some("Mise 安装步骤已完成".into());
            RefreshQuery::MiseSetup.run(brew, snapshot)?;
        }
        Action::OpenMiseGlobalConfig => {
            let mise = snapshot.mise.as_ref().context("请先检测 Mise")?;
            config::open_or_create(&mise.global_config_path())?;
        }
        Action::ToggleMiseConfigs => {
            let mise = snapshot.mise.as_ref().context("请先检测 Mise")?;
            if snapshot.mise_configs.take().is_none() {
                snapshot.mise_configs = Some(mise.loaded_configs()?);
            }
        }
        Action::OpenMiseConfig(path) => {
            ensure!(
                snapshot.mise_configs.as_ref().is_some_and(|paths| paths.contains(&path)),
                "请重新读取 Mise 配置列表"
            );
            config::open(&path)?;
        }
        Action::Install(formula) => {
            let brew = brew.as_ref().context("请先刷新以检测 Homebrew")?;
            ensure!(
                snapshot
                    .formulae
                    .iter()
                    .any(|entry| entry.name == formula && entry.installable),
                "该公式目前不可安装，请刷新版本列表"
            );
            brew.install(&formula, proxy(&snapshot.settings), log)?;
            snapshot.notice = Some(format!("已安装 {formula}"));
            refresh_brew_inventory(brew, snapshot).context(RefreshQuery::BrewInventory)?;
        }
        Action::InstallMise(environment, version) => {
            let mise = snapshot.mise.as_ref().context("请先刷新以检测 Mise")?;
            mise.install(environment, &version, proxy(&snapshot.settings), log)?;
            snapshot.notice = Some(format!("Mise 已安装 {} {version}", environment.label()));
            refresh_mise(snapshot).context(RefreshQuery::MiseInventory)?;
        }
        Action::ChangeBrew(formula, change) => {
            let brew = brew.as_ref().context("请先刷新以检测 Homebrew")?;
            change_brew_package(brew, snapshot, &formula, change, false, log)?;
        }
        Action::UninstallMise(environment, name, version) => {
            if environment == Environment::Elasticsearch {
                let tools = snapshot.mise_tools_for_operation(environment)?;
                let service = elasticsearch_instance(&tools, &format!("elasticsearch@{version}"))?
                    .service(&launch_domain()?);
                ensure!(
                    service.can_uninstall(),
                    "请确认 Elasticsearch 已停止并关闭登录启动后再卸载"
                );
            }
            let mise = snapshot.mise.as_ref().context("请先刷新以检测 Mise")?;
            mise.uninstall(environment, &name, &version, log)?;
            snapshot.notice = Some(format!("Mise 已卸载 {name} {version}"));
            refresh_mise(snapshot).context(RefreshQuery::MiseInventory)?;
        }
        Action::CheckTerminal(..) | Action::ReadCurrentJava => (),
        Action::DiagnoseService(formula) => {
            snapshot.service_report = None;
            let service = snapshot.service(&formula).context("未找到该服务，请刷新")?;
            let (paths, root, plist) = match service.backend {
                ServiceBackend::MiseLaunchd => {
                    let instance = elasticsearch_instance(&snapshot.mise_tools, &formula)?;
                    (instance.paths(), Some(instance.root().to_owned()), None)
                }
                ServiceBackend::Homebrew => {
                    let brew = brew.as_ref().context("请先刷新以检测 Homebrew")?;
                    let paths = brew_service_paths(brew, snapshot, &formula)?;
                    if snapshot.settings.managed_services.contains(&formula) {
                        (paths, Some(selected_instance(brew, snapshot, &formula)?.root().to_owned()), None)
                    } else {
                        (paths, None, brew.service_plist(&formula).ok())
                    }
                }
            };
            let report = diagnostics::service(service.environment, &paths, root.as_deref(), plist.as_deref())?;
            snapshot.service_report = Some((formula, report));
        }
        Action::CheckUpdate => (),
        Action::CreateSite { nginx, php, root, port } => {
            ensure!(
                Environment::from_formula(&nginx) == Some(Environment::Nginx)
                    && Environment::from_formula(&php) == Some(Environment::Php),
                "请选择已安装的 Nginx 和 PHP-FPM"
            );
            let brew = brew.as_ref().context("请先刷新以检测 Homebrew")?;
            let nginx_paths = brew_service_paths(brew, snapshot, &nginx)?;
            let php_paths = brew_service_paths(brew, snapshot, &php)?;
            let nginx_config = nginx_paths.config.as_deref().context("找不到 Nginx 主配置")?;
            let php_config = php_paths.config.as_deref().context("找不到 PHP-FPM 配置")?;
            let nginx_prefix = snapshot.settings.managed_services.contains(&nginx)
                .then(|| managed_instance(&nginx))
                .transpose()?;
            let site = sites::create(
                &nginx_paths.executable, nginx_config, nginx_prefix.as_ref().map(Instance::root),
                php_config, &root, port,
            )?;
            snapshot.notice = Some(format!("已生成 {} 的站点配置", site.url));
            snapshot.site = Some(site);
        }
        Action::OpenSite => {
            let site = snapshot.site.as_ref().context("请先生成站点配置")?;
            config::open(&site.config)?;
        }
        Action::InspectRuntime(target) => inspect_runtime(brew.as_ref(), snapshot, target)?,
        Action::PhpExtension(formula, version_id, extension, mut operation) => {
            let brew = brew.as_ref().context("请先检测 Homebrew")?;
            let previous = php_extension_info(snapshot, &formula, extension);
            let previous_config = previous.and_then(|entry| entry.config.clone());
            let uninstall = matches!(operation, ExtensionOperation::Uninstall);
            let inactive_removal = uninstall && previous.is_some_and(|entry| !entry.loaded);
            if let ExtensionOperation::Install(requested) = &mut operation {
                let compatibility = match snapshot.php_compatibility.get(&extension) {
                    Some(PhpCompatibility::Available(info)) => Some(info.clone()),
                    Some(PhpCompatibility::Unavailable) => None,
                    _ => extension.package()
                        .and_then(|package| php_compatibility::fetch(package, proxy(&snapshot.settings))),
                };
                if let Some(reason) = php_compatibility::installation_block(
                    extension, version_id, requested.as_deref(), compatibility.as_ref(),
                ) {
                    anyhow::bail!("{reason}");
                }
                if let Some(info) = compatibility {
                    if let Some(warning) = info.warning(version_id, requested.as_deref()) {
                        log(&format!("{} · {warning}，将由 PIE 检查实际安装要求", extension.label()));
                    } else if requested.is_none() && let Some(version) = info.preferred_version(version_id) {
                        log(&format!("选择兼容版本 {} {version}", extension.label()));
                        *requested = Some(version.to_owned());
                    }
                } else {
                    log("未能读取 Packagist 版本要求，继续由 PIE 解析版本");
                }
            }
            let result = php_extensions::apply(
                brew,
                &formula,
                &php_install_paths(brew, snapshot),
                version_id,
                extension,
                operation,
                proxy(&snapshot.settings),
                log,
            );
            let inspection = inspect_runtime(
                Some(brew),
                snapshot,
                RuntimeTarget::Php(formula.clone()),
            );
            result?;
            snapshot.notice = Some(format!("已更新 {} 扩展", extension.label()));
            inspection.context(RefreshQuery::Runtime(RuntimeTarget::Php(formula.clone())))?;
            let current_config = php_extension_info(snapshot, &formula, extension)
                .and_then(|entry| entry.config.as_deref());
            let config = current_config.or(previous_config.as_deref());
            let fpm_running = snapshot.services.iter().any(|service| {
                service.formula == formula && service.running
            });
            let suffix = if fpm_running && !inactive_removal && let Some(config) = config {
                match fpm_affected(brew, snapshot, &formula, version_id, config) {
                    Ok(true) => "。重启 PHP-FPM 后生效",
                    Ok(false) => "",
                    Err(_) => "。未能确认 PHP-FPM 是否使用此配置",
                }
            } else {
                ""
            };
            let retained = if uninstall && current_config.is_some() { "，已保留自定义配置" } else { "" };
            snapshot.notice = Some(format!("已更新 {} 扩展{retained}{suffix}", extension.label()));
        }
        Action::OpenPhpExtensionConfig(formula, extension) => {
            let brew = brew.as_ref().context("请先检测 Homebrew")?;
            let path = php_extensions::inspect(brew, &formula, &php_install_paths(brew, snapshot))?
                .into_iter()
                .find(|entry| entry.extension == extension)
                .and_then(|entry| entry.config)
                .context("找不到此扩展的配置文件")?;
            config::open(&path)?;
        }
        Action::NpmChange(target, selection, package, install) => {
            let result = language_tools::npm_change(
                brew.as_ref(),
                snapshot.mise.as_ref(),
                &snapshot.mise_tools,
                &snapshot.formulae,
                &target,
                &selection,
                &package,
                install,
                proxy(&snapshot.settings),
                log,
            );
            let target = RuntimeTarget::Npm(target);
            let inspection = inspect_runtime(brew.as_ref(), snapshot, target.clone());
            result?;
            let verb = if install { "已安装" } else { "已卸载" };
            snapshot.notice = Some(format!("{verb} {package}"));
            inspection.context(RefreshQuery::Runtime(target))?;
        }
        Action::InstallRustComponent(target, component) => {
            let result = language_tools::install_rust_component(
                brew.as_ref(),
                snapshot.mise.as_ref(),
                &snapshot.mise_tools,
                &target,
                component,
                proxy(&snapshot.settings),
                log,
            );
            let target = RuntimeTarget::Rust(target);
            let inspection = inspect_runtime(brew.as_ref(), snapshot, target.clone());
            result?;
            snapshot.notice = Some(format!("已安装 {}", component.label()));
            inspection.context(RefreshQuery::Runtime(target))?;
        }
        Action::InstallDeveloperTool(tool) => {
            let brew = brew.as_ref().context("请先检测 Homebrew")?;
            brew.install_developer_tool(tool.formula(), proxy(&snapshot.settings), log)?;
            snapshot.notice = Some(format!("已安装 {}", tool.label()));
            refresh_brew_inventory(brew, snapshot).context(RefreshQuery::BrewInventory)?;
        }
        Action::SetMiseGlobal(environment, name, version) => {
            let mise = snapshot.mise.as_ref().context("请先刷新以检测 Mise")?;
            mise.set_global(environment, &name, &version)?;
            snapshot.mise_configs = None;
            refresh_mise(snapshot).context("全局版本已设定，刷新 Mise 环境时出错")?;
            snapshot.notice = Some(format!(
                "已将 {} {version} 设为 Mise 全局版本",
                environment.label()
            ));
        }
        Action::SetDefault(formula) => {
            let brew = brew.as_ref().context("请先刷新以检测 Homebrew")?;
            let env = Environment::from_formula(&formula).context("无法识别运行环境")?;
            let bin = brew.bin_path(&formula)?;
            snapshot.settings =
                SettingsStore::discover()?.set_default(env.key(), &formula, &bin)?;
            snapshot.notice = Some(format!("已设为默认版本，在新开的 zsh 终端使用 {formula}"));
        }
        Action::ClearDefault(family) => {
            snapshot.settings = SettingsStore::discover()?.clear_default(&family)?;
            snapshot.notice = Some("已清除默认版本，新开的 zsh 将使用原有 PATH。".into());
        }
        Action::Service(..) => unreachable!("service operations run on a separate worker"),
        Action::OpenConfig(formula, ConfigKind::Service)
            if snapshot.service(&formula).is_some_and(|service| service.backend == ServiceBackend::MiseLaunchd) =>
        {
            config::open(&elasticsearch_instance(&snapshot.mise_tools, &formula)?.config_file()?)?;
        }
        Action::OpenConfig(formula, kind) => {
            let brew = brew.as_ref().context("请先刷新以检测 Homebrew")?;
            let path = if !matches!(kind, ConfigKind::PhpIni)
                && snapshot.settings.managed_services.contains(&formula)
            {
                let instance = selected_instance(brew, snapshot, &formula)?;
                if Environment::from_formula(&formula) == Some(Environment::Php) {
                    prepare_php_config(brew, snapshot, &formula, &instance)?;
                }
                match kind {
                    ConfigKind::FpmIni => instance.root().join("php.ini"),
                    _ => instance.config(),
                }
            } else {
                brew.config_path(&formula, kind)?
            };
            config::open(&path)?;
        }
        Action::ShowPaths(formula) => {
            let service = snapshot.service(&formula).context("未找到该服务，请刷新")?;
            let paths = match service.backend {
                ServiceBackend::MiseLaunchd => elasticsearch_instance(&snapshot.mise_tools, &formula)?.paths(),
                ServiceBackend::Homebrew => {
                    let brew = brew.as_ref().context("请先刷新以检测 Homebrew")?;
                    brew_service_paths(brew, snapshot, &formula)?
                }
            };
            let key = snapshot.paths_key(&formula);
            snapshot.cached_service_paths.insert(key, CachedServicePaths {
                config_modified: CachedServicePaths::config_modified(&paths),
                paths: paths.clone(),
            });
            snapshot.service_paths = Some((formula, paths));
        }
        Action::SetManaged(formula, enabled) => {
            let brew = brew.as_ref().context("请先刷新以检测 Homebrew")?;
            let store = SettingsStore::discover()?;
            let instance = Instance::new(&store.service_directory(), &formula)?;
            brew.prepare_instance(&formula, enabled.then_some(&instance))?;
            snapshot.settings = store.set_service_managed(&formula, enabled)?;
            snapshot.invalidate_paths(&formula);
            let mut notice = if enabled {
                format!("{formula} 启动时将使用独立实例的配置和目录")
            } else {
                format!("{formula} 已恢复使用 Homebrew 配置，独立实例的文件已保留")
            };
            if enabled && formula == "php"
                && let Ok(current) = brew.managed_instance(&store.service_directory(), &formula, false)
                && let Some(old) = current.legacy_php_directory()
            {
                notice.push_str(&format!("。旧配置保留在 {}", old.display()));
            }
            snapshot.notice = Some(notice);
        }
        Action::OpenInstance(formula) => {
            let brew = brew.as_ref().context("请先刷新以检测 Homebrew")?;
            let instance = selected_instance(brew, snapshot, &formula)?;
            if formula == "php" {
                prepare_php_config(brew, snapshot, &formula, &instance)?;
            }
            config::open_directory(instance.root())?;
        }
        Action::OpenCredentials(formula) => {
            let path = managed_instance(&formula)?
                .credentials()
                .context("该服务没有初始凭据")?;
            config::open(&path)?;
        }
        Action::EditShellFile(file) => {
            config::open(&SettingsStore::discover()?.prepare_shell_file(file)?)?;
        }
        Action::SetProxy(address) => {
            snapshot.settings = SettingsStore::discover()?.set_proxy(&address)?;
            snapshot.notice = Some("已保存安装代理".into());
        }
        Action::AppLogin(enabled) => {
            let operation = login::set_enabled(enabled);
            snapshot.app_login = login::status();
            operation?;
            snapshot.notice = Some(
                if enabled {
                    "已开启登陆时启动"
                } else {
                    "已关闭登陆时启动"
                }
                .into(),
            );
        }
        Action::SetQuietLogin(enabled) => {
            snapshot.settings = SettingsStore::discover()?.set_quiet_login(enabled)?;
        }
    }
    Ok(())
}

fn operate_service(
    service: &Service,
    action: ServiceAction,
    brew: Option<&Brew>,
    snapshot: &Snapshot,
    notice: &mut Option<String>,
) -> Result<(Option<Service>, Result<()>)> {
    let formula = &service.formula;
    match service.backend {
        ServiceBackend::MiseLaunchd => {
            let tools = snapshot.mise_tools_for_operation(service.environment)?;
            let instance = elasticsearch_instance(&tools, formula)?;
            let domain = launch_domain()?;
            let result = instance.operate(&domain, action);
            let current = instance.service(&domain);
            let result = result.and_then(|()| {
                ensure!(current.status != "unknown", "服务操作已完成，无法读取最新状态，请刷新");
                Ok(())
            });
            Ok((Some(current), result))
        }
        ServiceBackend::Homebrew => {
            let brew = brew.context("请先刷新以检测 Homebrew")?;
            let instance = snapshot.settings.managed_services.contains(formula)
                .then(|| managed_instance(formula)).transpose()?;
            // A failed restart may already have stopped the service.
            Ok(match brew.service_action_with_notice(formula, action, instance.as_ref(), notice) {
                Ok(current) => (Some(current), Ok(())),
                Err(error) => (brew.service(formula).ok(), Err(error)),
            })
        }
    }
}

fn change_brew_package(
    brew: &Brew,
    snapshot: &mut Snapshot,
    formula: &str,
    change: PackageChange,
    in_terminal: bool,
    log: &(dyn Fn(&str) + Sync),
) -> Result<()> {
    if change == PackageChange::Uninstall {
        ensure!(
            !load_settings()?.defaults.values().any(|selected| selected == formula),
            "请先清除或切换 {formula} 的终端默认版本"
        );
    }
    let before = snapshot.formulae.iter().find(|entry| entry.name == formula)
        .map(|entry| entry.installed_versions.clone());
    let result = brew.change_package(formula, change, proxy(&snapshot.settings), in_terminal, log);
    let refreshed = refresh_brew_inventory(brew, snapshot);
    if refreshed.is_ok() {
        let changed = snapshot.formulae.iter().find(|entry| entry.name == formula)
            .map(|entry| &entry.installed_versions) != before.as_ref();
        snapshot.notice = Some(if result.is_err() {
            "已重新读取 Homebrew 安装列表".into()
        } else if change == PackageChange::Upgrade && !changed {
            format!("{formula} 的已安装版本未变化，请查看 Homebrew 输出")
        } else {
            format!("已{} {formula}", change.label())
        });
    }
    result?;
    if refreshed.is_err() {
        snapshot.notice = Some(format!("{formula} 的{}命令已完成", change.label()));
    }
    refreshed.context(RefreshQuery::BrewInventory)
}

fn php_extension_info<'a>(
    snapshot: &'a Snapshot,
    formula: &str,
    extension: Extension,
) -> Option<&'a ExtensionInfo> {
    let (target, details) = snapshot.runtime_details.as_ref()?;
    if !matches!(target, RuntimeTarget::Php(selected) if selected == formula) {
        return None;
    }
    let RuntimeDetails::Php(entries) = details else {
        return None;
    };
    entries.iter().find(|entry| entry.extension == extension)
}

fn php_install_paths(brew: &Brew, snapshot: &Snapshot) -> Vec<PathBuf> {
    snapshot.formulae.iter()
        .filter(|entry| entry.environment == Environment::Php && !entry.installed_versions.is_empty())
        .filter_map(|entry| entry.install_path.clone()
            .filter(|path| path.is_absolute() && path.is_dir())
            .or_else(|| brew.opt_path(&entry.name).ok()))
        .collect()
}

fn inspect_runtime(brew: Option<&Brew>, snapshot: &mut Snapshot, target: RuntimeTarget) -> Result<()> {
    snapshot.runtime_details = None;
    let details = match &target {
        RuntimeTarget::Php(formula) => {
            let brew = brew.context("请先检测 Homebrew")?;
            RuntimeDetails::Php(php_extensions::inspect(brew, formula, &php_install_paths(brew, snapshot))?)
        }
        RuntimeTarget::Npm(tool) => RuntimeDetails::Npm(language_tools::npm_info(
            brew,
            snapshot.mise.as_ref(),
            &snapshot.mise_tools,
            &snapshot.formulae,
            tool,
        )?),
        RuntimeTarget::Rust(tool) => RuntimeDetails::Rust(language_tools::rust_components(
            brew,
            snapshot.mise.as_ref(),
            &snapshot.mise_tools,
            tool,
        )?),
    };
    snapshot.runtime_details = Some((target, details));
    Ok(())
}

fn managed_instance(formula: &str) -> Result<Instance> {
    Instance::new(&SettingsStore::discover()?.service_directory(), formula)
}

fn selected_instance(brew: &Brew, snapshot: &Snapshot, formula: &str) -> Result<Instance> {
    let loaded = snapshot.service(formula).is_some_and(|service| service.loaded || service.running);
    brew.managed_instance(&SettingsStore::discover()?.service_directory(), formula, loaded)
}

fn fpm_affected(brew: &Brew, snapshot: &Snapshot, formula: &str, version: u32, config: &Path) -> Result<bool> {
    let ini = if snapshot.settings.managed_services.contains(formula) {
        let instance = selected_instance(brew, snapshot, formula)?;
        if formula == "php" && !instance.root().ends_with("php")
            && !instance.root().ends_with(format!("{}.{}", version / 10000, version / 100 % 100))
        {
            return Ok(false);
        }
        Some(instance.root().join("php.ini"))
    } else {
        None
    };
    php_extensions::fpm_uses_config(brew, formula, config, ini.as_deref())
}

fn prepare_php_config(brew: &Brew, snapshot: &mut Snapshot, formula: &str, instance: &Instance) -> Result<()> {
    // Never seed a running job's old directory from a newly upgraded PHP.
    if !snapshot.service(formula).is_some_and(|service| service.loaded || service.running) {
        instance.prepare(&brew.opt_path(formula)?)?;
    }
    if let Some(old) = instance.legacy_php_directory() {
        snapshot.notice = Some(format!("旧版 PHP-FPM 配置保留在 {}，请按需查看", old.display()));
    }
    Ok(())
}

fn brew_service_paths(brew: &Brew, snapshot: &Snapshot, formula: &str) -> Result<ServicePaths> {
    let opt = snapshot.formulae.iter().find(|entry| entry.name == formula)
        .and_then(|entry| entry.install_path.as_ref())
        .filter(|path| path.is_absolute() && path.is_dir())
        .map_or_else(|| brew.opt_path(formula), |path| Ok(path.clone()))?;
    if snapshot.settings.managed_services.contains(formula) {
        Ok(selected_instance(brew, snapshot, formula)?.paths(&opt))
    } else {
        brew.service_paths_at(formula, &opt)
    }
}

fn load_settings() -> Result<Settings> {
    SettingsStore::discover()?.load()
}

fn proxy(settings: &Settings) -> Option<&str> {
    (!settings.proxy.is_empty()).then_some(settings.proxy.as_str())
}

fn start_refresh(
    state: &Arc<Mutex<Snapshot>>,
    mut source: Option<Brew>,
    sender: mpsc::Sender<Request>,
) -> Result<()> {
    // Reload settings in order with preference writes. Scans publish only inventory fields.
    let settings = load_settings();
    let mut snapshot = {
        let mut live = state.lock().unwrap();
        live.service_paths = None;
        live.cached_service_paths.clear();
        live.service_report = None;
        live.runtime_details = None;
        if let Ok(settings) = &settings {
            live.settings = settings.clone();
        }
        live.generation += 1;
        live.clone()
    };
    let state = state.clone();
    std::thread::Builder::new().spawn(move || {
        let result = scan_local(&state, &mut source, &mut snapshot).and(settings.map(|_| ()));
        let _ = sender.send(Request::FinishRefresh {
            sender: sender.clone(),
            started: snapshot.generation,
            source,
            login: snapshot.app_login,
            result,
        });
    }).context("无法启动环境检测")?;
    Ok(())
}

fn scan_local(state: &Mutex<Snapshot>, brew: &mut Option<Brew>, snapshot: &mut Snapshot) -> Result<()> {
    snapshot.app_login = login::status();
    let started = snapshot.generation;
    let scan_mise = || {
        let mut detected = Snapshot { generation: started, mise: Mise::detect(), ..Snapshot::default() };
        detected.mise_version = detected.mise.as_ref().and_then(|mise| mise.version().ok());
        let result = refresh_mise(&mut detected).context("无法读取 Mise 已安装版本");
        let mut live = state.lock().unwrap();
        merge_inventory(&mut live, &detected, ServiceBackend::MiseLaunchd);
        live.generation += 1;
        result
    };
    let (brew_result, mise_result) = std::thread::scope(|scope| {
        let worker = std::thread::Builder::new().spawn_scoped(scope, scan_mise);
        let brew_result = scan_brew(brew, snapshot);
        {
            let mut live = state.lock().unwrap();
            merge_inventory(&mut live, snapshot, ServiceBackend::Homebrew);
            live.generation += 1;
        }
        let mise_result = match worker {
            Ok(worker) => worker.join().unwrap_or_else(|_| Err(anyhow::anyhow!("Mise 检测线程意外退出"))),
            Err(_) => scan_mise(),
        };
        (brew_result, mise_result)
    });
    match (brew_result, mise_result) {
        (Err(brew), Err(mise)) => Err(anyhow::anyhow!("{brew:#}\n{mise:#}")),
        (brew, mise) => brew.and(mise),
    }
}

// Only publish the completed manager. Tasks, preferences and the other manager
// may all have changed since the scan began.
fn merge_inventory(live: &mut Snapshot, detected: &Snapshot, backend: ServiceBackend) {
    match backend {
        ServiceBackend::MiseLaunchd if live.mise_inventory_revision > detected.generation => return,
        ServiceBackend::Homebrew if live.brew_inventory_revision > detected.generation => return,
        ServiceBackend::MiseLaunchd => {
            let same_path = live.mise.as_ref().map(Mise::path) == detected.mise.as_ref().map(Mise::path);
            live.mise = detected.mise.clone();
            live.mise_version = detected.mise_version.clone();
            live.mise_configs = None;
            live.mise_inventory_errors = detected.mise_inventory_errors.clone();
            if same_path && !detected.mise_inventory_errors.is_empty() {
                return;
            }
            live.mise_tools = detected.mise_tools.clone();
            live.mise_developer_tools = detected.mise_developer_tools.clone();
        }
        ServiceBackend::Homebrew => {
            live.brew_path = detected.brew_path.clone();
            live.brew_detection_failed = detected.brew_detection_failed;
            live.brew_inventory_error = detected.brew_inventory_error.clone();
            live.brew_details = detected.brew_details.clone();
            live.replace_brew_formulae(detected.formulae.clone());
            live.developer_tools = detected.developer_tools.clone();
        }
    }
    let services = detected.services.iter().filter(|s| s.backend == backend).cloned().collect();
    replace_services(live, services, backend);
}

fn scan_brew(brew: &mut Option<Brew>, snapshot: &mut Snapshot) -> Result<()> {
    snapshot.brew_detection_failed = false;
    snapshot.brew_details = None;
    match Brew::detect() {
        Ok(Some(detected)) => {
            if !brew.as_ref().is_some_and(|current| current.same_installation(&detected)) {
                if snapshot.brew_path.as_deref().is_some_and(|path| path != detected.path()) {
                    snapshot.replace_brew_formulae(Vec::new());
                    snapshot.developer_tools.clear();
                    replace_services(snapshot, Vec::new(), ServiceBackend::Homebrew);
                }
                *brew = Some(detected.clone());
            }
            snapshot.brew_path = Some(detected.path().to_owned());
            let brew = brew.as_ref().unwrap_or(&detected);
            snapshot.brew_details = Some(BrewDetails::read(brew));
            refresh_brew_inventory(brew, snapshot)?;
            replace_services(snapshot, read_brew_services(brew)?, ServiceBackend::Homebrew);
            Ok(())
        }
        Ok(None) => {
            *brew = None;
            snapshot.brew_path = None;
            snapshot.brew_inventory_error = None;
            snapshot.replace_brew_formulae(Vec::new());
            snapshot.developer_tools.clear();
            replace_services(snapshot, Vec::new(), ServiceBackend::Homebrew);
            Ok(())
        }
        Err(error) => {
            *brew = None;
            snapshot.brew_detection_failed = true;
            snapshot.brew_inventory_error = Some(format!("{error:#}"));
            Err(error)
        }
    }
}

fn refresh_brew_inventory(brew: &Brew, snapshot: &mut Snapshot) -> Result<()> {
    let result = brew.inventory();
    snapshot.brew_inventory_error = result.as_ref().err().map(|error| format!("{error:#}"));
    let inventory = result?;
    snapshot.replace_brew_formulae(inventory.formulae);
    snapshot.developer_tools = inventory.developer_tools;
    Ok(())
}

fn read_brew_services(brew: &Brew) -> Result<Vec<Service>> {
    brew.services().context("无法读取 Homebrew 服务状态")
}

fn refresh_brew_catalog(brew: &Brew, snapshot: &mut Snapshot, force: bool) {
    let update = brew.fetch_catalog(proxy(&snapshot.settings), force);
    if let Some(warning) = brew.apply_catalog(update, &mut snapshot.formulae) {
        snapshot.error.get_or_insert(warning);
    }
}

fn refresh_mise(snapshot: &mut Snapshot) -> Result<()> {
    let result = snapshot.mise.as_ref().map(Mise::installed_with_sources).transpose();
    snapshot.mise_inventory_errors.clear();
    if let Err(error) = &result {
        snapshot.mark_mise_inventory_stale(format!("{error:#}"));
    }
    (snapshot.mise_tools, snapshot.mise_developer_tools) = result?.unwrap_or_default();
    let services = elasticsearch_services(&snapshot.mise_tools);
    replace_services(snapshot, services, ServiceBackend::MiseLaunchd);
    Ok(())
}

fn elasticsearch_services(tools: &[MiseTool]) -> Vec<Service> {
    if !tools
        .iter()
        .any(|tool| tool.environment == Environment::Elasticsearch)
    {
        return Vec::new();
    }
    let Ok(store) = SettingsStore::discover() else {
        return Vec::new();
    };
    let Ok(domain) = launch_domain() else {
        return Vec::new();
    };
    let directory = store.service_directory();
    let mut versions = std::collections::BTreeSet::new();
    tools
        .iter()
        .filter_map(|tool| Elasticsearch::new(&directory, tool))
        .filter(|instance| versions.insert(instance.service_name()))
        .map(|instance| instance.service(&domain))
        .collect()
}

fn elasticsearch_instance(tools: &[MiseTool], formula: &str) -> Result<Elasticsearch> {
    let directory = SettingsStore::discover()?.service_directory();
    tools.iter()
        .filter_map(|tool| Elasticsearch::new(&directory, tool))
        .find(|instance| instance.service_name() == formula)
        .context("找不到由 Mise 安装的 Elasticsearch 版本")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn npm_changes_exclude_other_node_writes_in_both_directions() {
        use InstallScope::*;
        for npm in [NpmBrew, NpmMise] {
            for change in [Brew, MiseSetup, Mise(Environment::Node), NpmBrew, NpmMise] {
                assert!(npm.conflicts(change));
                assert!(change.conflicts(npm));
            }
            assert!(!npm.conflicts(Mise(Environment::Python)));
        }
    }

    #[test]
    fn inventory_results_merge_in_either_order_without_replacing_other_state() {
        let local = Service {
            formula: "elasticsearch@8".into(),
            environment: Environment::Elasticsearch,
            backend: ServiceBackend::MiseLaunchd,
            running: true,
            loaded: true,
            auto_start: false,
            manageable: true,
            status: "none".into(),
        };
        let redis = Service {
            formula: "redis".into(),
            environment: Environment::Redis,
            backend: ServiceBackend::Homebrew,
            ..local.clone()
        };
        let brew = Snapshot {
            brew_path: Some("/brew".into()),
            services: vec![redis.clone(), Service { running: false, ..local.clone() }],
            ..Snapshot::default()
        };
        let mise = Snapshot {
            mise_version: Some("1".into()),
            services: vec![local.clone()],
            ..Snapshot::default()
        };
        let a = (&brew, ServiceBackend::Homebrew);
        let b = (&mise, ServiceBackend::MiseLaunchd);
        for order in [[a, b], [b, a]] {
            let mut live = Snapshot {
                error: Some("existing failure".into()),
                pending_parallel_installs: Some((5, 2)),
                ..Snapshot::default()
            };
            for (detected, backend) in order {
                merge_inventory(&mut live, detected, backend);
            }
            assert_eq!(live.brew_path, brew.brew_path);
            assert_eq!(live.mise_version, mise.mise_version);
            assert_eq!(live.services.len(), 2);
            assert_eq!(live.service("elasticsearch@8"), Some(&local));
            assert_eq!(live.service("redis"), Some(&redis));
            assert_eq!(live.error.as_deref(), Some("existing failure"));
            assert_eq!(live.pending_parallel_installs, Some((5, 2)));
        }
    }

    #[test]
    fn a_late_scan_does_not_revert_a_completed_install() {
        let mut live = Snapshot {
            brew_inventory_revision: 5,
            brew_path: Some("/new/brew".into()),
            ..Snapshot::default()
        };
        let detected = Snapshot {
            generation: 4,
            brew_path: Some("/old/brew".into()),
            mise_version: Some("2".into()),
            ..Snapshot::default()
        };
        merge_inventory(&mut live, &detected, ServiceBackend::Homebrew);
        merge_inventory(&mut live, &detected, ServiceBackend::MiseLaunchd);
        assert_eq!(live.brew_path.as_deref(), Some(Path::new("/new/brew")));
        assert_eq!(live.mise_version.as_deref(), Some("2"));
    }

    #[test]
    fn install_scan_during_restart_keeps_the_verified_service_and_adds_new_services() {
        let redis = Service {
            formula: "redis".into(),
            environment: Environment::Redis,
            backend: ServiceBackend::Homebrew,
            running: true,
            loaded: true,
            auto_start: false,
            manageable: true,
            status: "none".into(),
        };
        let stopped = Service { running: false, loaded: false, ..redis.clone() };
        let nginx = Service {
            formula: "nginx".into(),
            environment: Environment::Nginx,
            ..stopped.clone()
        };
        for finish_first in [true, false] {
            let mut state = Snapshot {
                services: vec![redis.clone()],
                service_operation: Some((redis.clone(), ServiceAction::Restart)),
                ..Snapshot::default()
            };
            if finish_first {
                state.finish_service_operation(Ok(()));
            }
            merge_install_services(&mut state, vec![stopped.clone(), nginx.clone()], 0);
            assert_eq!(state.service("redis"), Some(&redis));
            assert_eq!(state.service("nginx"), Some(&nginx));
            if !finish_first {
                state.finish_service_operation(Ok(()));
            }
            let next_scan = state.generation;
            merge_install_services(&mut state, vec![stopped.clone()], next_scan);
            assert_eq!(state.service("redis"), Some(&stopped));
        }
    }

    #[test]
    fn failed_mise_scan_preserves_its_cache_while_brew_updates() -> Result<()> {
        let directory = tempfile::tempdir()?;
        let mise = Mise::for_test(directory.path());
        let mut saved = SavedInventory {
            brew: None,
            mise: Some(SavedMiseInventory {
                path: mise.path().to_owned(),
                tools: vec![MiseTool {
                    name: "node".into(), environment: Environment::Node, version: "22".into(),
                    install_path: None, executable: None, cargo_executable: None, active: Some(true),
                }],
            }),
        };
        let mut snapshot = Snapshot {
            brew_path: Some(directory.path().join("brew")),
            mise: Some(mise),
            ..Snapshot::default()
        };
        saved.restore(&mut snapshot);
        snapshot.developer_tools.insert("ruff".into(), "1".into());
        let mut detected = Snapshot { mise: snapshot.mise.clone(), ..Snapshot::default() };
        assert!(refresh_mise(&mut detected).is_err());
        merge_inventory(&mut snapshot, &detected, ServiceBackend::MiseLaunchd);
        assert_eq!(snapshot.mise_tools[0].version, "22");
        assert!(snapshot.mise_inventory_errors.contains_key(&Environment::Node));
        saved.update(&snapshot);
        assert_eq!(saved.brew.as_ref().unwrap().developer_tools.get("ruff").unwrap(), "1");
        assert_eq!(saved.mise.as_ref().unwrap().tools[0].version, "22");

        snapshot.mise = None;
        refresh_mise(&mut snapshot)?;
        saved.update(&snapshot);
        assert!(snapshot.mise_inventory_errors.is_empty());
        assert!(snapshot.mise_tools.is_empty());
        assert!(saved.mise.is_none());
        Ok(())
    }

    #[test]
    fn failed_install_refresh_keeps_newer_brew_inventory() {
        let mut live = Snapshot::default();
        live.developer_tools.insert("ruff".into(), "2".into());
        let mut old = Snapshot {
            notice: Some("已更新 Homebrew".into()),
            ..Snapshot::default()
        };
        old.developer_tools.insert("ruff".into(), "1".into());
        let job = FinishedInstall {
            id: 1,
            action: Action::UpdateHomebrew,
            brew: None,
            snapshot: old,
            brew_services: None,
            result: Err(anyhow::anyhow!("brew list failed").context(RefreshQuery::BrewInventory)),
        };
        let live = Mutex::new(live);
        assert!(!finish_install(&live, &mut None, job));
        let live = live.lock().unwrap();
        assert_eq!(live.developer_tools.get("ruff").unwrap(), "2");
        assert!(live.brew_inventory_error.is_some());
    }

    #[test]
    fn service_operations_and_refresh_use_the_service_backend() {
        let mut snapshot = Snapshot::default();
        let local = Service {
            formula: "redis-local".into(),
            environment: Environment::Redis,
            backend: ServiceBackend::MiseLaunchd,
            running: false,
            loaded: true,
            auto_start: false,
            manageable: true,
            status: "none".into(),
        };
        let brew = Service {
            formula: "redis".into(), backend: ServiceBackend::Homebrew, ..local.clone()
        };
        snapshot.services = vec![brew.clone(), local.clone()];
        let action = |service: &Service, operation| Action::Service(service.formula.clone(), operation);
        assert_eq!(local.toggle_action(), ServiceAction::Stop);
        assert!(snapshot.action_available(&action(&local, ServiceAction::Stop)));
        assert!(!snapshot.action_available(&action(&local, ServiceAction::Restart)));
        assert!(!snapshot.action_available(&action(&local, ServiceAction::SetAutoStart(true))));
        assert!(snapshot.action_available(&action(&brew, ServiceAction::SetAutoStart(true))));
        assert!(matches!(action(&local, ServiceAction::Stop).foreground_scope(&snapshot),
            Some(InstallScope::Mise(Environment::Redis))));
        replace_services(&mut snapshot, Vec::new(), ServiceBackend::Homebrew);
        assert_eq!(snapshot.services, vec![local]);
    }

    #[test]
    fn independent_brew_install_and_service_start_can_overlap() -> Result<()> {
        let redis = Service {
            formula: "redis".into(),
            environment: Environment::Redis,
            backend: ServiceBackend::Homebrew,
            running: false,
            loaded: false,
            auto_start: false,
            status: "none".into(),
            manageable: true,
        };
        let mariadb = Service {
            formula: "mariadb".into(),
            environment: Environment::Mariadb,
            ..redis.clone()
        };
        let mut snapshot = Snapshot { services: vec![redis, mariadb], ..Snapshot::default() };
        let start_redis = Action::Service("redis".into(), ServiceAction::Start);
        let start_mariadb = Action::Service("mariadb".into(), ServiceAction::Start);
        let running = |action: Action| OutputTask::new(
            1, action.log_title().unwrap(), action.clone(), action.install_scope(), TaskStatus::Running,
        );

        snapshot.output_tasks.push_back(running(Action::Install("mysql".into())));
        assert!(snapshot.action_available(&start_redis));
        assert!(!snapshot.action_available(&start_mariadb));
        snapshot.output_tasks[0] = running(Action::Install("redis".into()));
        assert!(!snapshot.action_available(&start_redis));
        snapshot.output_tasks[0] = running(Action::UpdateHomebrew);
        assert!(!snapshot.action_available(&start_redis));

        snapshot.output_tasks.clear();
        let (sender, receiver) = mpsc::channel();
        let controller = Controller { state: Arc::new(Mutex::new(snapshot)), sender };
        controller.submit(start_redis);
        assert!(matches!(receiver.try_recv()?, Request::RunService(_)));

        let mut queued = VecDeque::new();
        for formula in ["redis", "mysql@8.4"] {
            controller.submit(Action::Install(formula.into()));
            let Request::QueueInstall(job) = receiver.try_recv()? else {
                panic!("expected a queued install");
            };
            queued.push_back(job);
        }
        let mut snapshot = controller.snapshot();
        assert_eq!(runnable_install(&queued, &snapshot), Some(1));
        assert_eq!(snapshot.install_wait_message(&snapshot.output_tasks[0]).as_deref(),
            Some("等待 redis 服务操作结束"));
        snapshot.finish_service_operation(Ok(()));
        assert_eq!(runnable_install(&queued, &snapshot), Some(0));
        Ok(())
    }

    #[test]
    fn service_reports_collapse_locally_and_reopen_with_fresh_diagnostics() {
        for formula in ["php@8.4", "mysql", "redis", "elasticsearch@8.17.0"] {
            let snapshot = Snapshot {
                service_report: Some((formula.into(), ServiceReport {
                    details: "log".into(),
                    connection: None,
                })),
                busy: Some("other operation".into()),
                ..Snapshot::default()
            };
            let (sender, receiver) = mpsc::channel();
            let controller = Controller { state: Arc::new(Mutex::new(snapshot)), sender };
            assert!(!controller.snapshot().action_available(&Action::DiagnoseService("nginx".into())));
            controller.submit(Action::DiagnoseService(formula.into()));
            let closed = controller.snapshot();
            assert!(closed.service_report.is_none());
            assert_eq!(closed.busy.as_deref(), Some("other operation"));
            assert!(matches!(receiver.try_recv(), Err(mpsc::TryRecvError::Empty)));

            controller.state.lock().unwrap().busy = None;
            controller.submit(Action::DiagnoseService(formula.into()));
            assert!(matches!(receiver.try_recv(),
                Ok(Request::Action(Action::DiagnoseService(name), _)) if name == formula
            ));
        }
    }

    #[test]
    fn reopening_a_cached_path_does_not_submit_a_command() {
        let mut snapshot = Snapshot::default();
        for formula in ["mysql", "redis"] {
            snapshot.cached_service_paths.insert((formula.into(), false), CachedServicePaths {
                paths: ServicePaths {
                    executable: PathBuf::from(format!("/opt/homebrew/bin/{formula}")),
                    config: None,
                    data: None,
                    php_ini: None,
                    initial_credentials: false,
                },
                config_modified: None,
            });
        }
        let (sender, receiver) = mpsc::channel();
        let controller = Controller { state: Arc::new(Mutex::new(snapshot)), sender };
        for formula in ["mysql", "redis", "mysql"] {
            controller.submit(Action::ShowPaths(formula.into()));
            let snapshot = controller.snapshot();
            assert_eq!(snapshot.service_paths.as_ref().map(|(shown, _)| shown.as_str()), Some(formula));
        }
        controller.submit(Action::ShowPaths("mysql".into()));
        assert!(controller.snapshot().service_paths.is_none());
        assert!(matches!(receiver.try_recv(), Err(mpsc::TryRecvError::Empty)));

        controller.state.lock().unwrap().invalidate_paths("mysql");
        controller.submit(Action::ShowPaths("mysql".into()));
        assert!(matches!(receiver.try_recv(), Ok(Request::Action(Action::ShowPaths(_), _))));
    }

    #[test]
    fn unread_failures_follow_completion_order_and_refresh_retries() -> Result<()> {
        let (sender, receiver) = mpsc::channel();
        let controller = Controller { state: Arc::default(), sender };
        controller.submit(Action::Install("redis".into()));
        controller.submit(Action::InstallMise(Environment::Go, "latest".into()));
        let Request::QueueInstall(first) = receiver.try_recv()? else { panic!("expected Redis") };
        let Request::QueueInstall(second) = receiver.try_recv()? else { panic!("expected Go") };
        {
            let mut state = controller.state.lock().unwrap();
            fail_task(&mut state, second.id, "go failed".into());
            state.output_tasks[0].refresh = Some(RefreshQuery::BrewInventory);
            fail_task(&mut state, first.id, "brew list failed".into());
            state.notice = Some("已更新 nginx 服务".into());
        }
        let displayed = controller.snapshot();
        assert_eq!(displayed.unread_failure().unwrap().id, first.id);
        controller.retry_task(first.id);
        assert_eq!(controller.snapshot().unread_failure().unwrap().id, second.id);
        fail_task(&mut controller.state.lock().unwrap(), first.id, "retry failed".into());
        controller.acknowledge_failure(first.id, displayed.generation);
        let retried = controller.snapshot();
        assert_eq!(retried.unread_failure().unwrap().id, first.id);
        controller.acknowledge_failure(first.id, retried.generation);
        assert_eq!(controller.snapshot().unread_failure().unwrap().id, second.id);
        controller.retry_task(second.id);
        assert!(controller.snapshot().unread_failure().is_none());
        Ok(())
    }

    #[test]
    fn retry_after_mise_uninstall_only_reads_the_inventory() -> Result<()> {
        use std::fs;
        use std::os::unix::fs::PermissionsExt;

        let directory = tempfile::tempdir()?;
        let mise = Mise::for_test(directory.path());
        fs::write(mise.path(), r#"#!/bin/sh
echo "$*" >> calls
case "$*" in
    'ls --prunable --json') echo '{"go":[{"version":"1.24"}]}' ;;
    'ls --global --installed --json') echo '{}' ;;
    'uninstall go@1.24') exit 0 ;;
    'ls --installed --json') test -e allow-inventory && echo '{}' ;;
    *) exit 2 ;;
esac
"#)?;
        fs::set_permissions(mise.path(), fs::Permissions::from_mode(0o700))?;
        let (sender, receiver) = mpsc::channel();
        let controller = Controller {
            state: Arc::new(Mutex::new(Snapshot { mise: Some(mise), ..Snapshot::default() })),
            sender,
        };
        controller.submit(Action::UninstallMise(Environment::Go, "go".into(), "1.24".into()));
        let id = controller.snapshot().output_tasks[0].id;
        for attempt in 0..3 {
            if attempt == 2 {
                fs::write(directory.path().join("allow-inventory"), "")?;
            }
            if attempt > 0 {
                controller.retry_task(id);
            }
            let Request::QueueInstall(job) = receiver.try_recv()? else {
                panic!("expected a queued job");
            };
            start_installs(
                &controller.state,
                &None,
                &mut VecDeque::from([job]),
                &mut None,
            );
            let Request::FinishInstall(job) = receiver.recv_timeout(Duration::from_secs(5))? else {
                panic!("expected a finished job");
            };
            finish_install(&controller.state, &mut None, *job);
            let state = controller.state.lock().unwrap();
            let expected = if attempt == 2 {
                TaskStatus::Finished
            } else {
                TaskStatus::RefreshFailed
            };
            assert!(state.output_tasks[0].status == expected);
        }
        let calls = fs::read_to_string(directory.path().join("calls"))?;
        assert_eq!(calls.lines().filter(|line| *line == "uninstall go@1.24").count(), 1);
        assert_eq!(calls.lines().filter(|line| *line == "ls --installed --json").count(), 3);
        Ok(())
    }

    #[test]
    fn install_queue_runs_independent_jobs_within_limit() {
        let (sender, _receiver) = mpsc::channel();
        let pending = |id, action: Action| QueuedInstall {
            id,
            scope: action.install_scope().unwrap(),
            action,
            sender: sender.clone(),
        };
        let queued = VecDeque::from([
            pending(2, Action::Install("redis".into())),
            pending(3, Action::InstallMise(Environment::Node, "22".into())),
            pending(4, Action::InstallMise(Environment::Go, "latest".into())),
        ]);
        let running = |id, action: Action| OutputTask::new(
            id, action.log_title().unwrap(), action.clone(), action.install_scope(), TaskStatus::Running,
        );
        let mut snapshot = Snapshot::default();
        snapshot.output_tasks.push_back(running(1, Action::Install("mysql".into())));
        snapshot.settings.parallel_installs = 1;
        assert_eq!(runnable_install(&queued, &snapshot), None);
        snapshot.settings.parallel_installs = 2;
        assert_eq!(runnable_install(&queued, &snapshot), Some(1));
        snapshot.output_tasks.push_back(running(5, Action::InstallMise(Environment::Node, "20".into())));
        assert_eq!(runnable_install(&queued, &snapshot), None);
        snapshot.settings.parallel_installs = 3;
        assert_eq!(runnable_install(&queued, &snapshot), Some(2));
        snapshot.output_tasks[0].status = TaskStatus::Finished;
        snapshot.settings.parallel_installs = 2;
        assert_eq!(runnable_install(&queued, &snapshot), Some(0));
    }

    #[test]
    fn preferences_update_immediately_even_during_an_install() {
        let (sender, receiver) = mpsc::channel();
        let controller = Controller {
            state: Arc::new(Mutex::new(Snapshot::default())),
            sender,
        };
        controller.submit(Action::InstallMise(Environment::Node, "22".into()));
        let before = controller.snapshot();
        assert!(controller.snapshot_if_changed(before.generation).is_none());

        controller.set_preference(Preference::Visibility(Environment::Go, false));
        controller.set_preference(Preference::Theme(Theme::Dark));
        controller.set_preference(Preference::Visibility(Environment::Node, false));
        controller.set_preference(Preference::Visibility(Environment::Go, true));
        controller.set_preference(Preference::Theme(Theme::Light));
        let after = controller.snapshot_if_changed(before.generation).unwrap();

        assert!(after.environment_visible(Environment::Go));
        assert!(!after.environment_visible(Environment::Node));
        assert_eq!(after.theme(), Theme::Light);
        assert_eq!(after.busy, before.busy);
        assert_eq!(after.installation_counts(), (0, 1));
        assert_eq!(after.generation, before.generation + 5);
        assert_eq!(receiver.try_iter().count(), 6);
    }
}
