use std::fs::{self, DirBuilder, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::{DirBuilderExt, OpenOptionsExt};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{SystemTime, UNIX_EPOCH};

use anyhow::{Context, Result, bail, ensure};
use serde_json::json;

use crate::brew::Environment;
use crate::command;
use crate::config::{self, ServicePaths};
use crate::data_compatibility;
use crate::settings::atomic_write;

const EMPTY_PHP_INI: &[u8] = b"; usenv PHP-FPM configuration\n";
const PHP_FPM_CONFIG: &str = concat!(
    "[global]\n",
    "error_log = logs/php-fpm-error.log\n",
    "\n[www]\n",
    "listen = 127.0.0.1:9000\n",
    "pm = ondemand\n",
    "pm.max_children = 5\n",
);

#[derive(Clone)]
pub struct Instance {
    root: PathBuf,
    environment: Environment,
    loaded_php_executable: Option<PathBuf>,
}

impl Instance {
    pub fn new(directory: &Path, formula: &str) -> Result<Self> {
        let environment = Environment::from_formula(formula)
            .filter(Environment::supports_instance)
            .with_context(|| format!("不支持的服务 {formula}"))?;
        Ok(Self {
            root: directory.join(formula),
            environment,
            loaded_php_executable: None,
        })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    // Homebrew's unversioned php formula may change branches on upgrade.
    pub(crate) fn for_installation(&self, opt: &Path) -> Result<Self> {
        let mut instance = self.clone();
        if self.environment == Environment::Php && self.root.ends_with("php") {
            let version = php_config(opt, "--version")?;
            let branch = php_branch(&version).context("无法识别 PHP 主次版本")?;
            instance.root.push(branch);
            if let Ok(metadata) = fs::symlink_metadata(&instance.root) {
                ensure!(metadata.is_dir(), "{} 不是独立目录", instance.root.display());
            }
        }
        Ok(instance)
    }

    pub(crate) fn loaded_php(mut self, paths: &ServicePaths) -> Result<Self> {
        let root = paths.config.as_deref().and_then(Path::parent)
            .context("无法识别当前 PHP-FPM 实例目录")?;
        let versioned = root.parent() == Some(self.root.as_path())
            && root.file_name().and_then(|name| name.to_str()).is_some_and(|name| {
                php_branch(name).as_deref() == Some(name)
            });
        ensure!(
            (root == self.root.as_path() || versioned)
                && paths.config.as_ref() == Some(&root.join("php-fpm.conf"))
                && paths.php_ini.as_ref() == Some(&root.join("php.ini")),
            "当前 PHP-FPM 启动项没有使用预期的独立配置，请检查服务路径"
        );
        self.root = root.to_owned();
        self.loaded_php_executable = Some(paths.executable.clone());
        Ok(self)
    }

    pub fn legacy_php_directory(&self) -> Option<&Path> {
        let parent = self.root.parent()?;
        if self.environment != Environment::Php || !parent.ends_with("php") {
            return None;
        }
        [("php.ini", EMPTY_PHP_INI), ("php-fpm.conf", PHP_FPM_CONFIG.as_bytes())]
            .into_iter()
            .any(|(name, template)| {
                let path = parent.join(name);
                match read_regular_config(&path) {
                    Ok(Some(bytes)) => {
                        bytes != template && read_regular_config(&self.root.join(name)).ok().flatten() != Some(bytes)
                    }
                    Ok(None) => false,
                    Err(_) => true,
                }
            })
            .then_some(parent)
    }

    pub fn config(&self) -> PathBuf {
        self.root.join(match self.environment {
            Environment::Mysql | Environment::Mariadb => "my.cnf",
            Environment::Postgresql => "data/postgresql.conf",
            Environment::Redis => "redis.conf",
            Environment::Nginx => "nginx.conf",
            Environment::Php => "php-fpm.conf",
            Environment::Meilisearch => "config.toml",
            _ => unreachable!(),
        })
    }

    pub fn credentials(&self) -> Option<PathBuf> {
        match self.environment {
            Environment::Mysql => Some(self.root.join("data/initial-password.log")),
            Environment::Postgresql => Some(self.root.join("data/initial-password.txt")),
            _ => None,
        }
    }

    pub fn paths(&self, opt: &Path) -> ServicePaths {
        let (binary, data) = match self.environment {
            Environment::Mysql => ("bin/mysqld", Some("data")),
            Environment::Mariadb => ("bin/mariadbd", Some("data")),
            Environment::Postgresql => ("bin/postgres", Some("data")),
            Environment::Redis => ("bin/redis-server", Some("data")),
            Environment::Nginx => ("bin/nginx", Some("www")),
            Environment::Php => ("sbin/php-fpm", None),
            Environment::Meilisearch => ("bin/meilisearch", Some("data.ms")),
            _ => unreachable!(),
        };
        let mut executable = opt.join(binary);
        // A job registered for login must not follow opt/php to a new branch
        // while retaining the previous branch's configuration.
        if let Some(loaded) = &self.loaded_php_executable {
            executable = loaded.clone();
        } else if self.environment == Environment::Php
            && self.root.parent().is_some_and(|parent| parent.ends_with("php"))
            && let Some(branch) = self.root.file_name().and_then(|name| name.to_str())
            && let Ok(actual) = executable.canonicalize()
        {
            let alias = opt.with_file_name(format!("php@{branch}")).join(binary);
            executable = if alias.canonicalize().is_ok_and(|path| path == actual) {
                alias
            } else {
                actual
            };
        }
        let config = self.config();
        let mut data = data.map(|subdir| self.root.join(subdir));
        if self.environment == Environment::Meilisearch
            && let Some(value) = config::config_setting(Some(&config), "db_path", "=")
        {
            data = Some(self.root.join(value));
        }
        ServicePaths {
            executable,
            config: Some(config),
            data,
            php_ini: (self.environment == Environment::Php).then(|| self.root.join("php.ini")),
            initial_credentials: self.credentials().is_some_and(|path| path.is_file()),
        }
    }

    pub fn check_data_version(&self, opt: &Path) -> Result<Option<String>> {
        data_compatibility::check(self.environment, &self.paths(opt))
    }

    // Old unversioned jobs usually used opt/php, which follows Homebrew upgrades.
    // Copy files only when the original PHP ABI or a pinned executable identifies the branch.
    fn seed_legacy_php(&self, opt: &Path) -> Result<()> {
        let ini = self.root.join("php.ini");
        if ini.try_exists()? || self.config().try_exists()? {
            return Ok(());
        }
        let Some(parent) = self.legacy_php_directory() else { return Ok(()) };
        let (Ok(legacy_ini), Ok(legacy_fpm)) = (
            read_regular_config(&parent.join("php.ini")),
            read_regular_config(&parent.join("php-fpm.conf")),
        ) else {
            return Ok(());
        };
        let matches_abi = legacy_ini.as_deref().and_then(php_extension_api).map(|api| {
            php_config(opt, "--extension-dir").is_ok_and(|dir| {
                Path::new(dir.trim()).file_name().is_some_and(|name| name == api)
            })
        });
        let matches_branch = legacy_php_branch(parent).map(|branch| self.root.ends_with(branch));
        if matches_abi == Some(false) || matches_branch == Some(false)
            || (matches_abi.is_none() && matches_branch.is_none())
        {
            return Ok(());
        }
        if let Some(bytes) = legacy_ini.filter(|bytes| bytes.as_slice() != EMPTY_PHP_INI) {
            create_config(&ini, &bytes)?;
        }
        if let Some(bytes) = legacy_fpm {
            create_config(&self.config(), &bytes)?;
        }
        Ok(())
    }

    fn prepare_php_ini(&self, opt: &Path) -> Result<PathBuf> {
        let path = self.root.join("php.ini");
        let previous = read_regular_config(&path)?;
        if previous.as_deref().is_some_and(|bytes| bytes != EMPTY_PHP_INI) {
            return Ok(path);
        }
        let source = config::php_default_ini(&opt.join("bin"))?
            .context("该 PHP 版本没有加载 php.ini，无法初始化独立 PHP-FPM 配置")?;
        let bytes = fs::read(&source)
            .with_context(|| format!("无法读取 {}", source.display()))?;
        ensure!(
            read_regular_config(&path)? == previous,
            "独立 PHP-FPM 配置已被修改，请重新打开"
        );
        if previous.is_some() {
            atomic_write(&path, &bytes)?;
        } else {
            create_config(&path, &bytes)?;
        }
        Ok(path)
    }

    pub fn prepare(&self, opt: &Path) -> Result<()> {
        DirBuilder::new()
            .mode(0o700)
            .recursive(true)
            .create(&self.root)?;
        let lock = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(false)
            .mode(0o600)
            .open(self.root.join(".setup.lock"))?;
        lock.lock()?;
        fs::create_dir_all(self.root.join("logs"))?;
        match self.environment {
            Environment::Mysql | Environment::Mariadb | Environment::Postgresql => {
                self.prepare_database(opt)?;
            }
            Environment::Redis => fs::create_dir_all(self.root.join("data"))?,
            Environment::Meilisearch => (),
            Environment::Nginx => fs::create_dir_all(self.root.join("www"))?,
            Environment::Php => {
                self.seed_legacy_php(opt)?;
                self.prepare_php_ini(opt)?;
            }
            _ => unreachable!(),
        }
        let template = match self.environment {
            Environment::Mysql => "[mysqld]\nbind-address = 127.0.0.1\nport = 3306\nmysqlx = OFF\n",
            Environment::Mariadb => concat!(
                "# Usenv Unix socket: mariadb.sock in this instance directory.\n",
                "[mysqld]\n",
                "bind-address = 127.0.0.1\n",
                "port = 3307\n",
            ),
            Environment::Redis => "bind 127.0.0.1 ::1\nprotected-mode yes\nport 6379\ndir ./\n",
            Environment::Meilisearch => "http_addr = \"127.0.0.1:7700\"\ndb_path = \"data.ms\"\n",
            Environment::Nginx => concat!(
                "worker_processes 1;\n",
                "pid logs/nginx.pid;\n",
                "error_log logs/nginx-error.log;\n",
                "events { worker_connections 256; }\n",
                "http {\n",
                "    client_body_temp_path client_body_temp;\n",
                "    proxy_temp_path proxy_temp;\n",
                "    fastcgi_temp_path fastcgi_temp;\n",
                "    uwsgi_temp_path uwsgi_temp;\n",
                "    scgi_temp_path scgi_temp;\n",
                "    access_log logs/nginx-access.log;\n",
                "    server {\n",
                "        listen 127.0.0.1:8080;\n",
                "        root www;\n",
                "        index index.html;\n",
                "    }\n",
                "}\n",
            ),
            Environment::Php => PHP_FPM_CONFIG,
            Environment::Postgresql => {
                ensure!(
                    self.config().is_file(),
                    "找不到 {}",
                    self.config().display()
                );
                return Ok(());
            }
            _ => unreachable!(),
        };
        let path = self.config();
        match fs::symlink_metadata(&path) {
            Ok(_) => ensure!(path.is_file(), "{} 不是配置文件", path.display()),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                if self.environment == Environment::Php {
                    create_config(&path, template.as_bytes())?;
                } else {
                    atomic_write(&path, template.as_bytes())?;
                }
            }
            Err(error) => return Err(error.into()),
        }
        Ok(())
    }

    pub fn write_job(&self, opt: &Path, label: &str) -> Result<PathBuf> {
        let config = self.config();
        ensure!(config.is_file(), "找不到配置文件 {}", config.display());
        let data = self.root.join("data");
        let mut cwd = self.root.clone();
        let mut arguments = Vec::new();
        match self.environment {
            Environment::Mysql | Environment::Mariadb => {
                self.require_database(&data)?;
                let socket = if self.environment == Environment::Mariadb {
                    path_text(&self.root.join("mariadb.sock"))?.into()
                } else {
                    match config::mysql_socket(opt, &config)? {
                        Some(socket) => socket,
                        None => path_text(&self.root.join("mysql.sock"))?.into(),
                    }
                };
                arguments.extend([
                    format!("--defaults-file={}", path_text(&config)?),
                    format!("--datadir={}", path_text(&data)?),
                    format!("--socket={socket}"),
                ]);
            }
            Environment::Postgresql => {
                self.require_database(&data)?;
                arguments.extend([
                    "-D".into(),
                    path_text(&data)?.into(),
                    "-c".into(),
                    format!("data_directory={}", path_text(&data)?),
                ]);
            }
            Environment::Redis => {
                ensure!(data.is_dir(), "找不到数据目录 {}", data.display());
                cwd = data.clone();
                arguments.extend([
                    path_text(&config)?.into(),
                    "--dir".into(),
                    path_text(&data)?.into(),
                    "--daemonize".into(),
                    "no".into(),
                ]);
            }
            Environment::Nginx => {
                arguments.extend([
                    "-p".into(),
                    path_text(&self.root)?.into(),
                    "-c".into(),
                    path_text(&config)?.into(),
                    "-g".into(),
                    "daemon off;".into(),
                    "-e".into(),
                    "stderr".into(),
                ]);
            }
            Environment::Php => {
                let ini = self.prepare_php_ini(opt)?;
                arguments.extend([
                    "-F".into(),
                    "-p".into(),
                    path_text(&self.root)?.into(),
                    "-y".into(),
                    path_text(&config)?.into(),
                    "-c".into(),
                    path_text(&ini)?.into(),
                ]);
            }
            Environment::Meilisearch => {
                arguments.extend(["--config-file-path".into(), path_text(&config)?.into()]);
            }
            _ => unreachable!(),
        };
        let program = self.paths(opt).executable;
        require_file(&program)?;
        arguments.insert(0, path_text(&program)?.into());
        let log = self.root.join("logs/service.log");
        let mut job = json!({
            "Label": label,
            "ProgramArguments": arguments,
            "RunAtLoad": true,
            "KeepAlive": true,
            "ExitTimeOut": 120,
            "WorkingDirectory": cwd,
            "StandardOutPath": log,
            "StandardErrorPath": log,
        });
        if self.environment == Environment::Postgresql {
            job["EnvironmentVariables"] = json!({"LC_ALL": "C"});
            job["KeepAlive"] = json!({"SuccessfulExit": false});
        }
        if self.environment == Environment::Meilisearch {
            job["KeepAlive"] = json!(false);
        }
        let plist = self.root.join("service.plist");
        write_launch_job(&plist, &job)?;
        Ok(plist)
    }

    pub fn fast_stop_postgresql(&self, opt: &Path, pid: u32) -> Result<()> {
        if self.environment != Environment::Postgresql {
            return Ok(());
        }
        let data = self.root.join("data");
        let recorded = fs::read_to_string(data.join("postmaster.pid"))
            .ok()
            .and_then(|source| source.lines().next()?.trim().parse::<u32>().ok());
        if recorded != Some(pid) {
            return Ok(());
        }
        let output = Command::new(opt.join("bin/pg_ctl"))
            .arg("-D")
            .arg(data)
            .args(["-m", "fast", "-W", "stop"])
            .output()?;
        ensure!(
            output.status.success(),
            "PostgreSQL 快速关闭失败\n{}",
            String::from_utf8_lossy(&output.stderr).trim()
        );
        Ok(())
    }

    fn prepare_database(&self, opt: &Path) -> Result<()> {
        let data = self.root.join("data");
        match fs::symlink_metadata(&data) {
            Ok(_) => return self.require_database(&data),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {}
            Err(error) => return Err(error.into()),
        }

        // Initialize in an adjacent directory so a failed run never leaves a partial cluster.
        let staging = Staging::new(&self.root)?;
        let cluster = staging.0.join("data");
        if self.environment == Environment::Postgresql {
            let user = current_user()?;
            let password = Command::new("/usr/bin/openssl")
                .args(["rand", "-hex", "24"])
                .output()?;
            ensure!(password.status.success(), "无法生成 PostgreSQL 初始密码");
            let password_file = staging.0.join("password");
            atomic_write(&password_file, &password.stdout)?;
            run_init(
                Command::new(opt.join("bin/initdb")).args([
                    "-D",
                    path_text(&cluster)?,
                    "--auth-local=peer",
                    "--auth-host=scram-sha-256",
                    "--encoding=UTF8",
                    "--locale=C",
                    "-U",
                    &user,
                    "--pwfile",
                    path_text(&password_file)?,
                    "--no-instructions",
                ]),
                "PostgreSQL",
            )?;
            let config = cluster.join("postgresql.conf");
            OpenOptions::new()
                .append(true)
                .open(config)?
                .write_all(b"\nlisten_addresses = 'localhost'\nport = 5432\nunix_socket_directories = ''\n")?;
            atomic_write(
                &cluster.join("initial-password.txt"),
                format!(
                    "用户 / User: {}\n密码 / Password: {}",
                    user,
                    String::from_utf8_lossy(&password.stdout)
                )
                .as_bytes(),
            )?;
        } else if self.environment == Environment::Mysql {
            let output = run_init(
                Command::new(opt.join("bin/mysqld"))
                    .args(["--no-defaults", "--initialize"])
                    .arg(format!("--datadir={}", path_text(&cluster)?)),
                "MySQL",
            )?;
            atomic_write(&cluster.join("initial-password.log"), &output)?;
        } else {
            let user = current_user()?;
            run_init(
                Command::new(opt.join("bin/mariadb-install-db"))
                    .env_remove("MYSQLD_BOOTSTRAP")
                    .env("TMPDIR", &staging.0)
                    .args([
                        "--no-defaults",
                        "--auth-root-authentication-method=socket",
                        "--skip-test-db",
                    ])
                    .arg(format!("--basedir={}", path_text(opt)?))
                    .arg(format!("--datadir={}", path_text(&cluster)?))
                    .arg(format!("--auth-root-socket-user={user}")),
                "MariaDB",
            )?;
        }
        self.require_database(&cluster)?;
        fs::rename(cluster, &data)
            .with_context(|| format!("无法保存数据目录 {}", data.display()))?;
        Ok(())
    }

    fn require_database(&self, data: &Path) -> Result<()> {
        match self.environment {
            Environment::Mysql => require_file(&data.join("mysql.ibd")),
            Environment::Postgresql => require_file(&data.join("PG_VERSION")),
            Environment::Mariadb => {
                ensure!(
                    fs::symlink_metadata(data)?.is_dir()
                        && data.join("mysql").is_dir()
                        && !data.join("mysql.ibd").exists(),
                    "{} 不是独立的 MariaDB 数据目录",
                    data.display()
                );
                require_file(&data.join("aria_log_control"))
            }
            _ => unreachable!(),
        }
    }
}

fn php_config(opt: &Path, option: &str) -> Result<String> {
    let mut query = Command::new(opt.join("bin/php-config"));
    query.arg(option);
    command::output(query, "读取 PHP 构建信息", None)
}

fn php_branch(version: &str) -> Option<String> {
    let mut parts = version.trim().split('.');
    let major = parts.next()?.parse::<u32>().ok()?;
    let minor = parts.next()?.parse::<u32>().ok()?;
    Some(format!("{major}.{minor}"))
}

fn legacy_php_branch(directory: &Path) -> Option<String> {
    let plist = directory.join("service.plist");
    if !plist.is_file() {
        return None;
    }
    let mut query = Command::new("/usr/bin/plutil");
    query.args(["-extract", "ProgramArguments.0", "raw", "-o", "-", "--"]).arg(plist);
    let program = command::output(query, "读取旧版 PHP-FPM 程序路径", None).ok()?;
    let installation = Path::new(program.trim()).parent()?.parent()?;
    let name = installation.file_name()?.to_str()?;
    let version = name.strip_prefix("php@").or_else(|| {
        installation.parent()?.ends_with("Cellar/php").then_some(name)
    })?;
    php_branch(version)
}

fn php_extension_api(ini: &[u8]) -> Option<&str> {
    let dir = std::str::from_utf8(ini).ok()?.lines().rev().find_map(|line| {
        let (name, value) = line.split_once('=')?;
        (name.trim() == "extension_dir").then_some(value)
    })?;
    let dir = Path::new(dir.split(';').next()?.trim().trim_matches(['"', '\'']));
    let api = dir.file_name()?.to_str()?;
    (dir.is_absolute() && api.len() == 8 && api.bytes().all(|byte| byte.is_ascii_digit()))
        .then_some(api)
}

fn read_regular_config(path: &Path) -> Result<Option<Vec<u8>>> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => {
            ensure!(metadata.is_file(), "{} 不是普通配置文件", path.display());
            Ok(Some(fs::read(path)?))
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => Ok(None),
        Err(error) => Err(error.into()),
    }
}

