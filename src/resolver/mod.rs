use std::sync::Arc;

use hickory_resolver::{
    Resolver,
    config::{ResolveHosts, ResolverConfig, ResolverOpts},
};
use hickory_server::{
    dnssec::NxProofKind,
    net::runtime::TokioRuntimeProvider,
    proto::rr::{LowerName, Name, RecordType},
    server::{Request, RequestInfo},
    zone_handler::{
        AuthLookup, AxfrPolicy, LookupControlFlow, LookupError, LookupOptions, Nsec3QueryInfo,
        ZoneHandler, ZoneType,
    },
};

use crate::{init, settings::UpstreamSettings, utils};

pub struct Handler {
    origin: LowerName,
    pub resolver: Arc<Resolver<TokioRuntimeProvider>>,
}

impl Handler {
    #[must_use]
    pub fn new(upstream_settings: &UpstreamSettings, tls_client: rustls::ClientConfig) -> Self {
        let upstreams = init::configure_upstreams(&upstream_settings.servers);
        let config = ResolverConfig::from_parts(None, Vec::new(), upstreams);

        let mut options = ResolverOpts::default();
        // TODO: set to 0 to disable the inner cache when we implement our own.
        options.cache_size = 500;
        options.use_hosts_file = ResolveHosts::Never;
        options.validate = true; // Validate using hickory default trust anchors.
        options.attempts = upstream_settings.attempts;
        options.ip_strategy = upstream_settings.ip_strategy;
        options.server_ordering_strategy = upstream_settings.ordering_strategy;

        let resolver = Resolver::builder_with_config(config, TokioRuntimeProvider::new())
            .with_options(options)
            .with_tls_config(tls_client)
            .build()
            .unwrap();

        Self {
            origin: Name::root().into(),
            resolver: Arc::new(resolver),
        }
    }
}

#[async_trait::async_trait]
impl ZoneHandler for Handler {
    fn zone_type(&self) -> ZoneType {
        ZoneType::External
    }

    fn axfr_policy(&self) -> AxfrPolicy {
        AxfrPolicy::Deny
    }

    fn can_validate_dnssec(&self) -> bool {
        true
    }

    fn origin(&self) -> &LowerName {
        &self.origin
    }

    async fn lookup(
        &self,
        name: &LowerName,
        rtype: RecordType,
        _request_info: Option<&RequestInfo<'_>>,
        _lookup_options: LookupOptions,
    ) -> LookupControlFlow<AuthLookup> {
        // The `Lookup` is handed back untouched: `AuthLookup::Resolved` is the
        // only variant for which the catalog keeps the answer, authority and
        // additional sections (with their upstream TTLs) intact.
        match self.resolver.lookup(name, rtype).await {
            Ok(lookup) => LookupControlFlow::Continue(Ok(AuthLookup::Resolved(lookup))),
            Err(e) => LookupControlFlow::Break(Err(LookupError::NetError(e))),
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
        "upstream_resolver"
    }
}
