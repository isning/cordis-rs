use crate::context::RealmKey;
use std::hash::{Hash, Hasher};
use std::sync::Arc;

/// Private, non-zero-sized token proving a realm's Runtime membership and
/// interning canonical `Arc<RealmKey>` allocations so `WeakServiceRealm`
/// handles derived from snapshots remain valid while any `Context` or caller
/// retains that realm.
struct RealmKeyTable {
    entries: std::collections::HashMap<RealmKey, std::sync::Weak<RealmKey>>,
    next_sweep_len: usize,
}

pub(crate) struct RealmMembership {
    default_key: Arc<RealmKey>,
    keys: parking_lot::Mutex<RealmKeyTable>,
}

impl RealmMembership {
    pub(crate) fn new() -> Self {
        Self {
            default_key: Arc::new(RealmKey::DEFAULT),
            keys: parking_lot::Mutex::new(RealmKeyTable {
                entries: std::collections::HashMap::new(),
                next_sweep_len: 64,
            }),
        }
    }

    fn intern(&self, key: RealmKey) -> Arc<RealmKey> {
        if key == RealmKey::DEFAULT {
            return self.default_key.clone();
        }
        let mut table = self.keys.lock();
        if let Some(existing) = table.entries.get(&key).and_then(std::sync::Weak::upgrade) {
            return existing;
        }
        let arc = Arc::new(key);
        table.entries.insert(key, Arc::downgrade(&arc));
        if table.entries.len() > table.next_sweep_len {
            table.entries.retain(|_, weak| weak.upgrade().is_some());
            table.next_sweep_len = table.entries.len().saturating_mul(2).max(64);
        }
        arc
    }
}

/// An opaque Runtime-local placement identity for exact Service slots.
///
/// A realm carries no Service name, hierarchy, fallback rule, Event routing,
/// lifecycle ownership, or textual rendezvous policy. Allocate one through
/// [`crate::Context::new_service_realm`] and install mappings atomically through
/// [`crate::Context::with_service_realms`]. Realms from different Runtimes always
/// compare unequal.
#[derive(Clone)]
pub struct ServiceRealm {
    membership: Arc<RealmMembership>,
    key: Arc<RealmKey>,
}

impl ServiceRealm {
    pub(crate) fn new(membership: Arc<RealmMembership>, key: RealmKey) -> Self {
        let interned = membership.intern(key);
        Self {
            membership,
            key: interned,
        }
    }

    pub(crate) fn belongs_to(&self, membership: &Arc<RealmMembership>) -> bool {
        Arc::ptr_eq(&self.membership, membership)
    }

    pub(crate) fn key(&self) -> RealmKey {
        *self.key
    }

    #[cfg(feature = "internal-api")]
    pub(crate) fn downgrade(&self) -> realm_projection::WeakServiceRealm {
        realm_projection::WeakServiceRealm {
            membership: Arc::downgrade(&self.membership),
            key: Arc::downgrade(&self.key),
        }
    }
}

#[cfg(feature = "internal-api")]
pub(crate) mod realm_projection {
    use super::{RealmKey, RealmMembership, ServiceRealm};

    /// A non-owning foreign projection of a Core Service realm.
    #[doc(hidden)]
    pub struct WeakServiceRealm {
        pub(super) membership: std::sync::Weak<RealmMembership>,
        pub(super) key: std::sync::Weak<RealmKey>,
    }

    impl WeakServiceRealm {
        /// Resolve the exact realm while a Core Context or caller retains it.
        pub fn upgrade(&self) -> Option<ServiceRealm> {
            Some(ServiceRealm {
                membership: self.membership.upgrade()?,
                key: self.key.upgrade()?,
            })
        }
    }
}

impl std::fmt::Debug for ServiceRealm {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("ServiceRealm(..)")
    }
}

impl PartialEq for ServiceRealm {
    fn eq(&self, other: &Self) -> bool {
        self.key == other.key && Arc::ptr_eq(&self.membership, &other.membership)
    }
}

impl Eq for ServiceRealm {}

impl Hash for ServiceRealm {
    fn hash<H: Hasher>(&self, state: &mut H) {
        std::ptr::hash(Arc::as_ptr(&self.membership), state);
        self.key.hash(state);
    }
}

/// A complete Service-realm mapping batch was invalid.
#[derive(Debug, thiserror::Error, PartialEq, Eq)]
#[non_exhaustive]
pub enum RealmMappingError {
    /// One Service name occurred more than once in the batch.
    #[error("service `{service}` is mapped more than once")]
    DuplicateService {
        /// The duplicated Service name.
        service: String,
    },
    /// A mapping used a realm allocated by another Runtime.
    #[error("service `{service}` uses a realm from another Runtime")]
    ForeignRealm {
        /// The Service name carrying the foreign realm.
        service: String,
    },
}


#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn geometric_high_watermark_reclaims_expired_realms_without_quadratic_resweeps() {
        let ctx = crate::Context::new();
        let probe = ctx.new_service_realm();
        let membership = Arc::clone(&probe.membership);
        drop(probe);
        assert!(Arc::ptr_eq(
            &membership.intern(RealmKey::DEFAULT),
            &membership.default_key
        ));

        // 1. Scale N = 64 (probe was 1, add 63 more -> 64 entries): below/equal to watermark 64.
        let mut retained_small = Vec::new();
        for idx in 2..=64 {
            let r = ctx.new_service_realm();
            if idx <= 20 {
                retained_small.push(r);
            }
        }
        assert_eq!(membership.keys.lock().entries.len(), 64);
        assert_eq!(membership.keys.lock().next_sweep_len, 64);

        // Crossing 64 -> 65 triggers a sweep: expired realms are reclaimed, leaving 20 live,
        // and watermark clamps to max(20 * 2, 64) == 64.
        let r65 = ctx.new_service_realm();
        {
            let guard = membership.keys.lock();
            assert_eq!(guard.entries.len(), 20);
            assert_eq!(guard.next_sweep_len, 64);
        }
        drop(r65);
        drop(retained_small);

        // 2. Scale N = 1024: retain 512 realms, release 512 realms, verify geometric watermark.
        let mut retained_large = Vec::new();
        for idx in 0..1024 {
            let r = ctx.new_service_realm();
            if idx < 512 {
                retained_large.push(r);
            }
        }
        let watermark_after_batch = membership.keys.lock().next_sweep_len;
        assert!(
            watermark_after_batch >= 512,
            "watermark must grow geometrically past 64 when >64 live realms exist (got {watermark_after_batch})"
        );

        // Drop down to 200 live realms and allocate bounded ephemeral realms to cross `target_wm + 1`.
        let (pre_len, target_wm) = {
            let guard = membership.keys.lock();
            (guard.entries.len(), guard.next_sweep_len)
        };
        retained_large.truncate(200);
        let needed = target_wm.saturating_sub(pre_len) + 1;
        let mut temp_hold = Vec::new();
        for _ in 0..needed {
            if temp_hold.len() == 16 {
                temp_hold.pop();
            }
            let r = ctx.new_service_realm();
            temp_hold.push(r);
        }
        let (final_len, final_wm) = {
            let guard = membership.keys.lock();
            (guard.entries.len(), guard.next_sweep_len)
        };
        assert_eq!(final_len, 200 + temp_hold.len());
        assert_eq!(final_wm, final_len * 2);
    }
}
