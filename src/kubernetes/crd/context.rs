use std::collections::{HashMap, HashSet};

use hickory_server::proto::rr::LowerName;
use kube::ResourceExt;
use tracing::debug;

use super::{DnsRecord, IndexableDnsRecord, KubernetesCrdError};

#[derive(Default)]
pub struct KubernetesCrdContext {
    pub entries: Vec<IndexableDnsRecord>,
    by_k8s_ref: HashMap<String, usize>,
    by_name: HashMap<LowerName, HashSet<usize>>,
}

impl KubernetesCrdContext {
    pub fn clear_all(&mut self) {
        self.entries.clear();
        self.clear_indexes();
    }

    fn clear_indexes(&mut self) {
        self.by_k8s_ref.clear();
        self.by_name.clear();
    }

    pub fn add_entry(&mut self, record: &DnsRecord) -> Result<(), KubernetesCrdError> {
        let entry = IndexableDnsRecord::try_from(record)?;

        let idx = self.get_idx_by_k8s_uid(&entry.k8s_uid);
        if let Some(idx) = idx {
            self.entries.swap_remove(*idx);
        }

        debug!("added new record from CRD {}", entry.k8s_uid);
        self.entries.push(entry);

        Ok(())
    }

    pub fn remove_entry(&mut self, record: &DnsRecord) -> Result<(), KubernetesCrdError> {
        let uid = record.uid().ok_or(KubernetesCrdError::MissingUID)?;
        let idx = self.get_idx_by_k8s_uid(&uid);

        if let Some(idx) = idx {
            self.entries.swap_remove(*idx);
            debug!("removed CRD record with UID '{uid}'");
        }

        Ok(())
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
