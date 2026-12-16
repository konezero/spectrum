//! Task-scoped window references. OS handles remain internal to the runtime.
use spectrum_horizon::targets::WindowInfo;
use std::collections::BTreeMap;

const MAX_TARGETS: usize = 256;

/// A desktop scope must be granted explicitly by the person starting the session.
#[derive(Default)]
pub struct TargetScope {
    windows: BTreeMap<u64, WindowInfo>,
    next: u64,
    truncated: bool,
    identity_incomplete: bool,
    revision: u64,
}

fn same(a: &WindowInfo, b: &WindowInfo) -> bool {
    a.id == b.id
        && a.pid == b.pid
        && a.process == b.process
        && a.process_start.is_some()
        && a.process_start == b.process_start
        && a.owner == b.owner
}

impl TargetScope {
    /// Reconcile bounded, eligible windows with existing opaque session references.
    pub fn refresh(&mut self, mut windows: Vec<WindowInfo>) -> Result<(), &'static str> {
        self.revision = self
            .revision
            .checked_add(1)
            .ok_or("quota_exceeded: target snapshot revisions exhausted")?;
        self.identity_incomplete = false;
        windows.retain(|w| {
            !w.blocked && w.pid.is_some() && w.process_start.is_some() && !w.process.is_empty()
        });
        windows.sort_by_key(|w| w.id);
        self.truncated = windows.len() > MAX_TARGETS;
        windows.truncate(MAX_TARGETS);
        self.windows
            .retain(|_, known| windows.iter().any(|w| same(known, w)));
        for window in windows {
            if let Some((_, known)) = self
                .windows
                .iter_mut()
                .find(|(_, known)| same(known, &window))
            {
                *known = window;
            } else {
                self.next = self
                    .next
                    .checked_add(1)
                    .ok_or("quota_exceeded: target references exhausted")?;
                self.windows.insert(self.next, window);
            }
        }
        Ok(())
    }

    pub fn page(
        &self,
        offset: usize,
        limit: usize,
    ) -> (Vec<(u64, &WindowInfo)>, Option<usize>, bool) {
        let page: Vec<_> = self
            .windows
            .iter()
            .skip(offset)
            .take(limit)
            .map(|(id, w)| (*id, w))
            .collect();
        let next = (offset.saturating_add(page.len()) < self.windows.len())
            .then_some(offset.saturating_add(page.len()));
        (page, next, self.truncated)
    }

    pub fn resolve(&self, id: u64) -> Option<&WindowInfo> {
        self.windows.get(&id)
    }

    /// Permanently retire a reference once its window is observed to be gone.
    pub fn retire(&mut self, id: u64) -> Result<(), &'static str> {
        if self.windows.contains_key(&id) {
            self.revision = self
                .revision
                .checked_add(1)
                .ok_or("quota_exceeded: target snapshot revisions exhausted")?;
            self.windows.remove(&id);
        }
        Ok(())
    }

    /// Resolve only owners present in this eligible bounded snapshot.
    pub fn owner_reference(&self, window: &WindowInfo) -> Option<u64> {
        let owner = window.owner?;
        self.windows
            .iter()
            .find_map(|(id, candidate)| (candidate.id == owner).then_some(*id))
    }

    pub fn revision(&self) -> u64 {
        self.revision
    }

    /// Whether the source snapshot contained a potentially in-scope window
    /// that could not be safely represented by a target reference.
    pub fn identity_incomplete(&self) -> bool {
        self.identity_incomplete
    }

    pub fn set_identity_incomplete(&mut self, incomplete: bool) {
        self.identity_incomplete = incomplete;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use spectrum_horizon::targets::Bounds;
    fn window(id: u64, pid: u32) -> WindowInfo {
        WindowInfo {
            id,
            title: "fixture".into(),
            process: "app.exe".into(),
            pid: Some(pid),
            process_start: Some(u64::from(pid)),
            owner: None,
            bounds: Bounds {
                x: 0,
                y: 0,
                width: 10,
                height: 10,
            },
            blocked: false,
        }
    }
    #[test]
    fn references_stay_stable_and_never_transfer_to_a_recreated_process() {
        let mut scope = TargetScope::default();
        scope.refresh(vec![window(7, 10), window(9, 11)]).unwrap();
        let ids = scope.page(0, 1);
        let first = ids.0[0].0;
        assert_eq!(ids.1, Some(1));
        scope.refresh(vec![window(9, 11), window(7, 10)]).unwrap();
        assert_eq!(scope.resolve(first).unwrap().pid, Some(10));
        scope.refresh(vec![window(7, 12)]).unwrap();
        assert!(scope.resolve(first).is_none());
        assert_ne!(scope.page(0, 10).0[0].0, first);
        let reused = scope.page(0, 10).0[0].0;
        let mut replacement = window(7, 12);
        replacement.process_start = Some(999);
        scope.refresh(vec![replacement]).unwrap();
        assert!(
            scope.resolve(reused).is_none(),
            "a reused PID must not keep its former reference"
        );
        let mut blocked = window(7, 12);
        blocked.blocked = true;
        scope.refresh(vec![blocked]).unwrap();
        assert!(scope.page(0, 10).0.is_empty());
    }

    #[test]
    fn owner_change_retires_the_previous_window_reference() {
        let mut scope = TargetScope::default();
        let mut popup = window(11, 20);
        popup.owner = Some(10);
        scope.refresh(vec![popup.clone()]).unwrap();
        let old_ref = scope.page(0, 1).0[0].0;

        popup.owner = Some(12);
        scope.refresh(vec![popup]).unwrap();

        assert!(scope.resolve(old_ref).is_none());
        let (windows, next, _) = scope.page(0, 1);
        assert!(next.is_none());
        assert_eq!(windows.len(), 1);
        assert_ne!(windows[0].0, old_ref);
        assert_eq!(windows[0].1.owner, Some(12));
    }

    #[test]
    fn owner_is_resolved_only_when_present_and_eligible() {
        let mut scope = TargetScope::default();
        let parent = window(10, 20);
        let mut popup = window(11, 20);
        popup.owner = Some(10);
        scope.refresh(vec![parent.clone(), popup.clone()]).unwrap();
        let resolved = scope.owner_reference(&popup).unwrap();
        assert_eq!(scope.resolve(resolved).unwrap().id, 10);
        let mut blocked = parent;
        blocked.blocked = true;
        scope.refresh(vec![blocked, popup.clone()]).unwrap();
        assert!(scope.owner_reference(&popup).is_none());
    }

    #[test]
    fn discovery_is_bounded_and_unverified_owners_are_excluded() {
        let mut scope = TargetScope::default();
        let mut windows: Vec<_> = (0..300).map(|n| window(n, n as u32 + 1)).collect();
        windows[0].pid = None;
        windows[1].process.clear();
        windows[2].blocked = true;
        windows[3].process_start = None;
        scope.refresh(windows).unwrap();
        let (page, next, truncated) = scope.page(0, 100);
        assert_eq!(page.len(), 100);
        assert_eq!(next, Some(100));
        assert!(truncated);
        let (last, next, _) = scope.page(200, 100);
        assert_eq!(last.len(), 56);
        assert_eq!(next, None);
    }

    #[test]
    fn incomplete_identity_belongs_to_the_snapshot() {
        let mut scope = TargetScope::default();
        scope.refresh(vec![window(1, 10)]).unwrap();
        scope.set_identity_incomplete(true);
        assert!(scope.identity_incomplete());
        scope.page(0, 1);
        assert!(scope.identity_incomplete());
        scope.refresh(vec![window(1, 10)]).unwrap();
        assert!(!scope.identity_incomplete());
    }

    #[test]
    fn retired_reference_is_not_restored_when_the_same_identity_reappears() {
        let mut scope = TargetScope::default();
        scope.refresh(vec![window(7, 10)]).unwrap();
        let old = scope.page(0, 10).0[0].0;
        let revision = scope.revision();
        scope.retire(old).unwrap();
        assert_ne!(scope.revision(), revision);
        assert!(scope.resolve(old).is_none());
        scope.refresh(vec![window(7, 10)]).unwrap();
        assert!(scope.resolve(old).is_none());
        assert_ne!(scope.page(0, 10).0[0].0, old);
    }
}
