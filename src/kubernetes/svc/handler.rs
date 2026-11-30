use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};

use hickory_server::{
    dnssec::NxProofKind,
    proto::{
        op::ResponseCode,
        rr::{self, LowerName, Name, RData, RecordSet, RecordType},
    },
    server::{Request, RequestInfo},
    zone_handler::{
        AuthLookup, AxfrPolicy, Catalog, LookupControlFlow, LookupError, LookupOptions,
        Nsec3QueryInfo, ZoneHandler, ZoneType,
    },
};
use tokio::sync::RwLock;

use super::context::Context;
use crate::utils;

pub struct Handler {
    origin: LowerName,
    soa: RecordSet,
    /// It deliberately does not contain the SVC handler (or the CRD handler):
    /// in-zone targets are followed through the context, and out-of-zone
    /// targets go through the blocker/resolver. This keeps CNAME chasing free
    /// of recursion and client-specific CRD leakage.
    catalog: Catalog,
    context: Arc<RwLock<Context>>,
}

impl Handler {
    #[must_use]
    pub fn new(
        catalog: Catalog,
        context: Arc<RwLock<Context>>,
        k8s_domain: LowerName,
        k8s_namespace: &str,
        k8s_name: &str,
    ) -> Self {
        // The MNAME is the Service that fronts this DNS server, the RNAME is a
        // fixed administrative mailbox in the cluster domain.
        let rname = utils::append_labels(&k8s_domain, &["admin"]).unwrap();
        let mname = utils::append_labels(&k8s_domain, &[k8s_name, k8s_namespace, "svc"]).unwrap();

        let soa = rr::RData::SOA(rr::rdata::SOA::new(
            Name::from(mname),
            Name::from(rname),
            #[allow(clippy::inconsistent_digit_grouping)]
            2026_08_21_01, // Serial number (YYYYMMDDNN format)
            3600,    // Refresh: 1 hour
            1800,    // Retry: 30 minutes
            604_800, // Expire: 1 week
            300,     // Minimum / Negative Caching TTL: 5 minutes (300s)
        ));

        Self {
            soa: utils::new_record_set(k8s_domain.clone(), RecordType::SOA, utils::TTL, [soa]),
            origin: k8s_domain,
            catalog,
            context,
        }
    }
}

