use std::{collections::HashMap, net::IpAddr, sync::Arc};

use hickory_server::{
    dnssec::NxProofKind,
    proto::rr::{LowerName, Name, RData, RecordSet, RecordType},
    server::{Request, RequestInfo},
    zone_handler::{
        AuthLookup, AxfrPolicy, Catalog, LookupControlFlow, LookupOptions, Nsec3QueryInfo,
        ZoneHandler, ZoneType,
    },
};
use tokio::sync::RwLock;

use crate::{kubernetes::crd::context::KubernetesCrdContext, utils};

pub struct KubernetesCrdZoneHandler {
    origin: LowerName,
    catalog: Catalog,
    context: Arc<RwLock<KubernetesCrdContext>>,
}

impl KubernetesCrdZoneHandler {
    pub fn new(catalog: Catalog, context: Arc<RwLock<KubernetesCrdContext>>) -> Self {
        Self {
            origin: Name::root().into(),
            catalog,
            context,
        }
    }
}

#[async_trait::async_trait]
impl ZoneHandler for KubernetesCrdZoneHandler {
    fn zone_type(&self) -> ZoneType {
        ZoneType::Primary
    }

    fn axfr_policy(&self) -> AxfrPolicy {
        AxfrPolicy::Deny
    }

    fn origin(&self) -> &LowerName {
        &self.origin
    }

    async fn lookup(
        &self,
        query_name: &LowerName,
        query_type: RecordType,
        request_info: Option<&RequestInfo<'_>>,
        lookup_options: LookupOptions,
    ) -> LookupControlFlow<AuthLookup> {
        // Without a request there is no client to filter on: never serve a
        // record that the `clients:` field may have restricted (hickory only
        // omits the request info for its internal SOA/NS lookups).
        let Some(client_ip) = request_info.map(|ri| ri.src.ip()) else {
            return LookupControlFlow::Skip;
        };

        let ctx = self.context.read().await;

        let allowed = allowed_indexes(&ctx, query_name, &client_ip);
        if allowed.is_empty() {
            return LookupControlFlow::Skip;
        }

        // If no CNAME: answer directly.
        let Some((cname_rdata, current)) = cname_target(&ctx, &allowed) else {
            return terminal_lookup(&ctx, &allowed, query_name, query_type, lookup_options);
        };

        let result = utils::follow_cname_chain(
            query_name,
            current,
            lookup_options,
            cname_rdata,
            |current| {
                let allowed = allowed_indexes(&ctx, current, &client_ip);

                if allowed.is_empty() {
                    // Not a CRD name visible to this client: resolve it
                    // through the internal catalog.
                    return utils::CnameChainStep::External;
                }

                if let Some((rdata, next)) = cname_target(&ctx, &allowed) {
                    utils::CnameChainStep::Cname(rdata, next)
                } else {
                    utils::CnameChainStep::Terminal(terminal_lookup(
                        &ctx,
                        &allowed,
                        current,
                        query_type,
                        lookup_options,
                    ))
                }
            },
        );

        drop(ctx);

        match result {
            utils::CnameChainResult::Complete(lookup) => lookup,
            utils::CnameChainResult::External { target, lookups } => {
                utils::follow_external(&self.catalog, target, query_type, lookup_options, lookups)
                    .await
            }
        }
    }

    async fn search(
        &self,
        request: &Request,
        lookup_options: LookupOptions,
    ) -> utils::SearchResult {
        let query = utils::single_query(request);
        // `request_info()` only fails when the request doesn't carry exactly
        // one query, which `single_query` already ruled out.
        let request_info = request.request_info().ok();
        let lookup = self
            .lookup(
                query.name(),
                query.query_type(),
                request_info.as_ref(),
                lookup_options,
            )
            .await;

        (lookup, None)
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
        "k8s_crd_resolver"
    }
}

fn allowed_indexes(ctx: &KubernetesCrdContext, name: &LowerName, client_ip: &IpAddr) -> Vec<usize> {
    ctx.get_idx_by_name(name).map_or_default(|indexes| {
        indexes
            .iter()
            .copied()
            .filter(|i| {
                ctx.entries[*i]
                    .nets
                    .iter()
                    .any(|net| net.contains_host(client_ip))
            })
            .collect()
    })
}

/// Searches the allowed entries for a CNAME, returning its rdata and target.
fn cname_target(ctx: &KubernetesCrdContext, indexes: &[usize]) -> Option<(RData, LowerName)> {
    indexes.iter().find_map(|index| {
        utils::cname_target(&ctx.entries[*index].rdata)
            .map(|(rdata, target)| (rdata.clone(), target))
    })
}

/// Performs the non-CNAME lookup of the entries from the CRDs.
fn terminal_lookup(
    ctx: &KubernetesCrdContext,
    indexes: &[usize],
    name: &LowerName,
    query_type: RecordType,
    lookup_options: LookupOptions,
) -> LookupControlFlow<AuthLookup> {
    let mut records = HashMap::<RecordType, RecordSet>::new();

    for index in indexes {
        utils::add_record_sets(
            &mut records,
            name,
            &ctx.entries[*index].rdata,
            query_type,
            utils::TTL,
        );
    }

    utils::continue_with_recordsets(lookup_options, records.into_values(), [])
}

