//! Deno ops for portable Service, Event, and Capability adapters.
#[path = "portable_ops/capability.rs"]
mod capability;
#[path = "portable_ops/event.rs"]
mod event;
#[path = "portable_ops/service.rs"]
mod service;

pub(super) use capability::*;
pub(super) use event::*;
pub(super) use service::*;
