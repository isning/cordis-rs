//! Unified SDK error types aligned 1-to-1 with [`AbiStatusCode`] and [`AbiError`].

use std::fmt;

use cordis_plugin_abi::bytes::AbiStr;
use cordis_plugin_abi::v1::{AbiError, AbiStatusCode};
use rkyv::{Archive, Deserialize as RkyvDeserialize, Serialize as RkyvSerialize};
use serde::{Deserialize, Serialize};
use thiserror::Error;

/// Convenience result alias for plugin entrypoints, services, and callbacks.
pub type PluginResult<T = ()> = Result<T, PluginError>;

/// Structured error returned across Cordis plugin, service, event, and stream APIs.
#[derive(
    Clone,
    Debug,
    PartialEq,
    Eq,
    Error,
    Serialize,
    Deserialize,
    Archive,
    RkyvSerialize,
    RkyvDeserialize,
)]
#[error("{message}")]
pub struct PluginError {
    /// Machine-readable status code (u32 wire representation of [`AbiStatusCode`]).
    pub status: u32,
    /// Canonical machine-readable error code (e.g. `"cordis/permission-denied"`).
    /// Always non-empty; empty wire codes normalize to [`AbiStatusCode::default_code`].
    pub code: String,
    /// Human-readable error diagnostic.
    pub message: String,
}

impl PluginError {
    /// Creates an internal [`PluginError`] with the given message.
    #[must_use]
    pub fn new(message: impl Into<String>) -> Self {
        Self {
            status: AbiStatusCode::Internal as u32,
            code: AbiStatusCode::Internal.default_code().to_owned(),
            message: message.into(),
        }
    }

    /// Creates a [`PluginError`] with an explicit machine-readable `code` and `message`.
    #[must_use]
    pub fn with_code(code: impl Into<String>, message: impl Into<String>) -> Self {
        let code_str = code.into();
        let status = match code_str.as_str() {
            "cordis/invalid-arg" => AbiStatusCode::InvalidArg,
            "cordis/not-found" => AbiStatusCode::NotFound,
            "cordis/permission-denied" => AbiStatusCode::PermissionDenied,
            "cordis/timeout" => AbiStatusCode::Timeout,
            "cordis/cancelled" => AbiStatusCode::Cancelled,
            "cordis/backpressure-full" => AbiStatusCode::BackpressureFull,
            "cordis/quota-exceeded" => AbiStatusCode::QuotaExceeded,
            "cordis/draining" => AbiStatusCode::Draining,
            "cordis/abi-mismatch" => AbiStatusCode::AbiMismatch,
            "cordis/unavailable" => AbiStatusCode::Unavailable,
            "cordis/codec-unsupported" => AbiStatusCode::CodecUnsupported,
            "cordis/polled-after-completion" => AbiStatusCode::PolledAfterCompletion,
            "cordis/event-codec-changed" => AbiStatusCode::CodecChanged,
            _ => AbiStatusCode::Internal,
        };
        let normalized_code = if code_str.is_empty() {
            status.default_code().to_owned()
        } else {
            code_str
        };
        Self {
            status: status as u32,
            code: normalized_code,
            message: message.into(),
        }
    }

    /// Creates a [`PluginError`] with an explicit [`AbiStatusCode`].
    #[must_use]
    pub fn with_status(status: AbiStatusCode, message: impl Into<String>) -> Self {
        Self {
            status: status as u32,
            code: status.default_code().to_owned(),
            message: message.into(),
        }
    }

    /// Returns the typed [`AbiStatusCode`] for this error.
    #[must_use]
    pub fn status_code(&self) -> AbiStatusCode {
        AbiStatusCode::from_u32(self.status).unwrap_or(AbiStatusCode::Internal)
    }

    /// Converts this [`PluginError`] into a zero-`serde` [`AbiError`].
    #[must_use]
    pub fn to_abi_error(&self) -> AbiError {
        let status = self.status_code();
        let code = if self.code.is_empty() {
            status.default_code()
        } else {
            self.code.as_str()
        };
        AbiError::new(
            status,
            AbiStr::from_str_slice(code),
            AbiStr::from_str_slice(&self.message),
        )
    }
}

impl From<AbiError> for PluginError {
    fn from(err: AbiError) -> Self {
        let status = err.status;
        let raw_code = err.code.as_str();
        let code = if raw_code.is_empty() {
            status.default_code().to_owned()
        } else {
            raw_code.to_owned()
        };
        Self {
            status: status as u32,
            code,
            message: err.message.as_str().to_owned(),
        }
    }
}

