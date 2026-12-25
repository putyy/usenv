//! Check native data markers before stopping or starting a standalone service.
//! A formula version or a successful launchctl registration does not prove that
//! the server has opened (or upgraded) a directory.
use std::fs::File;
use std::io::Read;
use std::path::Path;
use std::process::Command;
use std::time::Duration;

use anyhow::{Context, Result, bail, ensure};

use crate::brew::Environment;
use crate::command;
use crate::config::{self, ServicePaths};

#[derive(Clone, Copy, Debug, Eq, PartialEq, Ord, PartialOrd)]
struct Branch(u32, u32);

impl Branch {
    fn parse(value: &str) -> Option<Self> {
        let mut parts = value.trim().trim_start_matches('v').split('.');
        let major = parts.next()?.parse().ok()?;
        let minor = parts.next()?.parse().ok()?;
        Some(Self(major, minor))
    }

    fn postgres(self) -> String {
        if self.0 >= 10 { self.0.to_string() } else { self.to_string() }
    }
}

impl std::fmt::Display for Branch {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(formatter, "{}.{}", self.0, self.1)
    }
}

fn server_version(environment: Environment, executable: &Path) -> Result<Branch> {
    let mut query = Command::new(executable);
    if matches!(environment, Environment::Mysql | Environment::Mariadb) {
        query.arg("--no-defaults");
    }
    query.arg("--version");
    let output = command::output_with_timeout(
        query, "读取服务版本", None, Duration::from_secs(5),
    )?;
    // Match each program's version field, not numbers in its path or host OS.
    let version = match environment {
        Environment::Mysql | Environment::Mariadb => output.split_once("Ver ").map(|(_, tail)| tail),
        Environment::Redis => output.split_once(" v=").map(|(_, tail)| tail),
        Environment::Postgresql => output.split_once("(PostgreSQL)").map(|(_, tail)| tail),
        Environment::Meilisearch => output.split_whitespace().find(|s| Branch::parse(s).is_some()),
        _ => None,
    };
    version.and_then(|s| s.split_whitespace().next()).and_then(Branch::parse)
        .with_context(|| format!("无法识别 {} 返回的版本", executable.display()))
}

fn metadata_text(path: &Path) -> Option<String> {
    let meta = path.symlink_metadata().ok()?;
    if !meta.is_file() || meta.len() > 1024 * 1024 {
        return None;
    }
    let mut value = String::new();
    File::open(path).ok()?.take(1024 * 1024).read_to_string(&mut value).ok()?;
    Some(value)
}

fn mysql_branch(data: &Path) -> Option<Branch> {
    let history = data.join("mysql_upgrade_history");
    if history.exists() {
        let records: serde_json::Value = serde_json::from_str(&metadata_text(&history)?).ok()?;
        return Branch::parse(records["upgrade_history"].as_array()?.last()?["version"].as_str()?);
    }
    Branch::parse(&metadata_text(&data.join("mysql_upgrade_info"))?)
}

fn redis_branch(data: &Path, config: Option<&Path>) -> Option<Branch> {
    // An old RDB is not the active source for an AOF-backed instance.
    if config::config_setting(config, "appendonly", " ").is_some_and(|s| s.eq_ignore_ascii_case("yes")) {
        return None;
    }
    let name = config::config_setting(config, "dbfilename", " ").unwrap_or_else(|| "dump.rdb".into());
    let path = data.join(&name);
    if path.file_name()? != name.as_str() || !path.symlink_metadata().ok()?.is_file() {
        return None;
    }
    // The first short AUX string in a standard RDB identifies the writer.
    // Never scan user keys, or load the database, to guess a version.
    let mut input = File::open(path).ok()?;
    let mut header = [0u8; 21];
    input.read_exact(&mut header).ok()?;
    if &header[..5] != b"REDIS" || !header[5..9].iter().all(u8::is_ascii_digit)
        || &header[9..20] != b"\xfa\x09redis-ver"
    {
        return None;
    }
    let mut version = [0u8; 63];
    let value = version.get_mut(..usize::from(header[20]))?;
    input.read_exact(value).ok()?;
    Branch::parse(std::str::from_utf8(value).ok()?)
}

