use std::{collections::HashMap, net::IpAddr};

use super::super::Error;

/// An `EndpointSlice` with the metadata needed to attach it to its Service.
///
/// `EndpointSlices` are indexed by [`Self::uid`] and attached to their Service
/// through the `ownerReferences` Service UID.
#[derive(Debug)]
pub struct EndpointSlice {
    pub uid: String,
    pub namespace: String,
    pub svc_name: String,
    pub service_uid: String,
    pub entry: EndpointSliceEntry,
}

impl TryFrom<&k8s_openapi::api::discovery::v1::EndpointSlice> for EndpointSlice {
    type Error = Error;

    fn try_from(eps: &k8s_openapi::api::discovery::v1::EndpointSlice) -> Result<Self, Self::Error> {
        let service_owner = eps
            .metadata
            .owner_references
            .as_ref()
            .and_then(|references| references.iter().find(|r| r.kind == "Service"))
            .ok_or(Error::MissingServiceOwnerReference)?;

        Ok(Self {
            uid: eps
                .metadata
                .uid
                .clone()
                .ok_or(Error::MissingMetadata("uid"))?,
            namespace: eps
                .metadata
                .namespace
                .clone()
                .ok_or(Error::MissingMetadata("namespace"))?,
            svc_name: service_owner.name.clone(),
            service_uid: service_owner.uid.clone(),
            entry: EndpointSliceEntry::try_from(eps)?,
        })
    }
}

#[derive(Debug)]
pub struct EndpointSliceEntry {
    pub endpoints: Vec<EndpointSliceEndpoint>,
    pub ports: HashMap<EndpointSlicePortKey, u16>,
}

impl TryFrom<&k8s_openapi::api::discovery::v1::EndpointSlice> for EndpointSliceEntry {
    type Error = Error;

    fn try_from(eps: &k8s_openapi::api::discovery::v1::EndpointSlice) -> Result<Self, Self::Error> {
        if eps.address_type != "IPv4" && eps.address_type != "IPv6" {
            return Err(Error::InvalidEndpointSliceAddressType(
                eps.address_type.clone(),
            ));
        }

        let mut dns_endpoints = Vec::new();

        if let Some(endpoints) = eps.endpoints.as_ref() {
            for ep in endpoints {
                // Filter endpoints that aren't ready or that are terminating.
                if let Some(conditions) = ep.conditions.as_ref() {
                    let ready = conditions.ready.unwrap_or(true);
                    let terminating = conditions.terminating.unwrap_or(false);

                    if !ready || terminating {
                        continue;
                    }
                }

                let addresses = ep
                    .addresses
                    .iter()
                    .map(|a| a.parse().map_err(Error::InvalidAddress))
                    .collect::<Result<Vec<IpAddr>, _>>()?;

                // The endpoint hostname (when set) is the DNS label Kubernetes
                // uses for the endpoint, otherwise the target reference name is.
                let name = ep.hostname.clone().or_else(|| {
                    ep.target_ref
                        .as_ref()
                        .and_then(|target| target.name.clone())
                });

                if let Some(name) = name {
                    dns_endpoints.push(EndpointSliceEndpoint::Kubernetes {
                        name: name.to_lowercase(),
                        addresses,
                    });
                } else {
                    dns_endpoints.push(EndpointSliceEndpoint::External { addresses });
                }
            }
        }

        let mut dns_ports = HashMap::new();

        if let Some(ports) = eps.ports.as_ref() {
            for p in ports {
                let Some(port) = p.port.and_then(|port| u16::try_from(port).ok()) else {
                    continue;
                };

                dns_ports.insert(
                    EndpointSlicePortKey {
                        name: p.name.as_deref().unwrap_or_default().to_lowercase(),
                        protocol: p.protocol.as_deref().unwrap_or("TCP").to_lowercase(),
                    },
                    port,
                );
            }
        }

        Ok(Self {
            endpoints: dns_endpoints,
            ports: dns_ports,
        })
    }
}

