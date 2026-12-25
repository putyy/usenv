use crate::brew::Environment;
use crate::mise_compatibility;

// Missing prebuilt packages can still be resolved by the selected backend.
// Keep these messages advisory even when a version is entered manually.
pub(crate) fn warning(
    environment: Environment,
    version: &str,
    mise_version: Option<&str>,
) -> Option<&'static str> {
    match environment {
        Environment::Node if mise_compatibility::arm_macos(mise_version) => {
            let version = version.trim();
            let major = version.strip_prefix('v').unwrap_or(version)
                .split('.').next()?.parse::<u32>().ok()?;
            (major < 16).then_some(
                "Node.js 16 之前没有官方 macOS ARM64 预编译包，安装可能需要从源码编译。",
            )
        }
        Environment::Rust => mise_compatibility::rust_warning(version, mise_version),
        Environment::Python => Some("如果没有对应的 Python 预编译包，Mise 可能会从源码编译，耗时较长。"),
        Environment::Php | Environment::Redis | Environment::Postgresql => {
            Some("默认插件通常从源码编译，可能需要 Xcode 命令行工具和额外的开发库。")
        }
        _ => None,
    }
}

// Match concrete errors only. A missing prebuilt archive can be an intermediate
// step in a successful source install, so ignore generic download warnings.
pub(crate) fn failure_hint(environment: Environment, line: &str) -> Option<&'static str> {
    let line = line.to_ascii_lowercase();
    match environment {
        Environment::Node if line.contains("precompiled node archive not found and compilation is disabled") => {
            return Some("找不到 Node.js 预编译包，且已禁用源码编译。请检查 node.compile 设置或更换版本。");
        }
        Environment::Python if line.contains("no precompiled python found for ") && line.contains(" on ") => {
            return Some("当前平台缺少该版本的 Python 预编译包，请检查 python.compile 设置或更换版本。");
        }
        Environment::Meilisearch if line.contains("no matching asset found")
            || line.contains("no asset found matching") => {
            return Some("该版本的发布附件未匹配到当前平台的 Meilisearch 安装包，请选择其他版本。");
        }
        Environment::Rust if line.contains("toolchain") && line.contains("is not installable") => {
            return Some("rustup 无法安装所选工具链，请检查版本和目标主机架构。");
        }
        Environment::Go | Environment::Flutter | Environment::Elasticsearch
            if line.contains("404 not found") || line.contains("returned error: 404") => {
            let archive = match environment {
                Environment::Go => line.contains(".darwin-") && line.contains(".tar.gz"),
                Environment::Flutter => line.contains("flutter_macos_") && line.contains(".zip"),
                Environment::Elasticsearch => line.contains("-darwin-") && line.contains(".tar.gz"),
                _ => false,
            };
            return archive.then_some("下载源未找到该 macOS 安装包，请核对版本、架构和下载地址。");
        }
        Environment::Node | Environment::Python | Environment::Php
        | Environment::Redis | Environment::Postgresql => (),
        _ => return None,
    }

    if line.contains("xcrun: error: invalid active developer path")
        || line.contains("xcode-select: note: no developer tools were found")
        || line.contains("configure: error: no acceptable c compiler found")
        || line.contains("configure: error: c compiler cannot create executables")
    {
        Some("请检查 Xcode 命令行工具、当前开发者目录和 C 编译器。")
    } else if line.contains("configure: error:") && (
        line.contains("pkg-config") || line.contains("package requirements")
        || line.contains("library not found") || line.contains("headers not found")
    ) {
        Some("请检查日志中列出的开发库、版本要求和 pkg-config 搜索路径。")
    } else if line.contains("fatal error:") && line.contains("file not found") {
        Some("编译器找不到所需文件，请核对日志中的文件名和头文件搜索路径。")
    } else {
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn node_warning_depends_on_mise_target_and_version() {
        let arm = Some("2026.5.8 macos-arm64 (2026-05-14)");
        for version in ["14", "v14.21.3", "15.14.0"] {
            assert!(warning(Environment::Node, version, arm).is_some());
            assert!(warning(Environment::Node, version, Some("2026.5.8 macos-x64")).is_none());
            assert!(warning(Environment::Node, version, None).is_none());
        }
        for version in ["16", "v16.0.0", "22.1.0", "latest", "lts"] {
            assert!(warning(Environment::Node, version, arm).is_none());
        }
        for environment in [Environment::Php, Environment::Python, Environment::Redis, Environment::Postgresql] {
            assert!(warning(environment, "latest", None).is_some());
        }
    }

    #[test]
    fn failure_messages_are_specific_to_the_backend_and_error() {
        for (environment, message) in [
            (Environment::Node, "precompiled node archive not found and compilation is disabled"),
            (Environment::Python, "no precompiled python found for python@3.6 on macos-arm64"),
            (Environment::Php, "configure: error: Package requirements (libxml-2.0) were not met"),
            (Environment::Redis, "fatal error: 'openssl/ssl.h' file not found"),
            (Environment::Postgresql, "configure: error: no acceptable C compiler found in $PATH"),
            (Environment::Meilisearch, "mise ERROR No matching asset found"),
            (Environment::Go, "404 Not Found for go1.15.darwin-arm64.tar.gz"),
            (Environment::Flutter, "404 Not Found for flutter_macos_arm64_2.8.1-stable.zip"),
            (Environment::Elasticsearch, "404 Not Found for elasticsearch-7.15.2-darwin-aarch64.tar.gz"),
        ] {
            assert!(failure_hint(environment, message).is_some());
            assert!(failure_hint(Environment::Mysql, message).is_none());
        }
        assert!(failure_hint(Environment::Python, "404 Not Found").is_none());
        assert!(failure_hint(Environment::Go, "404 Not Found for versions.json").is_none());
        assert!(failure_hint(Environment::Node, "precompiled node archive not found, trying source").is_none());
        assert!(failure_hint(Environment::Php, "configure: error: invalid option").is_none());
        assert!(failure_hint(Environment::Redis, "checking for pkg-config... yes").is_none());
    }
}
