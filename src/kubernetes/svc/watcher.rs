use std::sync::Arc;

use futures::StreamExt;
use k8s_openapi::api::{core::v1::Service, discovery::v1::EndpointSlice};
use kube::{Api, Client, runtime::watcher};
use tokio::{sync::RwLock, task::JoinSet};
use tracing::error;

use super::{Error, context::Context};

pub struct Watcher {
    tasks: JoinSet<()>,
}

impl Watcher {
    pub fn new(client: Client, ctx: Arc<RwLock<Context>>) -> Self {
        let svc_api: Api<Service> = Api::all(client.clone());
        let svc_ctx = ctx.clone();
        let eps_api: Api<EndpointSlice> = Api::all(client);
        let eps_ctx = ctx;

        let mut tasks = JoinSet::new();

        tasks.spawn(async move {
            watcher(svc_api, watcher::Config::default())
                .for_each(async |event| {
                    let res = match event {
                        Ok(watcher::Event::Init) => {
                            // Only drop the raw Services: keep serving the
                            // previous index until `InitDone` rebuilds it.
                            svc_ctx.write().await.clear_services();
                            Ok(())
                        }
                        Ok(watcher::Event::InitApply(svc)) => svc_ctx.write().await.add_svc(&svc),
                        Ok(watcher::Event::InitDone) => {
                            svc_ctx.write().await.rebuild_indexes();
                            Ok(())
                        }
                        Ok(watcher::Event::Apply(svc)) => {
                            let mut ctx = svc_ctx.write().await;
                            let res = ctx.add_svc(&svc);
                            ctx.rebuild_indexes();
                            res
                        }
                        Ok(watcher::Event::Delete(svc)) => {
                            let mut ctx = svc_ctx.write().await;
                            let res = ctx.remove_svc(&svc);
                            ctx.rebuild_indexes();
                            res
                        }
                        Err(e) => Err(Error::K8SError(e)),
                    };

                    if let Err(e) = res {
                        error!("{e}");
                    }
                })
                .await;
        });

        tasks.spawn(async move {
            watcher(eps_api, watcher::Config::default())
                .for_each(async |event| {
                    let res = match event {
                        Ok(watcher::Event::Init) => {
                            eps_ctx.write().await.clear_endpoints();
                            Ok(())
                        }
                        Ok(watcher::Event::InitApply(eps)) => eps_ctx.write().await.add_eps(&eps),
                        Ok(watcher::Event::InitDone) => {
                            eps_ctx.write().await.rebuild_indexes();
                            Ok(())
                        }
                        Ok(watcher::Event::Apply(eps)) => {
                            let mut ctx = eps_ctx.write().await;
                            let res = ctx.add_eps(&eps);
                            ctx.rebuild_indexes();
                            res
                        }
                        Ok(watcher::Event::Delete(eps)) => {
                            let mut ctx = eps_ctx.write().await;
                            let res = ctx.remove_eps(&eps);
                            ctx.rebuild_indexes();
                            res
                        }
                        Err(e) => Err(Error::K8SError(e)),
                    };

                    if let Err(e) = res {
                        error!("{e}");
                    }
                })
                .await;
        });

        Self { tasks }
    }

    pub async fn run(&mut self) -> Result<(), Error> {
        if self.tasks.is_empty() {
            // Handle case where there are no lists. The server needs to keep
            // running.
            self.tasks.spawn(std::future::pending());
        }

        while let Some(res) = self.tasks.join_next().await {
            match res {
                Ok(()) => {}
                Err(e) => return Err(Error::TaskJoin(e)),
            }
        }

        Ok(())
    }
}

impl Drop for Watcher {
    fn drop(&mut self) {
        self.tasks.abort_all();
    }
}
