use std::{borrow::Cow, net::IpAddr, sync::Arc};

use hickory_server::{
    dnssec::NxProofKind,
    proto::rr::{self, LowerName, RecordSet, RecordType, TSigResponseContext},
    server::{Request, RequestInfo},
    zone_handler::{
        AuthLookup, AxfrPolicy, LookupControlFlow, LookupOptions, Nsec3QueryInfo, ZoneHandler,
        ZoneType,
    },
};
use tokio::sync::RwLock;

use super::context::ServiceEntry;
use super::context::{EndpointSliceEndpoint, KubernetesSvcContext};
use crate::utils;

const TTL: u32 = 30;

pub struct KubernetesSvcZoneHandler {
    context: Arc<RwLock<KubernetesSvcContext>>,
    cluster_domain: LowerName,
}

impl KubernetesSvcZoneHandler {
    pub const fn new(
        cluster_domain: LowerName,
        context: Arc<RwLock<KubernetesSvcContext>>,
    ) -> Self {
        Self {
            context,
            cluster_domain,
        }
    }
}

#[async_trait::async_trait]
impl ZoneHandler for KubernetesSvcZoneHandler {
    fn zone_type(&self) -> ZoneType {
        ZoneType::Primary
    }

    fn axfr_policy(&self) -> AxfrPolicy {
        AxfrPolicy::Deny
    }

    fn origin(&self) -> &LowerName {
        &self.cluster_domain
    }

    async fn lookup(
        &self,
        query_name: &LowerName,
        query_type: RecordType,
        _request_info: Option<&RequestInfo<'_>>,
        lookup_options: LookupOptions,
    ) -> LookupControlFlow<AuthLookup> {
        let labels = utils::name_to_path(query_name);

        // Remove the cluster domain part + "svc" to use the separated labels on
        // the match block.
        let Some((pre, labels)) = labels.split_at_checked((self.origin().num_labels() + 1).into())
        else {
            return LookupControlFlow::Skip;
        };

        // Check that the start of the address was the cluster domain, and that
        // it is immediately followed by "svc".
        if utils::name_to_path(&self.cluster_domain) != pre[..pre.len() - 1]
            || pre.last() != Some(&Cow::Borrowed("svc"))
        {
            return LookupControlFlow::Skip;
        }

        let lock = self.context.read().await;

        let targets: Vec<&Vec<IpAddr>> = match labels {
            [svc_ns, svc_name, k8s_name] => {
                let endpointslices = lock.get_epss(svc_ns, svc_name);

                endpointslices
                    .iter()
                    .flat_map(|eps| {
                        eps.endpoints.iter().filter_map(|ep| match ep {
                            EndpointSliceEndpoint::Kubernetes { name, addresses } => {
                                if k8s_name == name {
                                    Some(addresses)
                                } else {
                                    None
                                }
                            }
                            EndpointSliceEndpoint::External { .. } => None,
                        })
                    })
                    .collect()
            }
            // ([port_name, protocol_name, svc_name, svc_ns, ..], RecordType::SRV) => {
            //     // return port
            //     // and A + AAAA records of the service
            // }
            //
            // ([svc_name, svc_ns, ..], RecordType::SRV) => {
            //     // return all ports
            //     // or endpoint slice ports if clusterip none
            // }
            [svc_ns, svc_name] => {
                let service = lock.get_svc(svc_ns, svc_name);

                match service {
                    Some(ServiceEntry::ClusterIpService { addresses, .. }) => vec![addresses],
                    Some(ServiceEntry::HeadlessService) => {
                        let endpointslices = lock.get_epss(svc_ns, svc_name);

                        endpointslices
                            .iter()
                            .flat_map(|eps| {
                                eps.endpoints
                                    .iter()
                                    .map(EndpointSliceEndpoint::addresses)
                                    .collect::<Vec<_>>()
                            })
                            .collect()
                    }
                    _ => vec![],
                }
            }
            _ => vec![],
        };

        let mut record_set = None;

        match query_type {
            RecordType::A => {
                record_set = utils::new_a_record_set(
                    query_name,
                    targets
                        .clone()
                        .into_iter()
                        .flatten()
                        .filter_map(|ip| match ip {
                            IpAddr::V4(ipv4_addr) => Some(*ipv4_addr),
                            IpAddr::V6(_) => None,
                        }),
                    TTL,
                );
            }
            RecordType::AAAA => {
                record_set = utils::new_aaaa_record_set(
                    query_name,
                    targets
                        .clone()
                        .into_iter()
                        .flatten()
                        .filter_map(|ip| match ip {
                            IpAddr::V4(_) => None,
                            IpAddr::V6(ipv6_addr) => Some(*ipv6_addr),
                        }),
                    TTL,
                );
            }
            RecordType::SOA => {
                // Primary Name Server (MNAME) and Admin Email (RNAME - replace @ with .)
                let mname = self
                    .cluster_domain
                    .prepend_label("svc")
                    .unwrap()
                    .prepend_label("kube-dns-rs")
                    .unwrap()
                    .prepend_label("kube-dns-rs")
                    .unwrap();

                let rname = self.cluster_domain.prepend_label("admin").unwrap();

                let soa_rdata = rr::RData::SOA(rr::rdata::SOA::new(
                    mname,
                    rname,
                    2026_08_21_01, // Serial number (YYYYMMDDNN format)
                    3600,          // Refresh: 1 hour
                    1800,          // Retry: 30 minutes
                    604_800,       // Expire: 1 week
                    300,           // Minimum / Negative Caching TTL: 5 minutes (300s)
                ));

                let mut rs =
                    RecordSet::with_ttl(self.cluster_domain.clone().into(), RecordType::SOA, TTL);
                rs.add_rdata(soa_rdata);

                record_set = Some(rs);
            }
            _ => {}
        }

        if let Some(record_set) = record_set {
            utils::continue_with_recordset(lookup_options, vec![record_set], None)
        } else if targets.is_empty() {
            // Zone doesn't exist.
            return utils::break_with_nxdomain();
        } else {
            // Zone exists (there are targets), but not for the specified Rtype.
            LookupControlFlow::Continue(Ok(AuthLookup::Empty))
        }
    }

    async fn search(
        &self,
        request: &Request,
        lookup_options: LookupOptions,
    ) -> (LookupControlFlow<AuthLookup>, Option<TSigResponseContext>) {
        let query = match utils::single_query(request) {
            Ok(query) => query,
            Err(response) => return response,
        };

        let result = self
            .lookup(query.name(), query.query_type(), None, lookup_options)
            .await;

        // This handler owns the cluster domain zone, so a name in it that is not
        // a `<name>.<namespace>.svc.<cluster-domain>` name does not exist. A
        // `Skip` would let the catalog fall through to the next zone handler,
        // terminating in a SERVFAIL.
        (
            match result {
                LookupControlFlow::Skip => utils::break_with_nxdomain(),
                result => result,
            },
            None,
        )
    }

    async fn nsec_records(&self, _: &LowerName, _: LookupOptions) -> LookupControlFlow<AuthLookup> {
        LookupControlFlow::Skip
    }

    async fn nsec3_records(
        &self,
        _: Nsec3QueryInfo<'_>,
        _: LookupOptions,
    ) -> LookupControlFlow<AuthLookup> {
        LookupControlFlow::Skip
    }

    fn nx_proof_kind(&self) -> Option<&NxProofKind> {
        None
    }

    fn metrics_label(&self) -> &'static str {
        "k8s_svc_resolver"
    }
}
