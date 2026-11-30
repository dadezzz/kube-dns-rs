use std::{
    collections::HashMap,
    net::{AddrParseError, IpAddr},
};

use hickory_server::proto::{
    ProtoError,
    rr::{LowerName, Name, RData, RecordType, rdata},
};
use tokio::task::JoinError;

pub mod context;
pub mod handler;
pub mod watcher;

pub use context::Context;
pub use handler::Handler;
pub use watcher::Watcher;

/// Converts IP addresses to `A`/`AAAA` rdata grouped by record type.
#[must_use]
pub fn address_rdata(addresses: &[IpAddr]) -> HashMap<RecordType, Vec<RData>> {
    let mut rdata = HashMap::<RecordType, Vec<RData>>::new();

    for address in addresses {
        match address {
            IpAddr::V4(address) => rdata
                .entry(RecordType::A)
                .or_default()
                .push(RData::A(rdata::A(*address))),
            IpAddr::V6(address) => rdata
                .entry(RecordType::AAAA)
                .or_default()
                .push(RData::AAAA(rdata::AAAA(*address))),
        }
    }

    rdata
}

/// Merges `source` into `target`.
pub fn merge_rdata(
    target: &mut HashMap<RecordType, Vec<RData>>,
    source: HashMap<RecordType, Vec<RData>>,
) {
    for (rtype, rdata) in source {
        target.entry(rtype).or_default().extend(rdata);
    }
}

/// Creates a CNAME rdata map pointing at `name`.
#[must_use]
pub fn cname_rdata(name: &LowerName) -> HashMap<RecordType, Vec<RData>> {
    HashMap::from([(
        RecordType::CNAME,
        vec![RData::CNAME(rdata::CNAME(Name::from(name.clone())))],
    )])
}

#[derive(thiserror::Error, Debug)]
pub enum Error {
    #[error("failed to join task: {0}")]
    TaskJoin(JoinError),
    #[error("service is missing its spec")]
    MissingSpec,
    #[error("ExternalName service is missing its externalName")]
    MissingExternalName,
    #[error("service is missing a cluster IP")]
    MissingClusterIp,
    #[error("invalid cluster IP: {0}")]
    InvalidIp(AddrParseError),
    #[error("invalid external name: {0}")]
    InvalidName(ProtoError),
    #[error("invalid service port: {0}")]
    InvalidPort(i32),
    #[error("the endpointSlice has an unsupported addressType: {_0}")]
    InvalidEndpointSliceAddressType(String),
    #[error("invalid endpoint address: {0}")]
    InvalidAddress(AddrParseError),
    #[error("service port is missing the name field")]
    MissingServicePortName,
    #[error("endpointSlice is missing an ownerReference to its Service")]
    MissingServiceOwnerReference,
    #[error("kubernetes object is missing its {0}")]
    MissingMetadata(&'static str),
    #[error("k8s client error: {0}")]
    K8SError(kube::runtime::watcher::Error),
}

#[cfg(test)]
pub mod test_utils {
    use std::collections::BTreeMap;

    use k8s_openapi::{
        api::{
            core::v1::{Service, ServicePort as K8sServicePort, ServiceSpec},
            discovery::v1::{Endpoint, EndpointPort, EndpointSlice},
        },
        apimachinery::pkg::apis::meta::v1::{ObjectMeta, OwnerReference},
    };

    pub fn service(uid: &str, namespace: &str, name: &str, spec: ServiceSpec) -> Service {
        Service {
            metadata: ObjectMeta {
                uid: Some(uid.to_owned()),
                namespace: Some(namespace.to_owned()),
                name: Some(name.to_owned()),
                ..Default::default()
            },
            spec: Some(spec),
            ..Default::default()
        }
    }

    pub fn headless_service(uid: &str, namespace: &str, name: &str) -> Service {
        service(
            uid,
            namespace,
            name,
            ServiceSpec {
                cluster_ip: Some("None".to_owned()),
                ..Default::default()
            },
        )
    }

    pub fn external_name_service(uid: &str, namespace: &str, name: &str, target: &str) -> Service {
        service(
            uid,
            namespace,
            name,
            ServiceSpec {
                type_: Some("ExternalName".to_owned()),
                external_name: Some(target.to_owned()),
                ..Default::default()
            },
        )
    }

    pub fn cluster_ip_service(
        uid: &str,
        namespace: &str,
        name: &str,
        addresses: &[&str],
        ports: Vec<K8sServicePort>,
    ) -> Service {
        service(
            uid,
            namespace,
            name,
            ServiceSpec {
                cluster_ip: addresses.first().map(|address| (*address).to_owned()),
                cluster_ips: Some(
                    addresses
                        .iter()
                        .map(|address| (*address).to_owned())
                        .collect(),
                ),
                ports: Some(ports),
                ..Default::default()
            },
        )
    }

    pub fn service_port(name: &str, protocol: &str, port: u16) -> K8sServicePort {
        K8sServicePort {
            name: Some(name.to_owned()),
            protocol: Some(protocol.to_owned()),
            port: i32::from(port),
            ..Default::default()
        }
    }

    pub fn endpoint(addresses: &[&str], hostname: Option<&str>) -> Endpoint {
        Endpoint {
            addresses: addresses
                .iter()
                .map(|address| (*address).to_owned())
                .collect(),
            hostname: hostname.map(str::to_owned),
            ..Default::default()
        }
    }

    pub fn endpoint_port(name: &str, protocol: &str, port: u16) -> EndpointPort {
        EndpointPort {
            name: Some(name.to_owned()),
            protocol: Some(protocol.to_owned()),
            port: Some(i32::from(port)),
            ..Default::default()
        }
    }

    pub fn endpoint_slice(
        uid: &str,
        namespace: &str,
        service_name: &str,
        service_uid: &str,
        address_type: &str,
        endpoints: Vec<Endpoint>,
        ports: Vec<EndpointPort>,
    ) -> EndpointSlice {
        EndpointSlice {
            metadata: ObjectMeta {
                uid: Some(uid.to_owned()),
                namespace: Some(namespace.to_owned()),
                labels: Some(BTreeMap::from([(
                    "kubernetes.io/service-name".to_owned(),
                    service_name.to_owned(),
                )])),
                owner_references: Some(vec![OwnerReference {
                    api_version: "v1".to_owned(),
                    kind: "Service".to_owned(),
                    name: service_name.to_owned(),
                    uid: service_uid.to_owned(),
                    ..Default::default()
                }]),
                ..Default::default()
            },
            address_type: address_type.to_owned(),
            endpoints: Some(endpoints),
            ports: Some(ports),
        }
    }
}
