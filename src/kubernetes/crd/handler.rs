use std::{
    collections::{HashMap, HashSet},
    sync::Arc,
};

use futures::future::join_all;
use hickory_server::{
    dnssec::NxProofKind,
    proto::{
        op::{Message, ResponseCode},
        rr::{self, LowerName, Name, RData, Record, RecordType, TSigResponseContext},
    },
    server::{Request, RequestInfo},
    zone_handler::{
        AuthLookup, AxfrPolicy, Catalog, LookupControlFlow, LookupError, LookupOptions,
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
        let lock = self.context.read().await;

        let labels_idx = lock.get_idx_by_name(query_name);
        if labels_idx.is_empty() {
            return LookupControlFlow::Skip;
        }

        // Without a request there is no client to filter on: never serve a
        // record that the `clients:` field may have restricted (hickory only
        // omits the request info for its internal SOA/NS lookups).
        let Some(client_ip) = request_info.map(|request_info| request_info.src.ip()) else {
            return LookupControlFlow::Skip;
        };

        let net_idx = lock.get_idx_by_client_ip(&client_ip);
        let allowed_idx: HashSet<_> = labels_idx.intersection(&net_idx).copied().collect();
        if allowed_idx.is_empty() {
            return LookupControlFlow::Break(Ok(AuthLookup::Empty));
        }

        let rtype_idx = lock.get_idx_by_rtype(query_type);
        let mut final_set = HashSet::new();
        for i in allowed_idx {
            let entry = &lock.entries[i];
            if let Some(rdata) = entry
                .rdata
                .get(&RecordType::CNAME)
                .and_then(|rdata| rdata.first())
            {
                let record = Record::from_rdata(query_name.into(), TTL, rdata.clone());
                let mut message = Message::query().into_response();
                message.add_answer(record);
                let initial_lookup = LookupControlFlow::Continue(Ok(AuthLookup::Response(message)));

                let RData::CNAME(rr::rdata::CNAME(name)) = rdata else {
                    return LookupControlFlow::Break(Err(LookupError::ResponseCode(
                        ResponseCode::ServFail,
                    )));
                };

                let mut name: LowerName = name.into();
                name.set_fqdn(true);
                let zone_handlers = self.catalog.find(&name);

                let mut lookups = vec![initial_lookup];

                if let Some(zh) = zone_handlers {
                    let pending_lookups = zh
                        .iter()
                        .map(|zh| zh.lookup(&name, query_type, request_info, lookup_options));

                    lookups.extend(join_all(pending_lookups).await);
                }

                return utils::merge_lookups(lookups);
            }

            if query_type != RecordType::ANY && !rtype_idx.contains(&i) {
                continue;
            }

            final_set.insert(i);
        }

        let mut final_by_rname_rtype = HashMap::<(Name, RecordType), Vec<Record>>::new();
        for i in final_set {
            let entry = &lock.entries[i];

            for d in entry
                .rdata
                .iter()
                .filter(|d| query_type == RecordType::ANY || *d.0 == query_type)
            {
                final_by_rname_rtype
                    .entry((entry.name.clone().into(), *d.0))
                    .and_modify(|v| {
                        v.extend(d.1.iter().cloned().map(|rdata| {
                            Record::from_rdata(query_name.clone().into(), TTL, rdata)
                        }));
                    })
                    .or_insert_with(|| {
                        d.1.iter()
                            .cloned()
                            .map(|rdata| Record::from_rdata(query_name.clone().into(), TTL, rdata))
                            .collect()
                    });
            }
        }

        // A `Message` and not an `AuthLookup::Resolved`: this handler is in a
        // primary zone, and the catalog's authoritative response builder only
        // re-emits the answer and additional sections of a lookup. Only
        // `ZoneType::External` handlers (the resolver) need `Resolved` to keep
        // the authority section.
        let mut message = Message::query().into_response();
        message.add_answers(final_by_rname_rtype.into_values().flatten());
        LookupControlFlow::Continue(Ok(AuthLookup::Response(message)))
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

        // `request_info()` only fails when the request doesn't carry exactly
        // one query, which `single_query` already ruled out.
        let request_info = request.request_info().ok();

        (
            self.lookup(
                query.name(),
                query.query_type(),
                request_info.as_ref(),
                lookup_options,
            )
            .await,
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
        "k8s_crd_resolver"
    }
}
