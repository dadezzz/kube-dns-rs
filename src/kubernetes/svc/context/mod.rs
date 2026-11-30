use std::collections::HashMap;

use hickory_server::proto::rr::{LowerName, RData, RecordType, rdata};
use k8s_openapi::api::{core::v1::Service, discovery::v1::EndpointSlice};
use kube::ResourceExt;
use tracing::{debug, warn};

use crate::utils;

use super::{Error, address_rdata, cname_rdata, merge_rdata};

pub mod index;

/// SRV priority and weight used for all Kubernetes-derived records.
const SRV_PRIORITY: u16 = 0;
const SRV_WEIGHT: u16 = 100;

#[derive(Debug)]
pub struct Context {
    cluster_domain: LowerName,
    /// `Services` keyed by Kubernetes UID.
    services: HashMap<String, index::Service>,
    /// `EndpointSlices` keyed by Kubernetes UID.
    endpoints: HashMap<String, index::EndpointSlice>,
    /// Fully materialized records, indexed by their exact DNS name.
    by_name: HashMap<LowerName, HashMap<RecordType, Vec<RData>>>,
}

impl Context {
    #[must_use]
    pub fn new(cluster_domain: LowerName) -> Self {
        Self {
            cluster_domain,
            services: HashMap::new(),
            endpoints: HashMap::new(),
            by_name: HashMap::new(),
        }
    }

    /// Removes the raw Services (used before a re-list).
    pub fn clear_services(&mut self) {
        self.services.clear();
    }

    /// Removes the raw `EndpointSlices` (used before a re-list).
    pub fn clear_endpoints(&mut self) {
        self.endpoints.clear();
    }

    /// Removes all entries and materialized records.
    pub fn clear(&mut self) {
        self.services.clear();
        self.endpoints.clear();
        self.by_name.clear();
    }

    /// Stores a Service by UID. The name index is not updated until
    /// [`Self::rebuild_indexes`] is called, so a batch of `InitApply` events
    /// only rebuilds the index once.
    pub fn add_svc(&mut self, svc: &Service) -> Result<(), Error> {
        let entry = index::Service::try_from(svc)?;

        debug!("added service with UID '{}')", entry.uid);
        self.services.insert(entry.uid.clone(), entry);

        Ok(())
    }

    pub fn remove_svc(&mut self, svc: &Service) -> Result<(), Error> {
        let uid = svc.uid().ok_or(Error::MissingMetadata("uid"))?;

        if self.services.remove(&uid).is_some() {
            debug!("removed service with UID '{uid}'",);
        }

        Ok(())
    }

    pub fn add_eps(&mut self, eps: &EndpointSlice) -> Result<(), Error> {
        let entry = index::EndpointSlice::try_from(eps)?;

        debug!("added endpointslice with UID '{}'", entry.uid);
        self.endpoints.insert(entry.uid.clone(), entry);

        Ok(())
    }

    pub fn remove_eps(&mut self, eps: &EndpointSlice) -> Result<(), Error> {
        let uid = eps.uid().ok_or(Error::MissingMetadata("uid"))?;

        if self.endpoints.remove(&uid).is_some() {
            debug!("removed endpointslice with UID '{uid}'");
        }

        Ok(())
    }

    /// Rebuilds the name index from the raw `Services` and `EndpointSlices`.
    pub fn rebuild_indexes(&mut self) {
        // Build into a local map so the raw maps can be borrowed while the
        // index is populated.
        let mut by_name = HashMap::new();

        // EndpointSlices are attached to their Service by owner UID.
        let mut endpoints_by_service_uid = HashMap::<&str, Vec<&index::EndpointSlice>>::new();

        for endpoint_slice in self.endpoints.values() {
            endpoints_by_service_uid
                .entry(endpoint_slice.service_uid.as_str())
                .or_default()
                .push(endpoint_slice);
        }

        for service in self.services.values() {
            let endpoints = endpoints_by_service_uid
                .get(service.uid.as_str())
                .map_or(&[][..], Vec::as_slice);

            self.index_service(service, endpoints, &mut by_name);
        }

        self.by_name = by_name;
    }

