use std::{fmt::Display, net::SocketAddr, path::PathBuf};

use config::{Config, ConfigError, File};
use hickory_resolver::config::{LookupIpStrategy, ServerOrderingStrategy};
use hickory_server::proto::rr::LowerName;
use serde::Deserialize;

#[derive(Deserialize)]
pub struct BlockerSettings {
    pub allowlists: Vec<String>,
    pub blocklists: Vec<String>,
}

#[derive(Deserialize)]
#[serde(tag = "type")]
pub enum UpstreamServer {
    UDP {
        addr: SocketAddr,
        trust_negative_responses: bool,
    },
    TCP {
        addr: SocketAddr,
        trust_negative_responses: bool,
    },
    TLS {
        addr: SocketAddr,
        trust_negative_responses: bool,
        hostname: String,
    },
    HTTPS {
        addr: SocketAddr,
        trust_negative_responses: bool,
        hostname: String,
        path: String,
    },
    QUIC {
        addr: SocketAddr,
        trust_negative_responses: bool,
        hostname: String,
    },
    HTTP3 {
        addr: SocketAddr,
        trust_negative_responses: bool,
        hostname: String,
        path: String,
    },
}

#[derive(Deserialize)]
#[serde(tag = "type")]
pub enum Listener {
    UDP {
        addr: SocketAddr,
    },
    TCP {
        addr: SocketAddr,
        timeout: u64,
    },
    TLS {
        addr: SocketAddr,
        timeout: u64,
        tls_cert_file: PathBuf,
        tls_key_file: PathBuf,
    },
    HTTPS {
        addr: SocketAddr,
        timeout: u64,
        tls_cert_file: PathBuf,
        tls_key_file: PathBuf,
        hostname: Option<String>,
        path: String,
    },
    QUIC {
        addr: SocketAddr,
        timeout: u64,
        tls_cert_file: PathBuf,
        tls_key_file: PathBuf,
    },
    HTTP3 {
        addr: SocketAddr,
        timeout: u64,
        tls_cert_file: PathBuf,
        tls_key_file: PathBuf,
        hostname: Option<String>,
    },
}

impl Display for Listener {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Listener::UDP { addr } => f.write_fmt(format_args!("UDP on {addr}")),
            Listener::TCP { addr, .. } => f.write_fmt(format_args!("TCP on {addr}")),
            Listener::TLS { addr, .. } => f.write_fmt(format_args!("TLS on {addr}")),
            Listener::HTTPS { addr, .. } => f.write_fmt(format_args!("HTTPS on {addr}")),
            Listener::QUIC { addr, .. } => f.write_fmt(format_args!("QUIC on {addr}")),
            Listener::HTTP3 { addr, .. } => f.write_fmt(format_args!("HTTP3 on {addr}")),
        }
    }
}

#[derive(Deserialize)]
pub struct Service {
    pub name: String,
    pub namespace: String,
}

#[derive(Deserialize)]
pub struct KubernetesSettings {
    pub cluster_domain: LowerName,
    /// The `Service` that fronts this DNS server. It is used as the SOA MNAME.
    pub service: Service,
}

#[derive(Deserialize)]
pub struct UpstreamSettings {
    pub servers: Vec<UpstreamServer>,
    pub attempts: usize,
    pub ordering_strategy: ServerOrderingStrategy,
    pub ip_strategy: LookupIpStrategy,
}

#[derive(Deserialize)]
pub struct Settings {
    pub blocker: BlockerSettings,
    pub kubernetes: KubernetesSettings,
    pub listeners: Vec<Listener>,
    pub upstream: UpstreamSettings,
}

impl Settings {
    pub fn from_file(path: &str) -> Result<Self, ConfigError> {
        let config = Config::builder()
            .add_source(File::with_name(path))
            .build()?;

        let mut settings: Self = config.try_deserialize()?;

        settings.kubernetes.cluster_domain.set_fqdn(true);

        Ok(settings)
    }
}

#[cfg(test)]
mod test {
    use config::{Config, File};

    use super::Settings;

    #[test]
    fn try_load_example_config() {
        let config = Config::builder()
            .add_source(File::with_name("examples/config.yaml"))
            .build()
            .unwrap();

        config.try_deserialize::<Settings>().unwrap();
    }
}
