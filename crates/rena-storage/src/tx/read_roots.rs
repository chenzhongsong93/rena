//! Opt-in original Arc-root ownership, not dictionary reclamation authority.
//! A real Arc::try_unwrap is the sole retirement proof; Weak failure and observed
//! strong_count are never used to clear roots. Default constructors do not opt in.
use super::{Snapshot, WritePermit};
use crate::error::StorageError;
use std::{
    collections::{BTreeMap, VecDeque},
    sync::{Arc, Mutex, MutexGuard, TryLockError, Weak},
};
const SWEEP_BUDGET: usize = 4;
type Result<T> = std::result::Result<T, StorageError>;
#[derive(Clone)]
pub(super) struct RootIdentity {
    control_block: Weak<Snapshot>,
}
impl RootIdentity {
    fn new(root: &Arc<Snapshot>) -> Self {
        Self {
            control_block: Arc::downgrade(root),
        }
    }
    fn address(&self) -> usize {
        self.control_block.as_ptr() as usize
    }
    fn same(&self, other: &Self) -> bool {
        Weak::ptr_eq(&self.control_block, &other.control_block)
    }
    fn matches(&self, root: &Arc<Snapshot>) -> bool {
        Weak::ptr_eq(&self.control_block, &Arc::downgrade(root))
    }
}
struct State {
    roots: BTreeMap<usize, Arc<Snapshot>>,
    retired: VecDeque<RootIdentity>,
    current: RootIdentity,
    epoch: u64,
    actual_retirements: u64,
}
pub(super) struct SnapshotRoots {
    state: Mutex<State>,
}
impl SnapshotRoots {
    pub(super) fn new(current: &Arc<Snapshot>) -> Arc<Self> {
        Arc::new(Self {
            state: Mutex::new(State {
                roots: BTreeMap::from([(RootIdentity::new(current).address(), current.clone())]),
                retired: VecDeque::new(),
                current: RootIdentity::new(current),
                epoch: 0,
                actual_retirements: 0,
            }),
        })
    }
    pub(super) fn admission(self: &Arc<Self>) -> Result<RootAdmission<'_>> {
        let state = self
            .state
            .lock()
            .map_err(|_| StorageError::Corruption("read-root ownership unknown".into()))?;
        Ok(RootAdmission {
            state,
            pending_drops: Vec::new(),
            owner: self.clone(),
        })
    }
    fn managed_drop(&self, root: &RootIdentity) {
        // A late Drop cannot block while a collector owns the admission fence.
        // Unknown/contended/poisoned retains the exact registry roots for retry.
        // Unwrapped snapshots drop strictly after the MutexGuard unlocks.
        let mut drops = Vec::new();
        match self.state.try_lock() {
            Ok(mut state) => {
                state.retire_exact_into(root, &mut drops);
                state.sweep_into(&mut drops);
            }
            Err(TryLockError::WouldBlock | TryLockError::Poisoned(_)) => (),
        }
        drop(drops);
    }
}
impl State {
    fn retire_exact_into(&mut self, id: &RootIdentity, out: &mut Vec<Snapshot>) {
        if id.same(&self.current)
            || !self
                .roots
                .get(&id.address())
                .is_some_and(|root| id.matches(root))
        {
            return;
        }
        let Some(original) = self.roots.remove(&id.address()) else {
            return;
        };
        match Arc::try_unwrap(original) {
            Ok(snapshot) => {
                out.push(snapshot);
                self.actual_retirements = self.actual_retirements.saturating_add(1);
            }
            Err(original) => {
                self.roots.insert(id.address(), original);
            }
        }
    }
    #[cfg(test)]
    fn retire_exact(&mut self, id: &RootIdentity) {
        let mut drops = Vec::new();
        self.retire_exact_into(id, &mut drops);
        drop(drops);
    }
    fn sweep_into(&mut self, out: &mut Vec<Snapshot>) {
        for _ in 0..SWEEP_BUDGET {
            let Some(id) = self.retired.pop_front() else {
                break;
            };
            self.retire_exact_into(&id, out);
            if !id.same(&self.current)
                && self
                    .roots
                    .get(&id.address())
                    .is_some_and(|root| id.matches(root))
            {
                self.retired.push_back(id);
            }
        }
        if self.roots.len() == 1 {
            self.retired.clear();
        }
    }
}
pub(crate) struct RootAdmission<'a> {
    // Field drop order matters: unlock `state` BEFORE dropping `pending_drops`.
    state: MutexGuard<'a, State>,
    pending_drops: Vec<Snapshot>,
    owner: Arc<SnapshotRoots>,
}
impl RootAdmission<'_> {
    pub(super) fn belongs_to(&self, owner: &Arc<SnapshotRoots>) -> bool {
        Arc::ptr_eq(&self.owner, owner)
    }
    pub(crate) fn lease(&mut self, root: &Arc<Snapshot>) -> Result<SnapshotRootLease> {
        let id = RootIdentity::new(root);
        if !self
            .state
            .roots
            .get(&id.address())
            .is_some_and(|r| Arc::ptr_eq(r, root))
        {
            return Err(StorageError::Corruption(
                "unregistered original read root".into(),
            ));
        }
        Ok(SnapshotRootLease {
            owner: self.owner.clone(),
            root: id,
        })
    }
    pub(super) fn publish(&mut self, root: &Arc<Snapshot>) -> Result<RootIdentity> {
        let epoch = self
            .state
            .epoch
            .checked_add(1)
            .ok_or_else(|| StorageError::Corruption("read-root epoch exhausted".into()))?;
        let previous = self.state.current.clone();
        let identity = RootIdentity::new(root);
        self.state.roots.insert(identity.address(), root.clone());
        self.state.current = identity;
        self.state.epoch = epoch;
        self.state.retired.push_back(previous.clone());
        Ok(previous)
    }
    pub(super) fn after_publish(&mut self, previous: RootIdentity) {
        let mut drops = Vec::new();
        self.state.retire_exact_into(&previous, &mut drops);
        self.pending_drops.extend(drops);
    }
    pub(super) fn roots(&self) -> Vec<Arc<Snapshot>> {
        self.state.roots.values().cloned().collect()
    }
}
impl Drop for RootAdmission<'_> {
    fn drop(&mut self) {
        let mut drops = Vec::new();
        self.state.sweep_into(&mut drops);
        self.pending_drops.extend(drops);
    }
}
#[derive(Clone)]
pub(crate) struct SnapshotRootLease {
    owner: Arc<SnapshotRoots>,
    root: RootIdentity,
}
impl Drop for SnapshotRootLease {
    fn drop(&mut self) {
        self.owner.managed_drop(&self.root);
    }
}
/// Opaque original Arc cohort held under acquisition/publication admission and
/// the original writer gate. This is explicitly incomplete for bare Snapshot/
/// index-value clones, standalone dictionary IDs, WAL and foreign file owners.
pub struct ReadRootCohort<'a> {
    admission: RootAdmission<'a>,
    roots: Vec<Arc<Snapshot>>,
    _writer: WritePermit,
}
impl<'a> ReadRootCohort<'a> {
    pub(super) fn new(mut admission: RootAdmission<'a>, writer: WritePermit) -> Self {
        let mut drops = Vec::new();
        admission.state.sweep_into(&mut drops);
        admission.pending_drops.extend(drops);
        let roots = admission.roots();
        Self {
            admission,
            roots,
            _writer: writer,
        }
    }
    pub fn root_count(&self) -> usize {
        self.roots.len()
    }
    pub fn epoch(&self) -> u64 {
        self.admission.state.epoch
    }
    pub fn actual_arc_retirements(&self) -> u64 {
        self.admission.state.actual_retirements
    }
    pub fn contains_original(&self, root: &Arc<Snapshot>) -> bool {
        self.roots.iter().any(|r| Arc::ptr_eq(r, root))
    }
    pub fn dictionary_reclaim_authorized(&self) -> bool {
        false
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::{sync::mpsc, time::Duration};
    #[test]
    fn actual_weak_upgrade_race_retains_same_arc_and_only_successful_unwrap_retires_it() {
        let original = Arc::new(Snapshot::default());
        let old_key = RootIdentity::new(&original);
        let roots = SnapshotRoots::new(&original);
        let weak = Arc::downgrade(&original);
        let next = Arc::new(Snapshot {
            version: 1,
            ..Snapshot::default()
        });
        {
            let mut admission = roots.admission().unwrap();
            admission.publish(&next).unwrap();
        }
        let (acquire, ready) = mpsc::channel();
        let (held, observed) = mpsc::channel();
        let reader = std::thread::spawn(move || {
            ready.recv_timeout(Duration::from_secs(2)).unwrap();
            let actual = weak.upgrade().unwrap();
            held.send(actual).unwrap();
        });
        let mut admission = roots.admission().unwrap();
        // A real upgrade can occur outside acquisition admission. try_unwrap,
        // not a prior strong_count==1 observation, is the atomic final proof.
        drop(original);
        acquire.send(()).unwrap();
        let upgraded = observed.recv_timeout(Duration::from_secs(2)).unwrap();
        reader.join().unwrap();
        admission.state.retire_exact(&old_key);
        assert!(Arc::ptr_eq(
            admission.state.roots.get(&old_key.address()).unwrap(),
            &upgraded
        ));
        assert_eq!(admission.state.actual_retirements, 0);
        let weak = Arc::downgrade(&upgraded);
        drop(upgraded);
        admission.state.retire_exact(&old_key);
        assert!(!admission.state.roots.contains_key(&old_key.address()));
        assert_eq!(admission.state.actual_retirements, 1);
        assert!(weak.upgrade().is_none());
    }
    #[test]
    fn poisoned_original_registry_is_unknown_and_never_clears_sole_retained_old_root() {
        let original = Arc::new(Snapshot::default());
        let old_key = RootIdentity::new(&original);
        let roots = SnapshotRoots::new(&original);
        let next = Arc::new(Snapshot {
            version: 1,
            ..Snapshot::default()
        });
        {
            let mut admission = roots.admission().unwrap();
            admission.publish(&next).unwrap();
        }
        drop(original);
        let poison = roots.clone();
        assert!(std::thread::spawn(move || {
            let _guard = poison.state.lock().unwrap();
            panic!("named registry poison");
        })
        .join()
        .is_err());
        roots.managed_drop(&old_key);
        assert!(matches!(
            roots.admission(),
            Err(StorageError::Corruption(_))
        ));
        let state = match roots.state.lock() {
            Err(unknown) => unknown.into_inner(),
            Ok(_) => panic!("expected actual poison"),
        };
        assert!(state.roots.contains_key(&old_key.address()));
        assert_eq!(state.actual_retirements, 0);
    }
    #[test]
    fn actual_late_lease_and_stale_queue_keep_old_control_block_after_successful_unwrap_and_cannot_name_new_publications(
    ) {
        let initial = Arc::new(Snapshot::default());
        let roots = SnapshotRoots::new(&initial);
        let mut held = vec![initial];
        {
            let mut admission = roots.admission().unwrap();
            for version in 1..=12 {
                let next = Arc::new(Snapshot {
                    version,
                    ..Snapshot::default()
                });
                let previous = admission.publish(&next).unwrap();
                admission.after_publish(previous);
                held.push(next);
            }
        }
        let target = Arc::new(Snapshot {
            version: 13,
            ..Snapshot::default()
        });
        let old_identity = RootIdentity::new(&target);
        let late_lease = {
            let mut admission = roots.admission().unwrap();
            let previous = admission.publish(&target).unwrap();
            admission.after_publish(previous);
            admission.lease(&target).unwrap()
        };
        let next = Arc::new(Snapshot {
            version: 14,
            ..Snapshot::default()
        });
        let mut admission = roots.admission().unwrap();
        let previous = admission.publish(&next).unwrap();
        drop(target);
        admission.after_publish(previous);
        assert_eq!(admission.state.actual_retirements, 1);
        assert!(!admission.state.roots.contains_key(&old_identity.address()));
        assert!(admission
            .state
            .retired
            .iter()
            .any(|id| id.same(&old_identity)));
        // The actual snapshot was unwrapped; the lease and real stale queue
        // entry still own its old control block. It cannot be reallocated for
        // a new Arc. No unsafe pointer/address forgery forces the outcome.
        assert!(old_identity.control_block.upgrade().is_none());
        let publication = Arc::new(Snapshot {
            version: 15,
            ..Snapshot::default()
        });
        let identity = RootIdentity::new(&publication);
        assert_ne!(identity.address(), old_identity.address());
        assert!(!old_identity.matches(&publication));
        let previous = admission.publish(&publication).unwrap();
        admission.after_publish(previous);
        assert!(admission
            .state
            .roots
            .get(&identity.address())
            .is_some_and(|r| identity.matches(r)));
        drop(admission);
        // Actual delayed managed callback now executes with the registry free.
        drop(late_lease);
        let admission = roots.admission().unwrap();
        assert_eq!(admission.state.actual_retirements, 1);
        assert!(admission
            .state
            .roots
            .get(&identity.address())
            .is_some_and(|r| Arc::ptr_eq(r, &publication)));
        assert!(held.iter().all(|root| admission
            .state
            .roots
            .get(&RootIdentity::new(root).address())
            .is_some_and(|r| Arc::ptr_eq(r, root))));
        drop(admission);
        drop(held);
    }
    #[cfg(not(target_arch = "wasm32"))]
    #[test]
    fn retired_snapshot_with_cold_segment_drops_outside_state_mutex() {
        use crate::cold::format::{SectionDesc, SectionKind};
        use crate::cold::region::{ColdRegion, ColdSegmentHandle};
        use crate::cold::tiered_triple::FrozenTripleRun;
        use crate::cold::view::ColdSection24;
        use crate::cold::ColdReadMode;
        use std::sync::atomic::AtomicU64;

        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("cold_ix_e1.rci");
        std::fs::write(&p, b"cold-test-payload").unwrap();
        let handle = Arc::new(ColdSegmentHandle::new(
            p.clone(),
            ColdRegion::open(&p, ColdReadMode::Paged, 4096).unwrap(),
            17,
            false,
            0,
            1,
            true,
        ));
        let empty_desc = SectionDesc {
            kind: SectionKind::Spo,
            record_count: 0,
            block_count: 0,
            dir_off: 0,
            dir_len: 0,
            data_off: 0,
            data_end: 0,
            min_key: [0; 4],
            max_key: [0; 4],
        };
        let ctr = Arc::new(AtomicU64::new(0));
        let run = FrozenTripleRun {
            handle: Arc::clone(&handle),
            spo: ColdSection24::new(Arc::clone(&handle), empty_desc, Arc::clone(&ctr)),
            pos: ColdSection24::new(Arc::clone(&handle), empty_desc, Arc::clone(&ctr)),
            osp: ColdSection24::new(Arc::clone(&handle), empty_desc, ctr),
            cold_len: 0,
        };
        let mut s0 = Snapshot::default();
        s0.default_ix.install_cold_runs(vec![run]);
        let initial = Arc::new(s0);
        let roots = SnapshotRoots::new(&initial);
        let next = Arc::new(Snapshot {
            version: 1,
            ..Snapshot::default()
        });
        let mut admission = roots.admission().unwrap();
        let prev = admission.publish(&next).unwrap();
        handle.mark_retired();
        drop(handle);
        drop(initial);
        admission.after_publish(prev);
        assert_eq!(admission.pending_drops.len(), 1);
        assert!(
            p.exists(),
            "snapshot must remain pending until admission unlocks"
        );
        drop(admission);
        assert!(
            !p.exists(),
            "cold segment must drop & unlink after mutex unlocks"
        );
    }
}