    fn index_service(
        &self,
        service: &index::Service,
        endpoints: &[&index::EndpointSlice],
        by_name: &mut HashMap<LowerName, HashMap<RecordType, Vec<RData>>>,
    ) {
        let service_name = match utils::append_labels(
            &self.cluster_domain,
            &[&service.name, &service.namespace, "svc"],
        ) {
            Ok(service_name) => service_name,
            Err(e) => {
                warn!(
                    "failed to build the fqdn of service {}/{} ({}): {e}",
                    service.namespace, service.name, service.uid
                );
                return;
            }
        };

        match &service.entry {
            index::service::ServiceEntry::ClusterIpService { addresses, ports } => {
                by_name.insert(service_name.clone(), address_rdata(addresses));

                // SRV records point at the service itself and use the service
                // port.
                for port in ports {
                    match utils::append_labels(
                        &self.cluster_domain,
                        &[
                            &format!("_{}", port.name),
                            &format!("_{}", port.protocol),
                            &service.name,
                            &service.namespace,
                            "svc",
                        ],
                    ) {
                        Ok(srv_name) => {
                            by_name.insert(
                                srv_name,
                                HashMap::from([(
                                    RecordType::SRV,
                                    vec![RData::SRV(rdata::SRV::new(
                                        SRV_PRIORITY,
                                        SRV_WEIGHT,
                                        port.port,
                                        service_name.clone().into(),
                                    ))],
                                )]),
                            );
                        }
                        Err(e) => warn!(
                            "failed to build the srv name of service {}/{} ({}): {e}",
                            service.namespace, service.name, service.uid
                        ),
                    }
                }
            }
            index::service::ServiceEntry::HeadlessService => {
                self.index_headless(service, service_name, endpoints, by_name);
            }
            index::service::ServiceEntry::ExternalName { name: target } => {
                by_name.insert(service_name, cname_rdata(target));
            }
        }
    }

    fn index_headless(
        &self,
        service: &index::Service,
        service_name: LowerName,
        endpoints: &[&index::EndpointSlice],
        by_name: &mut HashMap<LowerName, HashMap<RecordType, Vec<RData>>>,
    ) {
        let mut service_rdata = HashMap::new();
        // SRV names are shared by all the endpoints of a service.
        let mut srv_by_name = HashMap::<LowerName, Vec<RData>>::new();

        for endpoint_slice in endpoints {
            for endpoint in &endpoint_slice.entry.endpoints {
                match endpoint {
                    index::endpoint_slice::EndpointSliceEndpoint::Kubernetes {
                        name: endpoint_name,
                        addresses,
                    } => {
                        merge_rdata(&mut service_rdata, address_rdata(addresses));

                        let endpoint_name_fqdn = match utils::append_labels(
                            &self.cluster_domain,
                            &[endpoint_name, &service.name, &service.namespace, "svc"],
                        ) {
                            Ok(name) => name,
                            Err(e) => {
                                warn!(
                                    "failed to build the fqdn of an endpoint of service {}/{} ({}): {e}",
                                    service.namespace, service.name, service.uid
                                );
                                continue;
                            }
                        };

                        merge_rdata(
                            by_name.entry(endpoint_name_fqdn.clone()).or_default(),
                            address_rdata(addresses),
                        );

                        // SRV records point at the endpoint and use the
                        // EndpointSlice port.
                        for (port_key, port) in &endpoint_slice.entry.ports {
                            if port_key.name.is_empty() {
                                continue;
                            }

                            if let Ok(srv_name) = utils::append_labels(
                                &self.cluster_domain,
                                &[
                                    &format!("_{}", port_key.name),
                                    &format!("_{}", port_key.protocol),
                                    &service.name,
                                    &service.namespace,
                                    "svc",
                                ],
                            ) {
                                srv_by_name.entry(srv_name).or_default().push(RData::SRV(
                                    rdata::SRV::new(
                                        SRV_PRIORITY,
                                        SRV_WEIGHT,
                                        *port,
                                        endpoint_name_fqdn.clone().into(),
                                    ),
                                ));
                            }
                        }
                    }
                    index::endpoint_slice::EndpointSliceEndpoint::External { addresses } => {
                        merge_rdata(&mut service_rdata, address_rdata(addresses));
                    }
                }
            }
        }

        // Insert the service name even without endpoints: an existing service
        // with no ready endpoint is NODATA, not NXDOMAIN.
        by_name.insert(service_name, service_rdata);

        for (srv_name, rdata) in srv_by_name {
            by_name.insert(srv_name, HashMap::from([(RecordType::SRV, rdata)]));
        }
    }

    #[must_use]
    pub fn get_rdata_by_name(&self, name: &LowerName) -> Option<&HashMap<RecordType, Vec<RData>>> {
        self.by_name.get(name)
    }
}

