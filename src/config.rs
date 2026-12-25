use crate::{bad, Result};
use rustls::pki_types::ServerName;
use rustls::{crypto::aws_lc_rs, ClientConfig, RootCertStore};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

pub struct Backend {
    pub name: String,
    pub host: String,
    pub port: u16,
    pub authority: String,
    pub base: String,
    pub upstream: Option<String>,
    /// Name the certificate must match; None for a plain http backend.
    pub tls: Option<ServerName<'static>>,
    /// Stored `Authorization` value, sent in place of the client's credentials.
    pub auth: Option<String>,
}
pub struct Config {
    pub listen: String,
    pub default: Option<usize>,
    pub max_body: u64,
    pub backends: Vec<Backend>,
    pub routes: HashMap<Vec<u8>, usize>,
    pub model_cap: usize,
    pub tls: Arc<ClientConfig>,
}

fn text(table: &toml::map::Map<String, toml::Value>, key: &str) -> Result<Option<String>> {
    table
        .get(key)
        .map(|v| {
            v.as_str()
                .map(str::to_owned)
                .ok_or_else(|| bad("config field must be a string"))
        })
        .transpose()
}

/// Reads an API key file and returns the `Authorization` value to send.
fn bearer(file: &str) -> Result<String> {
    let path = match (file.strip_prefix("~/"), std::env::var_os("HOME")) {
        (Some(rest), Some(home)) => PathBuf::from(home).join(rest),
        _ => PathBuf::from(file),
    };
    let raw = std::fs::read_to_string(path).map_err(|_| bad("cannot read api_key_file"))?;
    let key = raw.trim();
    if key.is_empty() || !key.bytes().all(|c| c.is_ascii_graphic()) {
        return Err(bad("api_key_file must contain only the key"));
    }
    Ok(format!("Bearer {key}"))
}

fn tls() -> Result<Arc<ClientConfig>> {
    let roots = RootCertStore {
        roots: webpki_roots::TLS_SERVER_ROOTS.to_vec(),
    };
    let config = ClientConfig::builder_with_provider(Arc::new(aws_lc_rs::default_provider()))
        .with_safe_default_protocol_versions()
        .map_err(|_| bad("cannot set up TLS"))?
        .with_root_certificates(roots)
        .with_no_client_auth();
    Ok(Arc::new(config))
}

struct Url {
    secure: bool,
    host: String,
    port: u16,
    authority: String,
    base: String,
}

fn url(raw: &str) -> Result<Url> {
    let (secure, rest) = match (raw.strip_prefix("http://"), raw.strip_prefix("https://")) {
        (Some(rest), _) => (false, rest),
        (_, Some(rest)) => (true, rest),
        _ => return Err(bad("backend URL must use http or https")),
    };
    if rest
        .bytes()
        .any(|c| c <= 32 || c >= 127 || matches!(c, b'?' | b'#' | b'\\' | b'@'))
    {
        return Err(bad("invalid backend URL"));
    }
    let (authority, base) = rest
        .find('/')
        .map(|i| (&rest[..i], &rest[i..]))
        .unwrap_or((rest, ""));
    let (host, port) = if let Some(ip) = authority.strip_prefix('[') {
        let end = ip.find(']').ok_or_else(|| bad("invalid backend host"))?;
        let host = &ip[..end];
        host.parse::<std::net::Ipv6Addr>()
            .map_err(|_| bad("invalid backend host"))?;
        let tail = &ip[end + 1..];
        (
            host,
            if tail.is_empty() {
                None
            } else {
                Some(
                    tail.strip_prefix(':')
                        .ok_or_else(|| bad("invalid backend port"))?,
                )
            },
        )
    } else {
        match authority.split_once(':') {
            Some((host, port)) => (host, Some(port)),
            None => (authority, None),
        }
    };
    if host.is_empty() || host.bytes().any(|c| matches!(c, b'[' | b']' | b'%' | b'/')) {
        return Err(bad("invalid backend host"));
    }
    let port = match port {
        Some(p) if !p.is_empty() && p.bytes().all(|c| c.is_ascii_digit()) => p
            .parse::<u16>()
            .ok()
            .filter(|&n| n > 0)
            .ok_or_else(|| bad("invalid backend port"))?,
        Some(_) => return Err(bad("invalid backend port")),
        None if secure => 443,
        None => 80,
    };
    // Percent escapes in a configured path must be well formed; leave valid escapes intact.
    let mut i = 0;
    while i < base.len() {
        if base.as_bytes()[i] == b'%' {
            if i + 2 >= base.len()
                || !base.as_bytes()[i + 1..i + 3]
                    .iter()
                    .all(u8::is_ascii_hexdigit)
            {
                return Err(bad("invalid backend path"));
            }
            i += 2;
        }
        i += 1;
    }
    Ok(Url {
        secure,
        host: host.to_owned(),
        port,
        authority: authority.to_owned(),
        base: base.trim_end_matches('/').to_owned(),
    })
}