#[cfg(test)]
mod tests {
    use std::{
        collections::HashMap,
        net::{IpAddr, Ipv4Addr, SocketAddr},
        str::FromStr,
    };

    use hickory_server::{
        net::xfer::Protocol,
        proto::{
            op::{LowerQuery, MessageType, Metadata, OpCode, Query, ResponseCode},
            rr::{self, Name, RData, RecordType},
        },
        zone_handler::{LookupError, LookupOptions},
    };
    use tokio::sync::RwLock;

    use super::*;
    use crate::{kubernetes::crd::IndexableDnsRecord, utils::ipnet::IpNet};

    fn entry(uid: &str, fqdn: &str, rdata: HashMap<RecordType, Vec<RData>>) -> IndexableDnsRecord {
        IndexableDnsRecord {
            k8s_uid: uid.to_owned(),
            name: fqdn.parse().unwrap(),
            rdata,
            nets: vec![IpNet::unspecified()],
        }
    }

    fn cname(uid: &str, fqdn: &str, target: &str) -> IndexableDnsRecord {
        entry(
            uid,
            fqdn,
            HashMap::from([(
                RecordType::CNAME,
                vec![RData::CNAME(rr::rdata::CNAME(
                    Name::from_str(target).unwrap(),
                ))],
            )]),
        )
    }

    fn a_record(uid: &str, fqdn: &str, address: &str) -> IndexableDnsRecord {
        entry(
            uid,
            fqdn,
            HashMap::from([(
                RecordType::A,
                vec![RData::A(rr::rdata::A(address.parse().unwrap()))],
            )]),
        )
    }

    fn handler(entries: Vec<IndexableDnsRecord>) -> KubernetesCrdZoneHandler {
        let mut ctx = KubernetesCrdContext::default();
        ctx.entries.extend(entries);
        ctx.rebuild_indexes();

        KubernetesCrdZoneHandler::new(Catalog::new(), Arc::new(RwLock::new(ctx)))
    }

    async fn lookup_for(
        handler: &KubernetesCrdZoneHandler,
        fqdn: &str,
        query_type: RecordType,
    ) -> LookupControlFlow<AuthLookup> {
        handler
            .lookup(
                &fqdn.parse().unwrap(),
                query_type,
                Some(&RequestInfo::new(
                    SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 1),
                    Protocol::Udp,
                    &Metadata::new(0, MessageType::Query, OpCode::Query),
                    &LowerQuery::query(Query::new()),
                )),
                LookupOptions::default(),
            )
            .await
    }

    fn records(lookup: LookupControlFlow<AuthLookup>) -> Vec<rr::Record> {
        match lookup {
            LookupControlFlow::Continue(Ok(lookup)) | LookupControlFlow::Break(Ok(lookup)) => {
                lookup.iter().cloned().collect()
            }
            _ => panic!("expected an answer"),
        }
    }

    #[tokio::test]
    async fn crd_cname_chain_is_followed_to_the_end() {
        let handler = handler(vec![
            cname("a-uid", "a.example.com.", "b.example.com."),
            cname("b-uid", "b.example.com.", "c.example.com."),
            a_record("c-uid", "c.example.com.", "192.0.2.1"),
        ]);

        let records = records(lookup_for(&handler, "a.example.com.", RecordType::A).await);

        assert_eq!(
            records
                .iter()
                .filter(|record| record.record_type() == RecordType::CNAME)
                .count(),
            2
        );
        assert_eq!(
            records
                .iter()
                .filter(|record| record.record_type() == RecordType::A)
                .count(),
            1
        );
    }

    #[tokio::test]
    async fn crd_cname_loop_is_servfail() {
        let handler = handler(vec![
            cname("a-uid", "a.example.com.", "b.example.com."),
            cname("b-uid", "b.example.com.", "a.example.com."),
        ]);

        let result = lookup_for(&handler, "a.example.com.", RecordType::A).await;

        assert!(matches!(
            result,
            LookupControlFlow::Break(Err(LookupError::ResponseCode(ResponseCode::ServFail)))
        ));
    }

    #[tokio::test]
    async fn crd_cname_to_outside_name_falls_back_to_catalog() {
        let handler = handler(vec![cname(
            "a-uid",
            "a.example.com.",
            "external.example.net.",
        )]);

        let records = records(lookup_for(&handler, "a.example.com.", RecordType::A).await);

        assert_eq!(records.len(), 1);
        assert_eq!(records[0].record_type(), RecordType::CNAME);
    }

    #[tokio::test]
    async fn crd_cname_target_respects_client_filters() {
        let mut target = a_record("b-uid", "b.example.com.", "192.0.2.1");
        target.nets = vec![IpNet::try_from("10.0.0.0/8".to_owned()).unwrap()];

        let handler = handler(vec![
            cname("a-uid", "a.example.com.", "b.example.com."),
            target,
        ]);

        let records = records(lookup_for(&handler, "a.example.com.", RecordType::A).await);

        assert_eq!(records.len(), 1);
        assert_eq!(records[0].record_type(), RecordType::CNAME);
    }
}
