use std::{collections::HashMap, sync::Arc};

use hickory_server::{
    dnssec::NxProofKind,
    proto::rr::{self, LowerName, Name, RData, Record, RecordSet, RecordType},
    server::{Request, RequestInfo},
    zone_handler::{
        AuthLookup, AxfrPolicy, Catalog, LookupControlFlow, LookupOptions, LookupRecords,
        Nsec3QueryInfo, ZoneHandler, ZoneType,
    },
};
use tokio::sync::RwLock;

use crate::{kubernetes::crd::context::KubernetesCrdContext, utils};

const TTL: u32 = 30;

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

        // Return immediately if there are no records for the query_name.
        let Some(name_idx) = ctx.get_idx_by_name(query_name) else {
            return LookupControlFlow::Skip;
        };

        let mut allowed_idx = name_idx
            .iter()
            .copied()
            .filter(|i| {
                let entry = &ctx.entries[*i];
                entry.nets.iter().any(|n| n.contains_host(&client_ip))
            })
            .peekable();

        // If the zone contains record, but the client wasn't in the list of
        // those allowed to accesss, then we pass the query to upstreams
        // transparently.
        if allowed_idx.peek().is_none() {
            return LookupControlFlow::Skip;
        }

        let mut records_by_type = HashMap::<RecordType, RecordSet>::new();

        for i in allowed_idx {
            let entry = &ctx.entries[i];

            // If the entry has a CNAME record, then we must return it and
            // nothing else.
            if let Some(rdata) = entry
                .rdata
                .get(&RecordType::CNAME)
                .and_then(|rdata| rdata.first())
            {
                let record = Record::from_rdata(query_name.into(), TTL, rdata.clone());

                let initial_lookup = LookupControlFlow::Continue(Ok(AuthLookup::answers(
                    LookupRecords::Section(vec![record]),
                    None,
                )));

                let RData::CNAME(rr::rdata::CNAME(name)) = rdata else {
                    unreachable!("if rtype is CNAME then the rdata inside must be CNAME");
                };

                let mut name: LowerName = name.into();
                name.set_fqdn(true);
                let zone_handlers = self.catalog.find(&name);

                let mut lookups = vec![initial_lookup];

                // Drop the lock before iterating over all the CNAMEs.
                drop(ctx);

                if let Some(zhs) = zone_handlers {
                    // We need to lookup sequentially so that if the blocker handler returns NXDOMAIN we don't
                    // wastefully query the upstream resolver.
                    for zh in zhs {
                        let lookup = zh
                            .lookup(&name, query_type, request_info, lookup_options)
                            .await;

                        let is_break = lookup.is_break();
                        lookups.push(lookup);

                        if is_break {
                            break;
                        }
                    }
                }

                return utils::merge_lookups(lookups);
            }

            for e in entry
                .rdata
                .iter()
                .filter(|d| query_type == RecordType::ANY || *d.0 == query_type)
            {
                records_by_type
                    .entry(*e.0)
                    .and_modify(|v| {
                        utils::add_rdata_to_record_set(v, e.1.iter().cloned());
                    })
                    .or_insert_with(|| {
                        utils::new_record_set(query_name, *e.0, TTL, e.1.iter().cloned())
                    });
            }
        }

        LookupControlFlow::Continue(Ok(AuthLookup::answers(
            LookupRecords::many(
                lookup_options,
                records_by_type.into_values().map(Arc::new).collect(),
            ),
            None,
        )))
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
