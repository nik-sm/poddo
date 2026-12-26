use std::collections::BTreeSet;

use super::{Registration, State, Submission};

impl Registration {
    pub(super) fn matches(&self, s: &Submission) -> bool {
        s.pin.as_ref().is_none_or(|name| name == &self.name)
            && s.tags.is_subset(&self.tags)
            && (!s.data || self.data)
            && (!s.nested || self.nested)
            && s.cpus <= self.cpus
            && s.ram_gb <= self.ram_gb
            && self.scratch_gb.is_none_or(|limit| s.disk_gb <= limit)
            && u64::from(s.gpus) <= self.devices.len() as u64
    }
}

impl State {
    /// Only committed, open claims consume the registration's budget.
    /// Subtract instead of summing so even a maximum-sized request cannot overflow.
    pub(super) fn allocate(&self, r: &Registration, request: &Submission) -> Option<BTreeSet<u32>> {
        let mut cpus = r.cpus;
        let mut ram = r.ram_gb;
        let mut scratch = r.scratch_gb.unwrap_or(u64::MAX);
        let mut devices = r.devices.clone();
        for task in self.held(&r.execution) {
            let held = &task.submission;
            if request.exclusive || held.exclusive || (request.nested && held.nested) {
                return None;
            }
            cpus = cpus.checked_sub(held.cpus)?;
            ram = ram.checked_sub(held.ram_gb)?;
            scratch = scratch.checked_sub(held.disk_gb)?;
            for id in &task.devices {
                devices.remove(id);
            }
        }
        let count = usize::try_from(request.gpus).ok()?;
        if request.cpus > cpus || request.ram_gb > ram || request.disk_gb > scratch || count > devices.len() {
            return None;
        }
        Some(devices.into_iter().take(count).collect())
    }
}
