use std::sync::Arc;

use futures::StreamExt;
use kube::{Api, Client, runtime::watcher};
use tokio::{sync::RwLock, task::JoinSet};
use tracing::error;

use super::{DnsRecord, KubernetesCrdError, context::KubernetesCrdContext};

pub struct KubernetesCrdWatcher {
    tasks: JoinSet<()>,
}

impl KubernetesCrdWatcher {
    pub fn new(client: Client, ctx: Arc<RwLock<KubernetesCrdContext>>) -> Self {
        let api: Api<DnsRecord> = Api::all(client);

        let mut tasks = JoinSet::new();
        tasks.spawn(async move {
            watcher(api, watcher::Config::default())
                .for_each(async |event| {
                    let res = match event {
                        Ok(watcher::Event::Init) => {
                            ctx.write().await.clear_all();
                            Ok(())
                        }
                        Ok(watcher::Event::InitApply(cr)) => ctx.write().await.add_entry(&cr),
                        Ok(watcher::Event::InitDone) => {
                            ctx.write().await.rebuild_indexes();
                            Ok(())
                        }
                        Ok(watcher::Event::Apply(cr)) => {
                            let mut ctx = ctx.write().await;
                            let res = ctx.add_entry(&cr);
                            ctx.rebuild_indexes();
                            res
                        }
                        Ok(watcher::Event::Delete(cr)) => {
                            let mut ctx = ctx.write().await;
                            let res = ctx.remove_entry(&cr);
                            ctx.rebuild_indexes();
                            res
                        }
                        Err(e) => Err(KubernetesCrdError::K8SError(e)),
                    };

                    if let Err(e) = res {
                        error!("{e}");
                    }
                })
                .await;
        });

        Self { tasks }
    }

    pub async fn run(&mut self) -> Result<(), KubernetesCrdError> {
        self.tasks
            .join_next()
            .await
            .unwrap()
            .map_err(KubernetesCrdError::TaskJoin)
    }
}

impl Drop for KubernetesCrdWatcher {
    fn drop(&mut self) {
        self.tasks.abort_all();
    }
}
