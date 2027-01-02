#[cfg(feature = "internal-api")]
mod coalesced_waiters;
pub(crate) mod manual_vs_drain_race;
pub(crate) mod registration_and_lifo;
