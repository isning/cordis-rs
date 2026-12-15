use crate::context::RealmKey;
use std::hash::{Hash, Hasher};
use std::sync::Arc;

/// Private, non-zero-sized token proving a realm's Runtime membership.
pub(crate) struct RealmMembership {
    _identity: u8,
}

impl RealmMembership {
    pub(crate) fn new() -> Self {
        Self { _identity: 0 }
    }
}

/// An opaque Runtime-local placement identity for exact Service slots.
///
/// A realm carries no Service name, hierarchy, fallback rule, Event routing,
/// lifecycle ownership, or textual rendezvous policy. Allocate one through
/// [`Context::new_service_realm`] and install mappings atomically through
/// [`Context::with_service_realms`]. Realms from different Runtimes always
/// compare unequal.
#[derive(Clone)]
pub struct ServiceRealm {
    membership: Arc<RealmMembership>,
    key: Arc<RealmKey>,
}

impl ServiceRealm {
    pub(crate) fn new(membership: Arc<RealmMembership>, key: RealmKey) -> Self {
        Self {
            membership,
            key: Arc::new(key),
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

