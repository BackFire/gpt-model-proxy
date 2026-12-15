use anyhow::{Result, ensure};
use reqwest::Url;
use serde::Deserialize;
use std::{collections::HashMap, env, fs, process::Command, time::Duration};

#[derive(Deserialize, Default)]
#[serde(default)]
pub struct Route {
    pub upstream_base_url: String,
    pub upstream_model: String,
    pub api_key_env: String,
    pub api_key: String,
    pub override_api_key: Option<bool>,
}
#[derive(Deserialize, Default)]
#[serde(default)]
pub struct Config {
    pub listen_addrs: Vec<String>,
    listen_addr: String,
    upstream_base_url: String,
    model: String,
    pub user_agent: String,
    codex_version: String,
    pub model_field: String,
    pub preserve_host: bool,
    pub max_rewrite_bytes: usize,
    shutdown_timeout: String,
    pub log_level: String,
    pub routes: HashMap<String, Route>,
    pub default_route: Option<Route>,
    #[serde(skip)]
    pub routed: bool,
}

fn var(name: &str) -> String {
    env::var(name).unwrap_or_default().trim().to_owned()
}
fn output(cmd: &str, arg: &str) -> String {
    Command::new(cmd)
        .arg(arg)
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_owned())
        .unwrap_or_default()
}
fn auto_agent(mut version: String) -> String {
    if version.is_empty() {
        version = output("codex", "--version")
            .split_whitespace()
            .find(|s| s.contains('.') && s.chars().all(|c| c.is_ascii_digit() || c == '.'))
            .unwrap_or("unknown")
            .into()
    }
    let (os, v) = if cfg!(target_os = "macos") {
        ("Mac OS", output("sw_vers", "-productVersion"))
    } else {
        (
            "Linux",
            fs::read_to_string("/etc/os-release")
                .unwrap_or_default()
                .lines()
                .find_map(|s| s.strip_prefix("VERSION_ID="))
                .unwrap_or("unknown")
                .trim_matches('"')
                .into(),
        )
    };
    let arch = match env::consts::ARCH {
        "aarch64" => "arm64",
        "x86_64" => "amd64",
        s => s,
    };
    let mut term = var("GMP_TERM");
    if term.is_empty() {
        term = var("TERM");
        if matches!(term.as_str(), "" | "dumb" | "unknown") {
            term = "xterm-256color".into()
        }
    }
    format!("codex-tui/{version} ({os} {v}; {arch}) {term} (codex-tui; 1.0.0)")
}
impl Config {
    pub fn load() -> Result<(Self, Duration)> {
        let mut path = var("GMP_CONFIG");
        if path.is_empty() {
            let mut home = var("XDG_CONFIG_HOME");
            if home.is_empty() {
                home = format!("{}/.config", var("HOME"))
            }
            path = format!("{home}/gpt-model-proxy/config.json")
        }
        let mut c: Self = match fs::read(path) {
            Ok(d) => serde_json::from_slice(&d)?,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => Self::default(),
            Err(e) => return Err(e.into()),
        };
        let mut args = env::args().skip(1);
        let mut flags = HashMap::new();
        while let Some(a) = args.next() {
            let raw = a.trim_start_matches('-');
            if matches!(raw, "help" | "h") {
                println!(
                    "gpt-model-proxy [-listen ADDRS] [-upstream URL] [-model NAME] [-model-field FIELD] [-user-agent UA] [-preserve-host] [-max-rewrite-bytes N] [-shutdown-timeout DURATION] [-log-level LEVEL]"
                );
                std::process::exit(0)
            }
            let (k, v) = if let Some((k, v)) = raw.split_once('=') {
                (k, v.to_owned())
            } else if raw == "preserve-host" {
                (raw, "true".into())
            } else {
                (
                    raw,
                    args.next()
                        .ok_or_else(|| anyhow::anyhow!("missing flag value"))?,
                )
            };
            flags.insert(k.to_owned(), v.trim().to_owned());
        }
        let mut pick = |k: &str, file: &str| {
            flags.remove(k).unwrap_or_else(|| {
                let s = var(&format!("GMP_{}", k.to_uppercase().replace('-', "_")));
                if s.is_empty() {
                    file.trim().to_owned()
                } else {
                    s
                }
            })
        };
        let listen = pick("listen", "");
        if !listen.is_empty() {
            c.listen_addrs = listen.split(',').map(str::to_owned).collect()
        } else if c.listen_addrs.is_empty() {
            c.listen_addrs = if c.listen_addr.is_empty() {
                vec!["127.0.0.1:8787".into()]
            } else {
                c.listen_addr.split(',').map(str::to_owned).collect()
            }
        }
        for a in &mut c.listen_addrs {
            *a = a.trim().into();
            ensure!(!a.is_empty(), "empty listen address");
            if a.starts_with(':') {
                a.insert_str(0, "0.0.0.0")
            }
        }
        c.listen_addrs.sort();
        c.listen_addrs.dedup();
        c.upstream_base_url = pick("upstream", &c.upstream_base_url);
        c.model = pick("model", &c.model);
        c.user_agent = pick("user-agent", &c.user_agent);
        if c.user_agent.eq_ignore_ascii_case("auto") {
            let v = var("GMP_CODEX_VERSION");
            c.user_agent = auto_agent(if v.is_empty() {
                c.codex_version.clone()
            } else {
                v
            })
        }
        c.model_field = pick(
            "model-field",
            if c.model_field.is_empty() {
                "model"
            } else {
                &c.model_field
            },
        );
        c.log_level = pick("log-level", &c.log_level);
        c.preserve_host = match pick("preserve-host", "").to_lowercase().as_str() {
            "true" | "t" | "1" => true,
            "false" | "f" | "0" => false,
            _ => c.preserve_host,
        };
        if c.max_rewrite_bytes == 0 {
            c.max_rewrite_bytes = 64 << 20
        }
        let limit = pick("max-rewrite-bytes", "");
        if !limit.is_empty() {
            c.max_rewrite_bytes = limit.parse()?
        }
        ensure!(
            c.max_rewrite_bytes > 0 && !c.model_field.is_empty(),
            "invalid rewrite settings"
        );
        let timeout = humantime::parse_duration(&pick("shutdown-timeout", &c.shutdown_timeout))
            .unwrap_or(Duration::from_secs(10));
        ensure!(flags.is_empty(), "unknown flag");
        c.routed = !c.routes.is_empty() || c.default_route.is_some();
        if !c.routed {
            c.default_route = Some(Route {
                upstream_base_url: c.upstream_base_url.clone(),
                upstream_model: c.model.clone(),
                override_api_key: Some(false),
                ..Default::default()
            })
        }
        for (model, r) in &mut c.routes {
            ensure!(!model.trim().is_empty(), "missing route model");
            if r.upstream_model.trim().is_empty() {
                r.upstream_model = model.clone()
            }
        }
        for r in c.routes.values_mut().chain(c.default_route.iter_mut()) {
            r.upstream_base_url = r.upstream_base_url.trim().into();
            r.upstream_model = r.upstream_model.trim().into();
            let url = Url::parse(&r.upstream_base_url)?;
            ensure!(
                matches!(url.scheme(), "http" | "https")
                    && url.has_host()
                    && url.username().is_empty()
                    && url.password().is_none(),
                "invalid upstream"
            );
            if r.override_api_key == Some(false) {
                r.api_key.clear()
            } else {
                r.api_key = if r.api_key_env.trim().is_empty() {
                    r.api_key.trim().into()
                } else {
                    var(r.api_key_env.trim())
                };
                ensure!(!r.api_key.is_empty(), "missing route API key");
            }
        }
        Ok((c, timeout))
    }
}