impl From<std::convert::Infallible> for PluginError {
    fn from(never: std::convert::Infallible) -> Self {
        match never {}
    }
}

impl From<ServiceError> for PluginError {
    fn from(err: ServiceError) -> Self {
        match err {
            ServiceError::NotFound { service } => Self::with_status(
                AbiStatusCode::NotFound,
                format!("service `{service}` not found"),
            ),
            ServiceError::CodecUnsupported { service, detail } => Self::with_status(
                AbiStatusCode::CodecUnsupported,
                format!("service `{service}` codec unsupported: {detail}"),
            ),
            ServiceError::PermissionDenied { detail } => {
                Self::with_status(AbiStatusCode::PermissionDenied, detail)
            }
            ServiceError::Internal { detail } => Self::with_status(AbiStatusCode::Internal, detail),
        }
    }
}

impl From<EventError> for PluginError {
    fn from(err: EventError) -> Self {
        match err {
            EventError::CodecUnsupported { event, detail } => Self::with_status(
                AbiStatusCode::CodecUnsupported,
                format!("event `{event}` codec unsupported: {detail}"),
            ),
            EventError::CodecChanged { event } => Self::with_status(
                AbiStatusCode::CodecChanged,
                format!("event `{event}` codec mask narrowed concurrently"),
            ),
            EventError::Dispatch { detail } => Self::with_status(AbiStatusCode::Internal, detail),
        }
    }
}

/// Configuration validation error returned by [`crate::PluginConfig::validate`].
#[derive(Clone, Debug, PartialEq, Eq, Error)]
pub enum ConfigError {
    /// Field-level validation error.
    #[error("invalid config field `{field}`: {message}")]
    Field {
        /// Field name.
        field: String,
        /// Validation diagnostic.
        message: String,
    },
    /// General configuration error.
    #[error("{0}")]
    Message(String),
}

impl ConfigError {
    /// Creates a field-level configuration validation error.
    #[must_use]
    pub fn field(field: impl Into<String>, message: impl Into<String>) -> Self {
        Self::Field {
            field: field.into(),
            message: message.into(),
        }
    }

    /// Creates a general configuration error.
    #[must_use]
    pub fn message(message: impl Into<String>) -> Self {
        Self::Message(message.into())
    }
}

/// Service lookup, publication, and invocation error.
#[derive(Clone, Debug, PartialEq, Eq, Error)]
pub enum ServiceError {
    /// Target service is not registered in the active `ServiceRealm`.
    #[error("service `{service}` not found")]
    NotFound {
        /// Service name.
        service: String,
    },
    /// No mutually supported wire codec exists between caller and provider.
    #[error("service `{service}` codec unsupported: {detail}")]
    CodecUnsupported {
        /// Service name.
        service: String,
        /// Codec negotiation detail.
        detail: String,
    },
    /// Caller lacks required permission.
    #[error("permission denied: {detail}")]
    PermissionDenied {
        /// Diagnostic detail.
        detail: String,
    },
    /// Internal runtime or transport failure.
    #[error("{detail}")]
    Internal {
        /// Diagnostic detail.
        detail: String,
    },
}

/// Event subscription and dispatch error.
#[derive(Clone, Debug, PartialEq, Eq, Error)]
pub enum EventError {
    /// Event listeners and emitter share no mutually supported wire codec.
    #[error("event `{event}` codec unsupported: {detail}")]
    CodecUnsupported {
        /// Event name.
        event: String,
        /// Diagnostic detail.
        detail: String,
    },
    /// Event bucket codec mask narrowed concurrently between query and dispatch.
    #[error("event `{event}` codec mask changed concurrently")]
    CodecChanged {
        /// Event name.
        event: String,
    },
    /// General dispatch failure.
    #[error("{detail}")]
    Dispatch {
        /// Diagnostic detail.
        detail: String,
    },
}

/// Helper to convert any `Display` error into [`PluginError`].
#[must_use]
pub fn internal_err(err: impl fmt::Display) -> PluginError {
    PluginError::new(err.to_string())
}

impl From<PluginError> for ServiceError {
    fn from(err: PluginError) -> Self {
        match err.status_code() {
            AbiStatusCode::PermissionDenied => Self::PermissionDenied {
                detail: err.message,
            },
            AbiStatusCode::NotFound => Self::NotFound {
                service: err.message,
            },
            AbiStatusCode::CodecUnsupported => Self::CodecUnsupported {
                service: String::new(),
                detail: err.message,
            },
            _ => Self::Internal {
                detail: err.message,
            },
        }
    }
}

