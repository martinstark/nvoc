use std::sync::{
    atomic::{AtomicU8, Ordering},
    Arc,
};

const STARTING: u8 = 0;
const ARMED: u8 = 1;
const REVOKED: u8 = 2;

#[derive(Clone)]
pub(in crate::rm) struct Lease {
    owner: u32,
    state: Arc<AtomicU8>,
}

impl Lease {
    pub(in crate::rm) fn active(&self) -> bool {
        self.owner == std::process::id() && self.state.load(Ordering::Acquire) == ARMED
    }

    pub(in crate::rm) fn same(&self, other: &Self) -> bool {
        self.owner == other.owner && Arc::ptr_eq(&self.state, &other.state)
    }

    fn revoke(&self) {
        self.state.store(REVOKED, Ordering::Release);
    }
}

pub(super) struct Owner(Lease);

impl Owner {
    pub(super) fn new() -> Self {
        Self(Lease {
            owner: std::process::id(),
            state: Arc::new(AtomicU8::new(STARTING)),
        })
    }

    pub(super) fn lease(&self) -> Lease {
        self.0.clone()
    }

    pub(super) fn arm(&self) -> bool {
        self.0.owner == std::process::id()
            && self
                .0
                .state
                .compare_exchange(STARTING, ARMED, Ordering::AcqRel, Ordering::Acquire)
                .is_ok()
    }

    pub(super) fn revoke(&self) {
        self.0.revoke();
    }
}

impl Drop for Owner {
    fn drop(&mut self) {
        self.revoke();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pending_leases_require_arming_and_cannot_revive_after_loss_or_owner_drop() {
        let owner = Owner::new();
        let lease = owner.lease();
        assert!(!lease.active());
        assert!(owner.arm() && lease.active());
        assert!(!owner.arm());
        assert!(lease.same(&lease.clone()));
        assert!(!lease.same(&Owner::new().lease()));
        drop(owner);
        assert!(!lease.active());
        let owner = Owner::new();
        owner.revoke();
        assert!(!owner.arm());
        let live = Owner::new();
        assert!(live.arm());
        let mut foreign = live.lease();
        foreign.owner = foreign.owner.wrapping_add(1);
        assert!(!foreign.active());
        assert!(live.lease().active());
    }
}
