use crate::context::RealmKey;
use std::hash::{Hash, Hasher};
use std::sync::Arc;

/// Private, non-zero-sized token proving a realm's Runtime membership and
/// interning canonical `Arc<RealmKey>` allocations so `WeakServiceRealm`
/// handles derived from snapshots remain valid while any `Context` or caller
/// retains that realm.
pub(crate) struct RealmMembership {
    default_key: Arc<RealmKey>,
    keys: parking_lot::Mutex<std::collections::HashMap<RealmKey, std::sync::Weak<RealmKey>>>,
}

impl RealmMembership {
    pub(crate) fn new() -> Self {
        Self {
            default_key: Arc::new(RealmKey::DEFAULT),
            keys: parking_lot::Mutex::new(std::collections::HashMap::new()),
        }
    }

    fn intern(&self, key: RealmKey) -> Arc<RealmKey> {
        if key == RealmKey::DEFAULT {
            return self.default_key.clone();
        }
        let mut keys = self.keys.lock();
        if let Some(existing) = keys.get(&key).and_then(std::sync::Weak::upgrade) {
            return existing;
        }
        let arc = Arc::new(key);
        keys.insert(key, Arc::downgrade(&arc));
        if keys.len() > 64 {
            keys.retain(|_, weak| weak.strong_count() > 0);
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
