//! TOML configuration: parsing and validation.

use anyhow::{bail, Context as _, Result};
use serde::{Deserialize, Serialize};
use std::{
    collections::{BTreeMap, HashMap, HashSet},
    net::SocketAddr,
    path::{Path, PathBuf},
};

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    #[serde(default, rename = "socket")]
    pub sockets: Vec<Socket>,
    #[serde(default, rename = "service")]
    pub services: Vec<Service>,
    pub admin: Option<Admin>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Admin {
    pub listen: SocketAddr,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Socket {
    pub listen: SocketAddr,
    pub routes: Vec<Route>,
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Route {
    pub host: Option<String>,
    pub path: Option<String>,
    pub service: String,
}

impl Route {
    pub fn matches(&self, host: &str, path: &str) -> bool {
        let host_ok = self
            .host
            .as_ref()
            .is_none_or(|h| h.eq_ignore_ascii_case(host));
        let path_ok = self.path.as_ref().is_none_or(|p| {
            match p.strip_suffix('*') {
                // `/auth/*` also covers `/auth` itself.
                Some(prefix) => path.starts_with(prefix) || prefix.strip_suffix('/') == Some(path),
                None => path == p,
            }
        });
        host_ok && path_ok
    }

    /// Host routes win over path-only ones, then the longest path.
    pub fn specificity(&self) -> (bool, usize) {
        (
            self.host.is_some(),
            self.path.as_ref().map_or(0, |p| p.len()),
        )
    }
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Service {
    pub name: String,
    pub entry: PathBuf,
    /// Instances always running.
    #[serde(default = "one")]
    pub instances: usize,
    /// Ceiling when requests wait; fixed at `instances` when absent.
    pub max_instances: Option<usize>,
    /// How long extra instances must be unneeded before one is retired.
    #[serde(default = "scale_down_after_ms")]
    pub scale_down_after_ms: u64,
    #[serde(default = "memory_limit")]
    pub memory_limit_mb: usize,
    #[serde(default = "queue_capacity")]
    pub queue_capacity: usize,
    #[serde(default = "timeout_ms")]
    pub timeout_ms: u64,
    #[serde(default = "body_mb")]
    pub max_body_mb: usize,
    #[serde(default)]
    pub bindings: BTreeMap<String, Binding>,
    #[serde(default)]
    pub fetch_allow: Vec<String>,
    #[serde(default = "fetch_timeout_ms")]
    pub fetch_timeout_ms: u64,
    #[serde(default = "body_mb")]
    pub fetch_max_response_mb: usize,
}

fn one() -> usize {
    1
}
fn scale_down_after_ms() -> u64 {
    60_000
}
fn memory_limit() -> usize {
    16
}
fn queue_capacity() -> usize {
    64
}
fn timeout_ms() -> u64 {
    30_000
}
fn fetch_timeout_ms() -> u64 {
    15_000
}
fn body_mb() -> usize {
    8
}

#[derive(Clone, Debug, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum Binding {
    Sqlite(PathBuf),
    Argon2id(Argon2Params),
    Service(String),
    Env(String),
    Files(PathBuf),
}

/// Defaults follow the OWASP Argon2id recommendation (m=19 MiB, t=2, p=1).
#[derive(Clone, Copy, Debug, Deserialize, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct Argon2Params {
    pub memory_kib: u32,
    pub iterations: u32,
    pub parallelism: u32,
}

impl Default for Argon2Params {
    fn default() -> Self {
        Self {
            memory_kib: 19_456,
            iterations: 2,
            parallelism: 1,
        }
    }
}

impl Config {
    pub fn parse(text: &str) -> Result<Self> {
        let config: Self = toml::from_str(text)?;
        config.validate()?;
        Ok(config)
    }

    pub fn load(path: &Path) -> Result<(Self, String)> {
        let text = std::fs::read_to_string(path)
            .with_context(|| format!("cannot read {}", path.display()))?;
        let config = Self::parse(&text).with_context(|| format!("invalid {}", path.display()))?;
        Ok((config, text))
    }

    fn validate(&self) -> Result<()> {
        let mut names = HashSet::new();
        for s in &self.services {
            if s.name.is_empty() || !names.insert(s.name.as_str()) {
                bail!("service names must be unique and non-empty: `{}`", s.name);
            }
            if s.instances == 0 || s.instances > 128 {
                bail!("service `{}`: instances must be between 1 and 128", s.name);
            }
            if s.max_instances
                .is_some_and(|max| max < s.instances || max > 128)
            {
                bail!(
                    "service `{}`: max_instances must be between instances and 128",
                    s.name
                );
            }
            // A floor, so that traffic cannot make instances churn.
            if s.scale_down_after_ms < 1000 {
                bail!(
                    "service `{}`: scale_down_after_ms must be at least 1000",
                    s.name
                );
            }
            if s.memory_limit_mb < 2 || s.memory_limit_mb > 4096 {
                bail!(
                    "service `{}`: memory_limit_mb must be between 2 and 4096",
                    s.name
                );
            }
            if s.queue_capacity > 100_000 || s.timeout_ms == 0 || s.fetch_timeout_ms == 0 {
                bail!("service `{}`: invalid queue_capacity or timeout", s.name);
            }
            if s.max_body_mb > 1024 || s.fetch_max_response_mb > 1024 {
                bail!("service `{}`: body limits cannot exceed 1024 MiB", s.name);
            }
            if let Some(h) = s.fetch_allow.iter().find(|h| h.contains(['/', '*', '@'])) {
                bail!(
                    "service `{}`: fetch_allow takes bare host names, got `{h}`",
                    s.name
                );
            }
        }
        let mut sockets = HashSet::new();
        for socket in &self.sockets {
            if socket.listen.port() != 0 && !sockets.insert(socket.listen) {
                bail!("duplicate socket {}", socket.listen);
            }
            for route in &socket.routes {
                if !names.contains(route.service.as_str()) {
                    bail!("route points to unknown service `{}`", route.service);
                }
                if route.path.as_ref().is_some_and(|p| !p.starts_with('/')) {
                    bail!("route paths must start with `/`");
                }
            }
        }
        if let Some(admin) = &self.admin {
            if admin.listen.port() != 0 && sockets.contains(&admin.listen) {
                bail!("the admin socket must differ from the public sockets");
            }
        }
        for s in &self.services {
            for (name, binding) in &s.bindings {
                if let Binding::Service(target) = binding {
                    if !names.contains(target.as_str()) {
                        bail!(
                            "service `{}`: binding `{name}` targets unknown service `{target}`",
                            s.name
                        );
                    }
                }
            }
        }
        self.reject_service_cycles()
    }

    /// A cycle of service bindings deadlocks once every instance waits on the
    /// next one, so it is refused up front.
    fn reject_service_cycles(&self) -> Result<()> {
        let graph: HashMap<&str, Vec<&str>> = self
            .services
            .iter()
            .map(|s| {
                let targets = s.bindings.values().filter_map(|b| match b {
                    Binding::Service(t) => Some(t.as_str()),
                    _ => None,
                });
                (s.name.as_str(), targets.collect())
            })
            .collect();
        fn visit<'a>(
            node: &'a str,
            graph: &HashMap<&'a str, Vec<&'a str>>,
            stack: &mut Vec<&'a str>,
            done: &mut HashSet<&'a str>,
        ) -> Result<()> {
            if done.contains(node) {
                return Ok(());
            }
            if stack.contains(&node) {
                bail!("service binding cycle: {} -> {node}", stack.join(" -> "));
            }
            stack.push(node);
            for next in &graph[node] {
                visit(next, graph, stack, done)?;
            }
            stack.pop();
            done.insert(node);
            Ok(())
        }
        let mut done = HashSet::new();
        for s in &self.services {
            visit(&s.name, &graph, &mut Vec::new(), &mut done)?;
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BASE: &str = r#"
[[service]]
name = "a"
entry = "a.js"
"#;

    fn error(extra: &str) -> String {
        format!(
            "{:#}",
            Config::parse(&format!("{BASE}{extra}")).unwrap_err()
        )
    }

    #[test]
    fn parses_every_binding_kind() {
        let c = Config::parse(&format!(
            "{BASE}bindings.DB = {{ sqlite = \"d.sqlite\" }}\nbindings.P = {{ argon2id = {{}} }}\nbindings.E = {{ env = \"HOME\" }}\nbindings.F = {{ files = \"f\" }}\n"
        ))
        .unwrap();
        assert_eq!(c.services[0].bindings.len(), 4);
    }

    #[test]
    fn rejects_unknown_fields_and_bad_values() {
        assert!(error("instance = 2\n").contains("unknown field"));
        assert!(error("instances = 0\n").contains("instances"));
        assert!(error("instances = 2\nmax_instances = 1\n").contains("max_instances"));
        assert!(error("max_instances = 129\n").contains("max_instances"));
        assert!(error("scale_down_after_ms = 10\n").contains("scale_down_after_ms"));
        assert!(error("fetch_allow = [\"https://x\"]\n").contains("bare host"));
        assert!(error("bindings.X = { service = \"nope\" }\n").contains("unknown service"));
    }

    #[test]
    fn rejects_service_cycles() {
        let e = error(
            "bindings.B = { service = \"b\" }\n[[service]]\nname = \"b\"\nentry = \"b.js\"\nbindings.A = { service = \"a\" }\n",
        );
        assert!(e.contains("cycle"), "{e}");
        assert!(error("bindings.SELF = { service = \"a\" }\n").contains("cycle"));
    }

    /// The configuration shown in the specification, verbatim.
    #[test]
    fn accepts_the_specification_example() {
        let spec = include_str!("../SPEC.md");
        let toml = spec
            .split("```toml\n")
            .nth(1)
            .unwrap()
            .split("```")
            .next()
            .unwrap();
        let c = Config::parse(toml).unwrap();
        assert_eq!((c.sockets.len(), c.services.len()), (1, 2));
    }

    #[test]
    fn route_matching() {
        let r = Route {
            host: None,
            path: Some("/auth/*".into()),
            service: "a".into(),
        };
        assert!(r.matches("x", "/auth") && r.matches("x", "/auth/login"));
        assert!(!r.matches("x", "/authx") && !r.matches("x", "/"));
    }
}