#[cfg(test)]
mod tests {
    use std::{
        net::{Ipv4Addr, Ipv6Addr},
        str::FromStr,
    };

    use hickory_server::proto::rr::{Name, RData, RecordType};

    use super::super::test_utils;
    use super::*;

    fn domain() -> LowerName {
        "cluster.local.".parse().unwrap()
    }

    fn ipv4(a: u8, b: u8, c: u8, d: u8) -> std::net::IpAddr {
        Ipv4Addr::new(a, b, c, d).into()
    }

    fn ipv6() -> std::net::IpAddr {
        Ipv6Addr::LOCALHOST.into()
    }

    #[test]
    fn cluster_ip_service_has_address_and_srv() {
        let mut ctx = Context::new(domain());

        ctx.add_svc(&test_utils::cluster_ip_service(
            "svc-uid",
            "default",
            "web",
            &["10.0.0.1", "::1"],
            vec![test_utils::service_port("http", "tcp", 8080)],
        ))
        .unwrap();
        ctx.rebuild_indexes();

        let rdata = ctx
            .get_rdata_by_name(&"web.default.svc.cluster.local.".parse().unwrap())
            .unwrap();
        assert_eq!(rdata[&RecordType::A].len(), 1);
        assert_eq!(rdata[&RecordType::AAAA].len(), 1);

        let rdata = ctx
            .get_rdata_by_name(&"_http._tcp.web.default.svc.cluster.local.".parse().unwrap())
            .unwrap();
        let RData::SRV(srv) = &rdata[&RecordType::SRV][0] else {
            panic!("expected an SRV record");
        };
        assert_eq!(srv.port, 8080);
        assert_eq!(
            srv.target,
            "web.default.svc.cluster.local.".parse().unwrap()
        );
    }

    #[test]
    fn headless_service_has_endpoint_records_and_srv() {
        let mut ctx = Context::new(domain());

        ctx.add_svc(&test_utils::headless_service("svc-uid", "default", "web"))
            .unwrap();
        ctx.add_eps(&test_utils::endpoint_slice(
            "eps-uid",
            "default",
            "web",
            "svc-uid",
            "IPv4",
            vec![test_utils::endpoint(&["10.0.0.2", "::1"], Some("pod-1"))],
            vec![test_utils::endpoint_port("http", "tcp", 8080)],
        ))
        .unwrap();
        ctx.rebuild_indexes();

        let rdata = ctx
            .get_rdata_by_name(&"web.default.svc.cluster.local.".parse().unwrap())
            .unwrap();
        assert_eq!(rdata[&RecordType::A].len(), 1);
        assert_eq!(rdata[&RecordType::AAAA].len(), 1);

        let rdata = ctx
            .get_rdata_by_name(&"pod-1.web.default.svc.cluster.local.".parse().unwrap())
            .unwrap();
        assert_eq!(rdata[&RecordType::A].len(), 1);
        assert_eq!(rdata[&RecordType::AAAA].len(), 1);

        let rdata = ctx
            .get_rdata_by_name(&"_http._tcp.web.default.svc.cluster.local.".parse().unwrap())
            .unwrap();
        let RData::SRV(srv) = &rdata[&RecordType::SRV][0] else {
            panic!("expected an SRV record");
        };
        assert_eq!(srv.port, 8080);
        assert_eq!(
            srv.target,
            Name::from_str("pod-1.web.default.svc.cluster.local.").unwrap()
        );
    }

    #[test]
    fn headless_service_without_endpoints_is_nodata() {
        let mut ctx = Context::new(domain());

        ctx.add_svc(&test_utils::headless_service("svc-uid", "default", "web"))
            .unwrap();
        ctx.rebuild_indexes();

        let rdata = ctx
            .get_rdata_by_name(&"web.default.svc.cluster.local.".parse().unwrap())
            .unwrap();
        assert!(rdata.is_empty());
    }

    #[test]
    fn external_endpoints_only_contribute_to_the_service_name() {
        let mut ctx = Context::new(domain());

        ctx.add_svc(&test_utils::headless_service("svc-uid", "default", "web"))
            .unwrap();
        ctx.add_eps(&test_utils::endpoint_slice(
            "eps-uid",
            "default",
            "web",
            "svc-uid",
            "IPv4",
            vec![test_utils::endpoint(&["192.0.2.1"], None)],
            vec![],
        ))
        .unwrap();
        ctx.rebuild_indexes();

        let rdata = ctx
            .get_rdata_by_name(&"web.default.svc.cluster.local.".parse().unwrap())
            .unwrap();
        assert_eq!(rdata[&RecordType::A].len(), 1);
    }