fn create_config(path: &Path, bytes: &[u8]) -> Result<()> {
    let mut temp = tempfile::NamedTempFile::new_in(path.parent().context("缺少配置目录")?)?;
    temp.write_all(bytes)?;
    temp.as_file().sync_all()?;
    temp.persist_noclobber(path)
        .with_context(|| format!("无法新建配置文件 {}", path.display()))?;
    Ok(())
}

pub(crate) fn write_launch_job(plist: &Path, job: &serde_json::Value) -> Result<()> {
    let mut convert = Command::new("/usr/bin/plutil")
        .args(["-convert", "xml1", "-o", "-", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .spawn()
        .context("无法生成服务启动项")?;
    convert
        .stdin
        .take()
        .context("无法写入启动项")?
        .write_all(&serde_json::to_vec(job)?)?;
    let result = convert.wait_with_output()?;
    ensure!(result.status.success(), "无法生成服务启动项");
    atomic_write(plist, &result.stdout)
}

pub(crate) fn path_text(path: &Path) -> Result<&str> {
    path.to_str()
        .with_context(|| format!("路径必须是 UTF-8 文本 · {}", path.display()))
}

fn require_file(path: &Path) -> Result<()> {
    ensure!(path.is_file(), "缺少文件 {}", path.display());
    Ok(())
}

fn current_user() -> Result<String> {
    let output = Command::new("/usr/bin/id").arg("-un").output()?;
    ensure!(output.status.success(), "无法读取当前用户名");
    Ok(std::str::from_utf8(&output.stdout)?.trim_end().to_owned())
}

fn run_init(command: &mut Command, service: &str) -> Result<Vec<u8>> {
    let output = command
        .output()
        .with_context(|| format!("无法运行 {service} 初始化命令"))?;
    if !output.status.success() {
        let stderr = String::from_utf8_lossy(&output.stderr);
        let stdout = String::from_utf8_lossy(&output.stdout);
        let details = stderr
            .lines()
            .chain(stdout.lines())
            .filter(|line| !line.contains("temporary password"))
            .collect::<Vec<_>>()
            .join("\n");
        bail!("{service} 数据目录初始化失败\n{}", details.trim());
    }
    Ok(output.stderr)
}

pub(crate) struct Staging(pub PathBuf);

impl Staging {
    pub(crate) fn new(parent: &Path) -> Result<Self> {
        let id = SystemTime::now().duration_since(UNIX_EPOCH)?.as_nanos();
        let path = parent.join(format!(".init-{}-{id}", std::process::id()));
        DirBuilder::new().mode(0o700).create(&path)?;
        Ok(Self(path))
    }
}

impl Drop for Staging {
    fn drop(&mut self) {
        let _ = fs::remove_dir_all(&self.0);
    }
}