pub fn load(raw: &str) -> Result<Config> {
    let root: toml::Value = toml::from_str(raw).map_err(|_| bad("invalid TOML config"))?;
    let root = root
        .as_table()
        .ok_or_else(|| bad("config must be a table"))?;
    if root
        .keys()
        .any(|k| !["listen", "default", "max_body", "backend"].contains(&k.as_str()))
    {
        return Err(bad("unknown config field"));
    }
    let listen = text(root, "listen")?
        .filter(|s| !s.is_empty())
        .ok_or_else(|| bad("missing listen address"))?;
    let default_name = text(root, "default")?;
    let max_body = match root.get("max_body") {
        Some(v) => v
            .as_integer()
            .filter(|&n| n >= 0)
            .ok_or_else(|| bad("invalid max_body"))? as u64,
        None => 256 * 1024 * 1024,
    };
    let entries = root
        .get("backend")
        .and_then(toml::Value::as_array)
        .filter(|a| !a.is_empty())
        .ok_or_else(|| bad("config has no backends"))?;
    let mut cfg = Config {
        listen,
        default: None,
        max_body,
        backends: Vec::new(),
        routes: HashMap::new(),
        model_cap: 1,
        tls: tls()?,
    };
    for (index, entry) in entries.iter().enumerate() {
        let table = entry
            .as_table()
            .ok_or_else(|| bad("backend must be a table"))?;
        let known = ["name", "url", "aliases", "upstream_model", "api_key_file"];
        if table.keys().any(|k| !known.contains(&k.as_str())) {
            return Err(bad("unknown backend field"));
        }
        let name = text(table, "name")?
            .filter(|s| !s.is_empty())
            .ok_or_else(|| bad("backend has no name"))?;
        let raw_url = text(table, "url")?.ok_or_else(|| bad("backend has no URL"))?;
        let url = url(&raw_url)?;
        let tls = if url.secure {
            let name = ServerName::try_from(url.host.clone());
            Some(name.map_err(|_| bad("invalid backend host"))?)
        } else {
            None
        };
        let mut names = vec![name.clone()];
        if let Some(aliases) = table.get("aliases") {
            for alias in aliases
                .as_array()
                .ok_or_else(|| bad("aliases must be an array"))?
            {
                names.push(
                    alias
                        .as_str()
                        .ok_or_else(|| bad("alias must be a string"))?
                        .to_owned(),
                );
            }
        }
        for key in names {
            cfg.model_cap = cfg.model_cap.max(key.len());
            if cfg
                .routes
                .insert(key.into_bytes(), index)
                .is_some_and(|previous| previous != index)
            {
                return Err(bad("model name belongs to multiple backends"));
            }
        }
        if default_name.as_ref() == Some(&name) {
            cfg.default = Some(index);
        }
        cfg.backends.push(Backend {
            name,
            host: url.host,
            port: url.port,
            authority: url.authority,
            base: url.base,
            upstream: text(table, "upstream_model")?,
            tls,
            auth: text(table, "api_key_file")?
                .map(|file| bearer(&file))
                .transpose()?,
        });
    }
    if default_name.is_some() && cfg.default.is_none() {
        return Err(bad("default must name a backend"));
    }
    Ok(cfg)
}
