//! Read-only preflight for explicit local listeners. The service remains
//! authoritative when process visibility or configuration is incomplete.
use std::collections::{BTreeMap, BTreeSet};
use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};
use std::os::unix::fs::FileTypeExt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use anyhow::{Result, bail};

use crate::command;

#[derive(Debug, Default, PartialEq, Eq)]
pub(crate) struct Bindings {
    tcp: BTreeSet<SocketAddr>,
    unix: BTreeSet<PathBuf>,
}

impl Bindings {
    pub fn tcp(&mut self, host: &str, port: u16) {
        if port == 0 {
            return;
        }
        let host = host.trim().trim_matches(['[', ']']);
        let ip = match host {
            "*" => IpAddr::V4(Ipv4Addr::UNSPECIFIED),
            "localhost" => IpAddr::V4(Ipv4Addr::LOCALHOST),
            _ => match host.parse() {
                Ok(ip) => ip,
                Err(_) => return,
            },
        };
        self.tcp.insert(SocketAddr::new(ip, port));
    }

    pub fn address(&mut self, address: &str) {
        let (host, value) = address.rsplit_once(':').unwrap_or(("*", address));
        if let Ok(port) = value.parse() {
            self.tcp(host, port);
        }
    }

    pub fn socket(&mut self, path: &str) {
        let path = Path::new(path);
        if path.is_absolute() {
            self.unix.insert(path.to_owned());
        }
    }

    pub fn check(&self, service: &str, running: bool, pid: Option<u32>) -> Result<()> {
        if self.tcp.is_empty() && self.unix.is_empty() {
            return Ok(());
        }
        // PHP-FPM, nginx and mysqld_safe can have the parent, workers or
        // both holding the listener. Check before stopping any of them.
        let mut own = BTreeSet::new();
        if running {
            let Some(pid) = pid.filter(|pid| *pid > 1) else { return Ok(()) };
            let mut ps = Command::new("/bin/ps");
            ps.args(["-A", "-o", "pid=,ppid="]);
            let Ok(tree) = command::output_with_timeout(ps, "读取服务进程", None, Duration::from_secs(2)) else {
                return Ok(());
            };
            own = descendants(&tree, pid);
            if own.is_empty() {
                return Ok(());
            }
        }
        let ports: BTreeSet<_> = self.tcp.iter().map(SocketAddr::port).collect();
        if !ports.is_empty() {
            let filter = match ports.first() {
                Some(port) if ports.len() == 1 => format!("-iTCP:{port}"),
                _ => "-iTCP".to_owned(),
            };
            let output = listeners(&["-a", "-sTCP:LISTEN", &filter]);
            if let Some((address, pid)) = self.conflict(&output, &own) {
                bail!("{service} 的 {address} 已被进程 {pid} 占用，请修改监听地址或端口后重试");
            }
        }
        // Never connect to, unlink or overwrite a socket. A pathname alone
        // could be stale, so require an open socket with the same name.
        if self.unix.iter().any(|path| path.metadata().is_ok_and(|m| m.file_type().is_socket())) {
            let output = listeners(&["-U"]);
            if let Some((address, pid)) = self.conflict(&output, &own) {
                bail!("{service} 的 {address} 已被进程 {pid} 使用，请为实例配置独立的 socket 路径");
            }
        }
        Ok(())
    }

