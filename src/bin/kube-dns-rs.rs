use std::sync::Arc;

use clap::Parser;
use hickory_server::{proto::rr::Name, zone_handler::Catalog};

use rustls::ClientConfig;
use tokio::sync::RwLock;

use kube_dns_rs::{
    args::Args,
    blocker::{context::BlockerContext, handler::BlockerZoneHandler, refresher::BlockerRefresher},
    init,
    kubernetes::{
        crd::{
            context::KubernetesCrdContext, handler::KubernetesCrdZoneHandler,
            watcher::KubernetesCrdWatcher,
        },
        svc,
    },
    resolver,
    settings::Settings,
};

async fn start_blocker(
    settings: &Settings,
    tls_client: ClientConfig,
    resolver_handler: Arc<resolver::Handler>,
) -> Result<(BlockerZoneHandler, BlockerRefresher), init::Error> {
    let ctx: Arc<RwLock<BlockerContext>> = Arc::default();
    let mut refresher =
        BlockerRefresher::new(ctx.clone(), tls_client, resolver_handler.resolver.clone());

    for block_list_url in &settings.blocker.blocklist_urls {
        refresher
            .add_block_list(block_list_url)
            .await
            .map_err(init::Error::DownloadList)?;
    }

    for allow_list_url in &settings.blocker.allowlist_urls {
        refresher
            .add_allow_list(allow_list_url)
            .await
            .map_err(init::Error::DownloadList)?;
    }

    let handler = BlockerZoneHandler::new(ctx);

    Ok((handler, refresher))
}

fn start_k8s_svc(
    settings: &Settings,
    k8s_client: kube::Client,
    blocker_handler: Arc<BlockerZoneHandler>,
    resolver_handler: Arc<resolver::Handler>,
) -> (svc::Handler, svc::Watcher) {
    let k8s_domain = settings.kubernetes.cluster_domain.clone();
    let ctx = Arc::new(RwLock::new(svc::Context::new(k8s_domain.clone())));

    let watcher = svc::Watcher::new(k8s_client, ctx.clone());

    let mut catalog = Catalog::new();
    catalog.upsert(Name::root().into(), vec![blocker_handler, resolver_handler]);

    let handler = svc::Handler::new(
        catalog,
        ctx,
        k8s_domain,
        &settings.kubernetes.dns_service.namespace,
        &settings.kubernetes.dns_service.name,
    );

    (handler, watcher)
}

fn start_k8s_crd(
    settings: &Settings,
    k8s_client: kube::Client,
    blocker_handler: Arc<BlockerZoneHandler>,
    resolver_handler: Arc<resolver::Handler>,
    k8s_svc_handler: Arc<svc::Handler>,
) -> (KubernetesCrdZoneHandler, KubernetesCrdWatcher) {
    let mut catalog = Catalog::new();
    catalog.upsert(Name::root().into(), vec![blocker_handler, resolver_handler]);
    let k8s_domain = settings.kubernetes.cluster_domain.clone();
    catalog.upsert(k8s_domain.clone(), vec![k8s_svc_handler]);

    let ctx: Arc<RwLock<KubernetesCrdContext>> = Arc::default();
    let watcher = KubernetesCrdWatcher::new(k8s_client, ctx.clone());
    let handler = KubernetesCrdZoneHandler::new(catalog, ctx);

    (handler, watcher)
}

async fn run() -> Result<(), init::Error> {
    init::start_logger();

    rustls::crypto::aws_lc_rs::default_provider()
        .install_default()
        .unwrap();
    let tls_root_store =
        rustls::RootCertStore::from_iter(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    let tls_client = rustls::ClientConfig::builder()
        .with_root_certificates(tls_root_store)
        .with_no_client_auth();

    let args = Args::parse();

    let settings = init::load_settings(&args.config)?;
    let k8s_client = init::load_kubernetes().await?;

    let resolver_handler = Arc::new(resolver::Handler::new(
        &settings.upstreams,
        tls_client.clone(),
    ));

    let (blocker_handler, mut blocker_refresher) =
        start_blocker(&settings, tls_client, resolver_handler.clone()).await?;
    let blocker_handler = Arc::new(blocker_handler);

    let (k8s_svc_handler, mut k8s_svc_watcher) = start_k8s_svc(
        &settings,
        k8s_client.clone(),
        blocker_handler.clone(),
        resolver_handler.clone(),
    );
    let k8s_svc_handler = Arc::new(k8s_svc_handler);

    let (k8s_crd_handler, mut k8s_crd_watcher) = start_k8s_crd(
        &settings,
        k8s_client.clone(),
        blocker_handler.clone(),
        resolver_handler.clone(),
        k8s_svc_handler.clone(),
    );
    let k8s_crd_handler = Arc::new(k8s_crd_handler);

    let mut catalog = Catalog::new();
    catalog.upsert(
        Name::root().into(),
        vec![k8s_crd_handler, blocker_handler, resolver_handler],
    );
    catalog.upsert(settings.kubernetes.cluster_domain, vec![k8s_svc_handler]);

    let mut server = hickory_server::Server::new(catalog);
    init::bind_listeners(&mut server, &settings.listeners).await?;

    tokio::select! {
        _ = blocker_refresher.run() =>(),
        _ = k8s_crd_watcher.run() => (),
        _ = k8s_svc_watcher.run() => (),
        _ = tokio::signal::ctrl_c() => ()
    };

    tracing::warn!("shutting down");
    server.shutdown_gracefully().await.unwrap();

    Ok(())
}

#[tokio::main]
async fn main() {
    if let Err(e) = run().await {
        tracing::error!("{e}");
    }
}
