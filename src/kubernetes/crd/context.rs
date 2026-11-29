use std::collections::{HashMap, HashSet};

use hickory_server::proto::rr::LowerName;
use kube::ResourceExt;
use tracing::debug;

use crate::kubernetes::crd::{DnsRecord, IndexableDnsRecord, KubernetesCrdError};

#[derive(Default)]
pub struct KubernetesCrdContext {
    pub entries: Vec<IndexableDnsRecord>,
    by_k8s_ref: HashMap<String, usize>,
    by_name: HashMap<LowerName, HashSet<usize>>,
}

impl KubernetesCrdContext {
    pub fn add_entry(&mut self, record: &DnsRecord) -> Result<(), KubernetesCrdError> {
        let indexable = IndexableDnsRecord::try_from(record)?;
        let k8s_uid = indexable.k8s_uid.clone();

        let idx = self.get_idx_by_k8s_uid(&k8s_uid);
        if let Some(idx) = idx {
            self.entries.swap_remove(*idx);
        }

        self.entries.push(indexable);

        debug!("added new record from CRD {k8s_uid}");
        Ok(())
    }

    pub fn remove_entry(&mut self, record: &DnsRecord) -> Result<(), KubernetesCrdError> {
        let k8s_uid = record.uid().ok_or(KubernetesCrdError::MissingUID)?;
        let idx = self.get_idx_by_k8s_uid(&k8s_uid);
        if let Some(idx) = idx {
            self.entries.swap_remove(*idx);
            debug!("removed record from CRD {k8s_uid}");
        }
        Ok(())
    }

    pub fn clear(&mut self) {
        self.entries.clear();
        self.clear_indexes();
    }

    fn clear_indexes(&mut self) {
        self.by_k8s_ref.clear();
        self.by_name.clear();
    }

    pub fn rebuild_indexes(&mut self) {
        self.clear_indexes();

        for (idx, record) in self.entries.iter().enumerate() {
            self.by_k8s_ref.insert(record.k8s_uid.clone(), idx);
            self.by_name
                .entry(record.name.clone())
                .or_default()
                .insert(idx);
        }
    }

    /// Get index that was created by a specific kubernetes CRD.
    #[must_use]
    fn get_idx_by_k8s_uid(&self, k8s_ref: &str) -> Option<&usize> {
        self.by_k8s_ref.get(k8s_ref)
    }

    /// Get all records defined for a specific name.
    #[must_use]
    pub fn get_idx_by_name(&self, name: &LowerName) -> Option<&HashSet<usize>> {
        self.by_name.get(name)
    }
}