impl From<AbiError> for ServiceError {
    fn from(err: AbiError) -> Self {
        Self::from(PluginError::from(err))
    }
}

impl From<PluginError> for EventError {
    fn from(err: PluginError) -> Self {
        Self::from_plugin_error("", err)
    }
}

impl From<AbiError> for EventError {
    fn from(err: AbiError) -> Self {
        Self::from_abi_error("", err)
    }
}

impl ServiceError {
    /// Constructs a structured [`ServiceError`] from a [`PluginError`],
    /// preserving `NotFound`, `CodecUnsupported`, and `PermissionDenied`.
    #[must_use]
    pub fn from_plugin_error(service: &str, err: PluginError) -> Self {
        match err.status_code() {
            AbiStatusCode::NotFound => Self::NotFound {
                service: if service.is_empty() {
                    err.message
                } else {
                    service.to_owned()
                },
            },
            AbiStatusCode::CodecUnsupported => Self::CodecUnsupported {
                service: service.to_owned(),
                detail: err.message,
            },
            AbiStatusCode::PermissionDenied => Self::PermissionDenied {
                detail: err.message,
            },
            _ => Self::Internal {
                detail: err.message,
            },
        }
    }

    /// Constructs a structured [`ServiceError`] from an [`AbiError`],
    /// preserving `NotFound`, `CodecUnsupported`, and `PermissionDenied`.
    #[must_use]
    pub fn from_abi_error(service: &str, err: AbiError) -> Self {
        Self::from_plugin_error(service, PluginError::from(err))
    }

    /// Creates an internal [`ServiceError`].
    #[must_use]
    pub fn new(detail: impl Into<String>) -> Self {
        Self::Internal {
            detail: detail.into(),
        }
    }
}

impl EventError {
    /// Constructs a structured [`EventError`] from a [`PluginError`],
    /// preserving `CodecUnsupported` and `CodecChanged`.
    #[must_use]
    pub fn from_plugin_error(event: &str, err: PluginError) -> Self {
        match err.status_code() {
            AbiStatusCode::CodecUnsupported => Self::CodecUnsupported {
                event: event.to_owned(),
                detail: err.message,
            },
            AbiStatusCode::CodecChanged => Self::CodecChanged {
                event: event.to_owned(),
            },
            _ => Self::Dispatch {
                detail: err.message,
            },
        }
    }

    /// Constructs a structured [`EventError`] from an [`AbiError`],
    /// preserving `CodecUnsupported` and `CodecChanged`.
    #[must_use]
    pub fn from_abi_error(event: &str, err: AbiError) -> Self {
        Self::from_plugin_error(event, PluginError::from(err))
    }

    /// Creates a dispatch [`EventError`].
    #[must_use]
    pub fn new(detail: impl Into<String>) -> Self {
        Self::Dispatch {
            detail: detail.into(),
        }
    }
}

#[cfg(all(feature = "host-static", not(target_arch = "wasm32")))]
impl From<cordis_core::event::DispatchError> for PluginError {
    fn from(err: cordis_core::event::DispatchError) -> Self {
        match &err {
            cordis_core::event::DispatchError::WireCodecUnsupported { .. } => {
                Self::with_status(AbiStatusCode::CodecChanged, err.to_string())
            }
            _ => Self::new(err.to_string()),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn plugin_error_fifteen_status_bijection_and_empty_code_fallback() {
        assert_eq!(AbiStatusCode::ALL.len(), 15);
        for status in AbiStatusCode::ALL {
            let err = PluginError::with_status(status, "diag");
            assert_eq!(err.status_code(), status);
            assert_eq!(err.code, status.default_code());
            assert!(!err.code.is_empty());

            let abi = err.to_abi_error();
            assert_eq!(abi.status, status);
            assert_eq!(abi.code.as_str(), status.default_code());
            assert_eq!(abi.message.as_str(), "diag");

            let roundtrip = PluginError::from(abi);
            assert_eq!(roundtrip.status_code(), status);
            assert_eq!(roundtrip.code, status.default_code());

            // Empty wire code normalizes to default_code.
            let empty_abi = AbiError::new(
                status,
                AbiStr::from_str_slice(""),
                AbiStr::from_str_slice("x"),
            );
            let normalized = PluginError::from(empty_abi);
            assert_eq!(normalized.code, status.default_code());
        }

        let empty_explicit = PluginError::with_code("", "msg");
        assert_eq!(empty_explicit.code, AbiStatusCode::Internal.default_code());
    }
}
