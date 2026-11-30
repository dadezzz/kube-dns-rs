use std::{net::IpAddr, str::FromStr};

use hickory_server::proto::rr::LowerName;
use k8s_openapi::api::core::v1::Service as K8sService;

use super::super::Error;

/// A `Service` with the metadata needed to derive its DNS names.
///
/// The context indexes services by [`Self::uid`], not by namespace/name: a
/// Service that is deleted and recreated with the same name gets a new UID and
/// must not inherit the old object's records.
#[derive(Debug)]
pub struct Service {
    pub uid: String,
    pub namespace: String,
    pub name: String,
    pub entry: ServiceEntry,
}

impl TryFrom<&K8sService> for Service {
    type Error = Error;

    fn try_from(svc: &K8sService) -> Result<Self, Self::Error> {
        Ok(Self {
            uid: svc
                .metadata
                .uid
                .clone()
                .ok_or(Error::MissingMetadata("uid"))?,
            namespace: svc
                .metadata
                .namespace
                .clone()
                .ok_or(Error::MissingMetadata("namespace"))?,
            name: svc
                .metadata
                .name
                .clone()
                .ok_or(Error::MissingMetadata("name"))?,
            entry: ServiceEntry::try_from(svc)?,
        })
    }
}

#[derive(Debug)]
pub enum ServiceEntry {
    ClusterIpService {
        addresses: Vec<IpAddr>,
        ports: Vec<ServicePort>,
    },
    HeadlessService,
    ExternalName {
        name: LowerName,
    },
}

impl ServiceEntry {
    #[must_use]
    pub const fn cluster_ip(addresses: Vec<IpAddr>, ports: Vec<ServicePort>) -> Self {
        Self::ClusterIpService { addresses, ports }
    }

    #[must_use]
    pub const fn headless() -> Self {
        Self::HeadlessService
    }

    #[must_use]
    pub const fn external_name(name: LowerName) -> Self {
        Self::ExternalName { name }
    }
}

impl TryFrom<&K8sService> for ServiceEntry {
    type Error = Error;

    fn try_from(svc: &K8sService) -> Result<Self, Self::Error> {
        let spec = svc.spec.as_ref().ok_or(Error::MissingSpec)?;

        // `ExternalName` services have neither cluster IPs nor endpoints, they
        // are an alias for another name.
        if spec.type_.as_deref() == Some("ExternalName") {
            let external_name = spec
                .external_name
                .as_deref()
                .ok_or(Error::MissingExternalName)?;

            let mut name = LowerName::from_str(external_name).map_err(Error::InvalidName)?;
            name.set_fqdn(true);

            return Ok(Self::external_name(name));
        }

        if spec.cluster_ip.as_deref() == Some("None") {
            return Ok(Self::headless());
        }

        let cluster_ips = spec
            .cluster_ips
            .clone()
            .or_else(|| spec.cluster_ip.clone().map(|ip| vec![ip]))
            .unwrap_or_default();

        if cluster_ips.is_empty() {
            return Err(Error::MissingClusterIp);
        }

        let addresses = cluster_ips
            .iter()
            .map(|ip| ip.parse().map_err(Error::InvalidIp))
            .collect::<Result<_, _>>()?;

        let ports = spec
            .ports
            .iter()
            .flatten()
            .filter_map(|p| match ServicePort::try_from(p) {
                Err(Error::MissingServicePortName) => None,
                v => Some(v),
            })
            .collect::<Result<Vec<_>, _>>()?;

        Ok(Self::cluster_ip(addresses, ports))
    }
}

/// A named port exposed by a `Service`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ServicePort {
    /// Port name, lowercased and without the leading underscore.
    pub name: String,
    /// Protocol, lowercased (`tcp`, `udp`, ...).
    pub protocol: String,
    pub port: u16,
}

impl TryFrom<&k8s_openapi::api::core::v1::ServicePort> for ServicePort {
    type Error = Error;

    fn try_from(value: &k8s_openapi::api::core::v1::ServicePort) -> Result<Self, Self::Error> {
        // SRV records only exist for named ports.
        let Some(name) = value.name.as_deref().filter(|name| !name.is_empty()) else {
            return Err(Error::MissingServicePortName);
        };

        Ok(ServicePort {
            name: name.to_lowercase(),
            protocol: value.protocol.as_deref().unwrap_or("TCP").to_lowercase(),
            port: u16::try_from(value.port).map_err(|_| Error::InvalidPort(value.port))?,
        })
    }
}

#[cfg(test)]
mod tests {
    use k8s_openapi::api::core::v1::{
        Service as K8sService, ServicePort as K8sServicePort, ServiceSpec,
    };
    use kube::api::ObjectMeta;

    use super::*;

    fn service(spec: ServiceSpec) -> K8sService {
        K8sService {
            spec: Some(spec),
            ..Default::default()
        }
    }

    #[test]
    fn external_name_service_becomes_a_cname_target() {
        let entry = ServiceEntry::try_from(&service(ServiceSpec {
            type_: Some("ExternalName".to_owned()),
            external_name: Some("db.example.com".to_owned()),
            ..Default::default()
        }))
        .unwrap();

        let ServiceEntry::ExternalName { name } = entry else {
            panic!("expected an ExternalName service");
        };
        assert_eq!(name, "db.example.com.".parse::<LowerName>().unwrap());
    }

    #[test]
    fn headless_service_is_detected() {
        let entry = ServiceEntry::try_from(&service(ServiceSpec {
            cluster_ip: Some("None".to_owned()),
            ..Default::default()
        }))
        .unwrap();

        assert!(matches!(entry, ServiceEntry::HeadlessService));
    }

    #[test]
    fn cluster_ip_service_keeps_only_named_ports() {
        let entry = ServiceEntry::try_from(&service(ServiceSpec {
            cluster_ip: Some("10.0.0.1".to_owned()),
            cluster_ips: Some(vec!["10.0.0.1".to_owned(), "fd00::1".to_owned()]),
            ports: Some(vec![
                K8sServicePort {
                    name: Some("http".to_owned()),
                    port: 8080,
                    protocol: Some("TCP".to_owned()),
                    ..Default::default()
                },
                K8sServicePort {
                    port: 9090,
                    ..Default::default()
                },
            ]),
            ..Default::default()
        }))
        .unwrap();

        let ServiceEntry::ClusterIpService { addresses, ports } = entry else {
            panic!("expected a cluster IP service");
        };
        assert_eq!(addresses.len(), 2);
        assert_eq!(
            ports,
            vec![ServicePort {
                name: "http".to_owned(),
                protocol: "tcp".to_owned(),
                port: 8080,
            }]
        );
    }

    #[test]
    fn indexable_service_keeps_the_kubernetes_uid() {
        let svc = K8sService {
            metadata: ObjectMeta {
                uid: Some("svc-uid".to_owned()),
                namespace: Some("default".to_owned()),
                name: Some("web".to_owned()),
                ..Default::default()
            },
            spec: Some(ServiceSpec {
                cluster_ip: Some("None".to_owned()),
                ..Default::default()
            }),
            ..Default::default()
        };

        let indexed = Service::try_from(&svc).unwrap();

        assert_eq!(indexed.uid, "svc-uid");
        assert_eq!(indexed.namespace, "default");
        assert_eq!(indexed.name, "web");
    }
}