pub(crate) fn check(environment: Environment, paths: &ServicePaths) -> Result<Option<String>> {
    let Some(data) = paths.data.as_deref() else { return Ok(None) };
    let stored = match environment {
        Environment::Postgresql => {
            let marker = data.join("PG_VERSION");
            let stored = metadata_text(&marker)
                .with_context(|| format!("无法读取 PostgreSQL 数据版本 {}", marker.display()))?;
            let server = server_version(environment, &paths.executable)?.postgres();
            ensure!(
                stored.trim() == server,
                "PostgreSQL 数据版本 {} 与服务版本 {server} 不匹配，请使用对应版本或先迁移数据。目录 {}",
                stored.trim().chars().take(16).collect::<String>(), data.display()
            );
            return Ok(None);
        }
        Environment::Mysql => mysql_branch(data),
        Environment::Mariadb => metadata_text(&data.join("mysql_upgrade_info"))
            .and_then(|text| Branch::parse(&text)),
        Environment::Redis => redis_branch(data, paths.config.as_deref()),
        Environment::Meilisearch => metadata_text(&data.join("VERSION"))
            .and_then(|text| Branch::parse(&text)),
        _ => return Ok(None),
    };
    // Older installations may not have native history. Leave these to the
    // server instead of writing a guessed version into an existing directory.
    let Some(stored) = stored else { return Ok(None) };
    let name = environment.label();
    let Ok(server) = server_version(environment, &paths.executable) else {
        return Ok(Some(format!("未能确认 {name} 程序版本，数据记录为 {stored}")));
    };
    match environment {
        Environment::Meilisearch if stored != server => bail!(
            "Meilisearch 数据版本 {stored} 与服务版本 {server} 不匹配，请使用对应版本或先备份并迁移 {}",
            data.display()
        ),
        Environment::Mysql | Environment::Mariadb if stored > server => bail!(
            "{name} 数据已由 {stored} 处理，不能直接用较低版本 {server} 启动。请检查 {}",
            data.display()
        ),
        Environment::Mysql | Environment::Mariadb if stored != server => Ok(Some(format!(
            "{name} 数据记录为 {stored}，当前程序为 {server}，请检查升级日志和备份"
        ))),
        Environment::Redis if stored.0 != server.0 => Ok(Some(format!(
            "Redis 快照由 {stored} 写入，当前程序为 {server}，请检查快照加载日志"
        ))),
        _ => Ok(None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::instance::Instance;
    use std::fs;
    use std::os::unix::fs::PermissionsExt;

    fn mock_program(path: &Path, version: &str) -> Result<()> {
        fs::create_dir_all(path.parent().unwrap())?;
        fs::write(path, format!("#!/bin/sh\nprintf '%s\\n' '{version}'\n"))?;
        fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
        Ok(())
    }

    #[test]
    fn postgres_compares_the_cluster_major_with_the_binary() -> Result<()> {
        let root = tempfile::tempdir()?;
        let opt = root.path().join("opt");
        let instance = Instance::new(root.path(), "postgresql@18")?;
        let data = instance.root().join("data");
        fs::create_dir_all(&data)?;
        let version = data.join("PG_VERSION");
        mock_program(&opt.join("bin/postgres"), "postgres (PostgreSQL) 18.4 (Homebrew)")?;
        fs::write(&version, "18\n")?;
        assert!(instance.check_data_version(&opt)?.is_none());
        fs::write(&version, "17\n")?;
        assert!(instance.check_data_version(&opt).is_err());
        assert_eq!(fs::read_to_string(version)?, "17\n");
        assert_eq!(Branch(9, 6).postgres(), "9.6");
        Ok(())
    }

    #[test]
    fn honors_latest_sql_metadata_without_guessing_missing_versions() -> Result<()> {
        let root = tempfile::tempdir()?;
        let opt = root.path().join("opt");
        for (formula, binary, version) in [
            ("mysql", "mysqld", "mysqld  Ver 8.4.3 for macos"),
            ("mariadb", "mariadbd", "mariadbd  Ver 10.11.4-MariaDB for osx"),
        ] {
            let instance = Instance::new(root.path(), formula)?;
            let data = instance.root().join("data");
            fs::create_dir_all(&data)?;
            mock_program(&opt.join("bin").join(binary), version)?;
            assert!(instance.check_data_version(&opt)?.is_none());
            let info = data.join("mysql_upgrade_info");
            fs::write(&info, "11.0.1\n")?;
            assert!(instance.check_data_version(&opt).is_err());
            fs::write(&info, "8.0.1\n")?;
            assert!(instance.check_data_version(&opt)?.is_some());
            if formula == "mysql" {
                fs::write(data.join("mysql_upgrade_history"),
                    r#"{"upgrade_history":[{"version":"8.0.10"},{"version":"8.4.1-u1"}]}"#)?;
            } else {
                fs::write(info, "10.11.3-MariaDB\n")?;
            }
            assert!(instance.check_data_version(&opt)?.is_none());
        }
        Ok(())
    }

    #[test]
    fn redis_uses_only_the_configured_rdb_header() -> Result<()> {
        let root = tempfile::tempdir()?;
        let opt = root.path().join("opt");
        let instance = Instance::new(root.path(), "redis")?;
        let data = instance.root().join("data");
        fs::create_dir_all(&data)?;
        mock_program(&opt.join("bin/redis-server"), "Redis server v=8.6.2 sha=1234")?;
        fs::write(instance.config(), "dbfilename state.rdb\n")?;
        fs::write(data.join("state.rdb"), b"REDIS0011\xfa\x09redis-ver\x057.2.4")?;
        assert!(instance.check_data_version(&opt)?.is_some());
        fs::write(instance.config(), "AppendOnly\tyes\ndbfilename state.rdb\n")?;
        assert!(instance.check_data_version(&opt)?.is_none());
        Ok(())
    }

    #[test]
    fn meilisearch_respects_custom_data_paths_and_patch_releases() -> Result<()> {
        let root = tempfile::tempdir()?;
        let opt = root.path().join("opt");
        let instance = Instance::new(root.path(), "meilisearch")?;
        let data = instance.root().join("custom #1 data.ms");
        fs::create_dir_all(&data)?;
        fs::write(instance.config(), "db_path = \"custom #1 data.ms\" # database\n")?;
        mock_program(&opt.join("bin/meilisearch"), "meilisearch 1.13.2")?;
        fs::write(data.join("VERSION"), "1.13.0")?;
        assert!(instance.check_data_version(&opt)?.is_none());
        fs::write(data.join("VERSION"), "1.12.0")?;
        assert!(instance.check_data_version(&opt).is_err());
        Ok(())
    }
}
