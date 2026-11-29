use std::sync::Arc;

use hickory_server::{
    dnssec::NxProofKind,
    proto::rr::{LowerName, Name, RecordType, TSigResponseContext},
    server::{Request, RequestInfo},
    zone_handler::{
        AuthLookup, AxfrPolicy, LookupControlFlow, LookupOptions, Nsec3QueryInfo, ZoneHandler,
        ZoneType,
    },
};
use tokio::sync::RwLock;
use tracing::info;

use super::context::{BlockerContext, ListType};
use crate::utils;

pub struct BlockerZoneHandler {
    origin: LowerName,
    context: Arc<RwLock<BlockerContext>>,
}

impl BlockerZoneHandler {
    #[must_use]
    pub fn new(context: Arc<RwLock<BlockerContext>>) -> Self {
        Self {
            origin: Name::root().into(),
            context,
        }
    }
}

#[async_trait::async_trait]
impl ZoneHandler for BlockerZoneHandler {
    fn zone_type(&self) -> ZoneType {
        ZoneType::External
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
        _lookup_options: LookupOptions,
    ) -> LookupControlFlow<AuthLookup> {
        let context = self.context.read().await;
        let lookup = context.lookup(query_name);

        if let Some((urls, name, list_type)) = lookup
            && list_type == ListType::Block
        {
            info!(
                "query {} for {} blocked ({}) by {:?}",
                query_type, query_name, name, urls
            );
            return utils::break_with_nxdomain();
        }

        return LookupControlFlow::Skip;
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

        (
            self.lookup(query.name(), query.query_type(), None, lookup_options)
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
        "blocker_resolver"
    }
}