    fn conflict(&self, output: &str, own: &BTreeSet<u32>) -> Option<(String, u32)> {
        let mut pid = None;
        let mut kind = "";
        for line in output.lines() {
            if let Some(value) = line.strip_prefix('p') {
                pid = value.parse().ok();
                kind = "";
            } else if line.starts_with('f') {
                kind = "";
            } else if let Some(value) = line.strip_prefix('t') {
                kind = value;
            } else if let Some(name) = line.strip_prefix('n')
                && let Some(owner) = pid.filter(|id| !own.contains(id))
            {
                if kind.eq_ignore_ascii_case("unix") && name.starts_with('/') {
                    let path = Path::new(name);
                    if self.unix.iter().any(|target| same_path(target, path)) {
                        return Some((format!("Unix socket {name}"), owner));
                    }
                } else if let Some(bound) = tcp_listener(kind, name)
                    && let Some(target) = self.tcp.iter().find(|target| {
                        target.port() == bound.port()
                            && target.is_ipv4() == bound.is_ipv4()
                            && (bound.ip().is_unspecified() || target.ip().is_unspecified()
                                || target.ip() == bound.ip())
                    })
                {
                    return Some((format!("TCP {target}"), owner));
                }
            }
        }
        None
    }
}

fn same_path(target: &Path, path: &Path) -> bool {
    target == path || (target.file_name() == path.file_name()
        && target.canonicalize().ok().zip(path.canonicalize().ok()).is_some_and(|(a, b)| a == b))
}

fn listeners(args: &[&str]) -> String {
    let mut query = Command::new("/usr/sbin/lsof");
    query.args(["-nP", "-Fpftn"]).args(args);
    command::output_with_timeout(query, "查询服务监听地址", None, Duration::from_secs(3))
        .unwrap_or_default()
}

fn tcp_listener(kind: &str, name: &str) -> Option<SocketAddr> {
    let name = name.strip_suffix(" (LISTEN)").unwrap_or(name);
    if let Some(port) = name.strip_prefix("*:") {
        let ip = match kind {
            "IPv4" => IpAddr::V4(Ipv4Addr::UNSPECIFIED),
            "IPv6" => IpAddr::V6(Ipv6Addr::UNSPECIFIED),
            _ => return None,
        };
        return Some(SocketAddr::new(ip, port.parse().ok()?));
    }
    name.parse().ok()
}

fn descendants(tree: &str, root: u32) -> BTreeSet<u32> {
    let mut children = BTreeMap::<u32, Vec<u32>>::new();
    let mut pending = Vec::new();
    for line in tree.lines() {
        let mut fields = line.split_whitespace().filter_map(|s| s.parse::<u32>().ok());
        let (Some(pid), Some(parent)) = (fields.next(), fields.next()) else { continue };
        children.entry(parent).or_default().push(pid);
        if pid == root {
            pending.push(root);
        }
    }
    let mut own = BTreeSet::new();
    while let Some(pid) = pending.pop() {
        if own.insert(pid) && let Some(group) = children.remove(&pid) {
            pending.extend(group);
        }
    }
    own
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ignores_service_workers_and_non_overlapping_interfaces() {
        let mut bindings = Bindings::default();
        bindings.tcp("127.0.0.1", 9000);
        let own = descendants("1 0\n10 1\n12 11\n11 10\n13 1\n", 10);
        let output = "p10\nf3\ntIPv4\nn*:9000\np12\nf4\ntIPv4\nn127.0.0.1:9000\np13\nf5\ntIPv6\nn*:9000\nf6\ntIPv4\nn127.0.0.2:9000\n";
        assert_eq!(bindings.conflict(output, &own), None);
        let other = format!("{output}f7\ntIPv4\nn*:9000\n");
        assert_eq!(bindings.conflict(&other, &own), Some(("TCP 127.0.0.1:9000".into(), 13)));
    }

    #[test]
    fn matches_complete_unix_paths_and_ipv6() {
        let mut bindings = Bindings::default();
        bindings.socket("/tmp/my server.sock");
        bindings.address("[::1]:8080");
        let own = BTreeSet::new();
        assert!(bindings.conflict("p2\nf3\ntunix\nn/tmp/my server.sock.old", &own).is_none());
        assert!(bindings.conflict("p2\nf3\ntunix\nn/tmp/my server.sock", &own).is_some());
        assert!(bindings.conflict("p2\nf3\ntIPv6\nn[::1]:8080", &own).is_some());
    }
}