#[async_trait::async_trait]
impl ZoneHandler for Handler {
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
        _request_info: Option<&RequestInfo<'_>>,
        lookup_options: LookupOptions,
    ) -> LookupControlFlow<AuthLookup> {
        // Names outside the cluster domain are not ours.
        if !self.origin.zone_of(query_name) {
            return LookupControlFlow::Skip;
        }

        // The zone apex only has a SOA record.
        if query_name == &self.origin {
            return match query_type {
                RecordType::SOA | RecordType::ANY => {
                    utils::continue_with_recordsets(lookup_options, [self.soa.clone()], [])
                }
                _ => LookupControlFlow::Continue(Ok(AuthLookup::Empty)),
            };
        }

        let ctx = self.context.read().await;

        let Some(rdata_by_type) = ctx.get_rdata_by_name(query_name) else {
            // This handler owns the cluster domain, so an unknown name in it
            // does not exist. A `Skip` would let the catalog consult the next
            // zone handler and terminate in a SERVFAIL.
            return LookupControlFlow::Break(Err(LookupError::ResponseCode(
                ResponseCode::NXDomain,
            )));
        };

        // If no CNAME: answer directly.
        let Some((cname_rdata, current)) = utils::cname_target(rdata_by_type) else {
            return terminal_lookup(&ctx, query_name, rdata_by_type, query_type, lookup_options);
        };

        // Follow the whole chain: clients that do not chase CNAMEs themselves
        // (musl libc) need the terminal records in the same answer.
        let result = utils::follow_cname_chain(
            query_name,
            current,
            lookup_options,
            cname_rdata.clone(),
            |current| {
                if !self.origin.zone_of(current) {
                    return utils::CnameChainStep::External;
                }

                let Some(target_rdata) = ctx.get_rdata_by_name(current) else {
                    return utils::CnameChainStep::Missing;
                };

                if let Some((rdata, next)) = utils::cname_target(target_rdata) {
                    utils::CnameChainStep::Cname(rdata.clone(), next)
                } else {
                    utils::CnameChainStep::Terminal(terminal_lookup(
                        &ctx,
                        current,
                        target_rdata,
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
        let lookup = self
            .lookup(query.name(), query.query_type(), None, lookup_options)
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
        "k8s_svc_resolver"
    }
}

fn terminal_lookup(
    ctx: &Context,
    name: &LowerName,
    rdata_by_type: &HashMap<RecordType, Vec<RData>>,
    query_type: RecordType,
    lookup_options: LookupOptions,
) -> LookupControlFlow<AuthLookup> {
    let mut records = HashMap::<RecordType, RecordSet>::new();
    utils::add_record_sets(&mut records, name, rdata_by_type, query_type, utils::TTL);
    let additionals = srv_additionals(ctx, &records);
    utils::continue_with_recordsets(lookup_options, records.into_values(), additionals)
}

/// SRV answers are much more useful when the A/AAAA records of their targets
/// are in the additional section, as recommended by RFC 2782.
fn srv_additionals(
    ctx: &Context,
    records_by_type: &HashMap<RecordType, RecordSet>,
) -> Vec<RecordSet> {
    let Some(srv_records) = records_by_type.get(&RecordType::SRV) else {
        return Vec::new();
    };

    let mut additionals = Vec::new();
    let mut seen = HashSet::new();

    for record in srv_records.records_without_rrsigs() {
        let rr::RData::SRV(srv) = &record.data else {
            continue;
        };

        let target = LowerName::new(&srv.target);

        if !seen.insert(target.clone()) {
            continue;
        }

        let Some(target_rdata) = ctx.get_rdata_by_name(&target) else {
            continue;
        };

        for rtype in [RecordType::A, RecordType::AAAA] {
            if let Some(rdata) = target_rdata.get(&rtype) {
                additionals.push(utils::new_record_set(
                    target.clone(),
                    rtype,
                    utils::TTL,
                    rdata.iter().cloned(),
                ));
            }
        }
    }

    additionals
}

#[cfg(test)]
mod tests {
    use hickory_server::{
        proto::{
            op::ResponseCode,
            rr::{LowerName, Record, RecordType},
        },
        zone_handler::LookupError,
    };
    use tokio::sync::RwLock;

    use super::super::test_utils;
    use super::*;

    fn handler(ctx: Context) -> Handler {
        Handler::new(
            Catalog::new(),
            Arc::new(RwLock::new(ctx)),
            "cluster.local.".parse().unwrap(),
            "default",
            "kube-dns-rs",
        )
    }

    fn cluster_ip_service(ctx: &mut Context) {
        ctx.add_svc(&test_utils::cluster_ip_service(
            "web-uid",
            "default",
            "web",
            &["10.0.0.1", "::1"],
            vec![test_utils::service_port("http", "tcp", 8080)],
        ))
        .unwrap();
        ctx.rebuild_indexes();
    }

    async fn lookup(
        handler: &Handler,
        query_name: LowerName,
        query_type: RecordType,
    ) -> LookupControlFlow<AuthLookup> {
        handler
            .lookup(&query_name, query_type, None, LookupOptions::default())
            .await
    }

    fn answers(lookup: LookupControlFlow<AuthLookup>) -> Vec<Record> {
        match lookup {
            LookupControlFlow::Continue(Ok(lookup)) | LookupControlFlow::Break(Ok(lookup)) => {
                lookup.iter().cloned().collect()
            }
            _ => panic!("expected an answer"),
        }
    }

    #[tokio::test]
    async fn any_returns_every_record_type() {
        let mut ctx = Context::new("cluster.local.".parse().unwrap());
        cluster_ip_service(&mut ctx);

        let records = answers(
            lookup(
                &handler(ctx),
                "web.default.svc.cluster.local.".parse().unwrap(),
                RecordType::ANY,
            )
            .await,
        );

        let rtypes = records.iter().map(Record::record_type).collect::<Vec<_>>();
        assert!(rtypes.contains(&RecordType::A));
        assert!(rtypes.contains(&RecordType::AAAA));
    }

    #[tokio::test]
    async fn cname_is_returned_for_address_queries() {
        let mut ctx = Context::new("cluster.local.".parse().unwrap());
        ctx.add_svc(&test_utils::external_name_service(
            "db-uid",
            "default",
            "db",
            "db.example.com.",
        ))
        .unwrap();
        ctx.rebuild_indexes();

        let records = answers(
            lookup(
                &handler(ctx),
                "db.default.svc.cluster.local.".parse().unwrap(),
                RecordType::A,
            )
            .await,
        );

        assert_eq!(records.len(), 1);
        assert_eq!(records[0].record_type(), RecordType::CNAME);
    }

    #[tokio::test]
    async fn unknown_name_in_the_zone_is_nxdomain() {
        let ctx = Context::new("cluster.local.".parse().unwrap());

        let result = lookup(
            &handler(ctx),
            "missing.default.svc.cluster.local.".parse().unwrap(),
            RecordType::A,
        )
        .await;

        assert!(matches!(
            result,
            LookupControlFlow::Break(Err(LookupError::ResponseCode(ResponseCode::NXDomain)))
        ));
    }

    #[tokio::test]
    async fn apex_has_a_soa_record() {
        let ctx = Context::new("cluster.local.".parse().unwrap());

        let records = answers(
            lookup(
                &handler(ctx),
                "cluster.local.".parse().unwrap(),
                RecordType::SOA,
            )
            .await,
        );

        assert_eq!(records.len(), 1);
        assert_eq!(records[0].record_type(), RecordType::SOA);
    }

    #[tokio::test]
    async fn names_outside_the_zone_are_skipped() {
        let ctx = Context::new("cluster.local.".parse().unwrap());

        let result = lookup(
            &handler(ctx),
            "example.com.".parse().unwrap(),
            RecordType::A,
        )
        .await;

        assert!(matches!(result, LookupControlFlow::Skip));
    }

    #[tokio::test]
    async fn srv_answers_include_address_additionals() {
        let mut ctx = Context::new("cluster.local.".parse().unwrap());
        ctx.add_svc(&test_utils::headless_service("web-uid", "default", "web"))
            .unwrap();
        ctx.add_eps(&test_utils::endpoint_slice(
            "web-abc-uid",
            "default",
            "web",
            "web-uid",
            "IPv4",
            vec![test_utils::endpoint(&["10.0.0.2"], Some("pod-1"))],
            vec![test_utils::endpoint_port("http", "tcp", 8080)],
        ))
        .unwrap();
        ctx.rebuild_indexes();

        let result = lookup(
            &handler(ctx),
            "_http._tcp.web.default.svc.cluster.local.".parse().unwrap(),
            RecordType::SRV,
        )
        .await;

        let LookupControlFlow::Continue(Ok(AuthLookup::Records {
            answers,
            additionals,
        })) = result
        else {
            panic!("expected an SRV answer");
        };

        assert_eq!(
            answers.iter().next().unwrap().record_type(),
            RecordType::SRV
        );

        let additionals = additionals.expect("SRV targets must have A/AAAA additionals");
        assert_eq!(
            additionals.iter().next().unwrap().record_type(),
            RecordType::A
        );
    }

    #[tokio::test]
    async fn in_zone_cname_chain_is_chased() {
        let mut ctx = Context::new("cluster.local.".parse().unwrap());
        cluster_ip_service(&mut ctx);
        ctx.add_svc(&test_utils::external_name_service(
            "alias-uid",
            "default",
            "alias",
            "web.default.svc.cluster.local.",
        ))
        .unwrap();
        ctx.rebuild_indexes();

        let records = answers(
            lookup(
                &handler(ctx),
                "alias.default.svc.cluster.local.".parse().unwrap(),
                RecordType::A,
            )
            .await,
        );

        let rtypes = records.iter().map(Record::record_type).collect::<Vec<_>>();
        assert!(rtypes.contains(&RecordType::CNAME));
        assert!(rtypes.contains(&RecordType::A));
    }

    #[tokio::test]
    async fn cname_loops_are_servfail() {
        let mut ctx = Context::new("cluster.local.".parse().unwrap());
        ctx.add_svc(&test_utils::external_name_service(
            "a-uid",
            "default",
            "a",
            "b.default.svc.cluster.local.",
        ))
        .unwrap();
        ctx.add_svc(&test_utils::external_name_service(
            "b-uid",
            "default",
            "b",
            "a.default.svc.cluster.local.",
        ))
        .unwrap();
        ctx.rebuild_indexes();

        let result = lookup(
            &handler(ctx),
            "a.default.svc.cluster.local.".parse().unwrap(),
            RecordType::A,
        )
        .await;

        assert!(matches!(
            result,
            LookupControlFlow::Break(Err(LookupError::ResponseCode(ResponseCode::ServFail)))
        ));
    }
}