#[derive(PartialEq, Eq, Hash, Debug, Clone)]
pub struct EndpointSlicePortKey {
    /// Port name, lowercased and without the leading underscore.
    pub name: String,
    /// Protocol, lowercased (`tcp`, `udp`, ...).
    pub protocol: String,
}

#[derive(Debug)]
pub enum EndpointSliceEndpoint {
    Kubernetes {
        /// DNS label of the endpoint: the endpoint hostname when set, the
        /// target reference name otherwise.
        name: String,
        addresses: Vec<IpAddr>,
    },
    External {
        addresses: Vec<IpAddr>,
    },
}

impl EndpointSliceEndpoint {
    #[must_use]
    pub fn addresses(&self) -> &[IpAddr] {
        match self {
            Self::Kubernetes { addresses, .. } | Self::External { addresses } => addresses,
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;

    use k8s_openapi::{
        api::discovery::v1::{Endpoint, EndpointPort, EndpointSlice as K8sEndpointSlice},
        apimachinery::pkg::apis::meta::v1::{ObjectMeta, OwnerReference},
    };

    use super::*;

    #[test]
    fn endpoint_slice_uses_the_hostname_as_dns_label() {
        let entry = EndpointSliceEntry::try_from(&K8sEndpointSlice {
            address_type: "IPv4".to_owned(),
            endpoints: Some(vec![Endpoint {
                addresses: vec!["10.0.0.2".to_owned()],
                hostname: Some("pod-1".to_owned()),
                ..Default::default()
            }]),
            ports: Some(vec![EndpointPort {
                name: Some("http".to_owned()),
                port: Some(8080),
                protocol: Some("TCP".to_owned()),
                ..Default::default()
            }]),
            ..Default::default()
        })
        .unwrap();

        let EndpointSliceEndpoint::Kubernetes { name, .. } = &entry.endpoints[0] else {
            panic!("expected a Kubernetes endpoint");
        };
        assert_eq!(name, "pod-1");
        assert_eq!(
            entry.ports[&EndpointSlicePortKey {
                name: "http".to_owned(),
                protocol: "tcp".to_owned(),
            }],
            8080
        );
    }

    #[test]
    fn fqdn_endpoint_slices_are_rejected() {
        let result = EndpointSliceEntry::try_from(&K8sEndpointSlice {
            address_type: "FQDN".to_owned(),
            ..Default::default()
        });

        assert!(matches!(
            result,
            Err(Error::InvalidEndpointSliceAddressType(_))
        ));
    }

    #[test]
    fn indexable_endpoint_slice_uses_the_owner_service_uid() {
        let eps = K8sEndpointSlice {
            metadata: ObjectMeta {
                uid: Some("eps-uid".to_owned()),
                namespace: Some("default".to_owned()),
                labels: Some(BTreeMap::from([(
                    "kubernetes.io/service-name".to_owned(),
                    "web".to_owned(),
                )])),
                owner_references: Some(vec![OwnerReference {
                    api_version: "v1".to_owned(),
                    kind: "Service".to_owned(),
                    name: "web".to_owned(),
                    uid: "svc-uid".to_owned(),
                    ..Default::default()
                }]),
                ..Default::default()
            },
            address_type: "IPv4".to_owned(),
            ..Default::default()
        };

        let indexed = EndpointSlice::try_from(&eps).unwrap();

        assert_eq!(indexed.uid, "eps-uid");
        assert_eq!(indexed.svc_name, "web");
        assert_eq!(indexed.service_uid, "svc-uid");
    }

    #[test]
    fn endpoint_slices_without_a_service_owner_are_rejected() {
        let eps = K8sEndpointSlice {
            metadata: ObjectMeta {
                uid: Some("eps-uid".to_owned()),
                namespace: Some("default".to_owned()),
                labels: Some(BTreeMap::from([(
                    "kubernetes.io/service-name".to_owned(),
                    "web".to_owned(),
                )])),
                ..Default::default()
            },
            address_type: "IPv4".to_owned(),
            ..Default::default()
        };

        assert!(matches!(
            EndpointSlice::try_from(&eps),
            Err(Error::MissingServiceOwnerReference)
        ));
    }
}