    #[test]
    fn external_name_service_is_a_cname() {
        let mut ctx = Context::new(domain());

        ctx.add_svc(&test_utils::external_name_service(
            "svc-uid",
            "default",
            "db",
            "db.example.com.",
        ))
        .unwrap();
        ctx.rebuild_indexes();

        let rdata = ctx
            .get_rdata_by_name(&"db.default.svc.cluster.local.".parse().unwrap())
            .unwrap();
        let RData::CNAME(cname) = &rdata[&RecordType::CNAME][0] else {
            panic!("expected a CNAME record");
        };
        assert_eq!(cname.0, "db.example.com.".parse().unwrap());
    }

    #[test]
    fn removing_an_endpoint_slice_updates_the_index() {
        let mut ctx = Context::new(domain());

        ctx.add_svc(&test_utils::headless_service("svc-uid", "default", "web"))
            .unwrap();

        let eps = test_utils::endpoint_slice(
            "eps-uid",
            "default",
            "web",
            "svc-uid",
            "IPv4",
            vec![test_utils::endpoint(&["10.0.0.2"], Some("pod-1"))],
            vec![],
        );
        ctx.add_eps(&eps).unwrap();
        ctx.rebuild_indexes();
        assert!(
            ctx.get_rdata_by_name(&"pod-1.web.default.svc.cluster.local.".parse().unwrap())
                .is_some()
        );

        ctx.remove_eps(&eps).unwrap();
        ctx.rebuild_indexes();

        assert!(
            ctx.get_rdata_by_name(&"pod-1.web.default.svc.cluster.local.".parse().unwrap())
                .is_none()
        );
        assert!(
            ctx.get_rdata_by_name(&"web.default.svc.cluster.local.".parse().unwrap())
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn endpoint_slices_owned_by_a_deleted_service_uid_are_not_reused() {
        let mut ctx = Context::new(domain());

        let old_service = test_utils::headless_service("old-svc-uid", "default", "web");
        ctx.add_svc(&old_service).unwrap();
        ctx.add_eps(&test_utils::endpoint_slice(
            "eps-uid",
            "default",
            "web",
            "old-svc-uid",
            "IPv4",
            vec![test_utils::endpoint(&["10.0.0.2"], Some("pod-1"))],
            vec![],
        ))
        .unwrap();
        ctx.rebuild_indexes();

        // The Service is recreated with the same name but a new UID. Its old
        // EndpointSlice must not be attached to the new object.
        ctx.remove_svc(&old_service).unwrap();
        ctx.add_svc(&test_utils::headless_service(
            "new-svc-uid",
            "default",
            "web",
        ))
        .unwrap();
        ctx.rebuild_indexes();

        assert!(
            ctx.get_rdata_by_name(&"pod-1.web.default.svc.cluster.local.".parse().unwrap())
                .is_none()
        );
        assert!(
            ctx.get_rdata_by_name(&"web.default.svc.cluster.local.".parse().unwrap())
                .unwrap()
                .is_empty()
        );
    }

    #[test]
    fn endpoint_slices_without_an_owner_are_rejected() {
        let mut ctx = Context::new(domain());
        let eps = k8s_openapi::api::discovery::v1::EndpointSlice {
            metadata: k8s_openapi::apimachinery::pkg::apis::meta::v1::ObjectMeta {
                uid: Some("eps-uid".to_owned()),
                namespace: Some("default".to_owned()),
                ..Default::default()
            },
            address_type: "IPv4".to_owned(),
            ..Default::default()
        };

        assert!(matches!(
            ctx.add_eps(&eps),
            Err(Error::MissingServiceOwnerReference)
        ));
    }

    #[test]
    fn cname_rdata_points_at_the_target() {
        let rdata = cname_rdata(&"db.example.com.".parse().unwrap());
        let RData::CNAME(cname) = &rdata[&RecordType::CNAME][0] else {
            panic!("expected a CNAME record");
        };
        assert_eq!(cname.0, "db.example.com.".parse().unwrap());
    }

    #[test]
    fn address_rdata_groups_by_record_type() {
        let rdata = address_rdata(&[ipv4(10, 0, 0, 1), ipv6()]);
        assert_eq!(rdata[&RecordType::A].len(), 1);
        assert_eq!(rdata[&RecordType::AAAA].len(), 1);
    }
}
