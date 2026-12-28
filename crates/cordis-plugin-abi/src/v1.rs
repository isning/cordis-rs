//! Canonical zero-`serde` Cordis Plugin ABI v1 semantic contract.
//!
//! Defines the single source of truth for ABI negotiation, status codes,
//! structured outcomes/errors, wire codecs (`WireCodec`, `CodecMask`),
//! cross-boundary limits (`BoundaryLimits`), contract fingerprints
//! (`ContractFingerprint`), W3C trace context (`W3cTraceContext`), call
//! metadata (`CallMeta`), and host capability contracts.
//!
//! All pure permission/manifest DTOs and validators are re-exported from
//! [`cordis_permissions_contract`] (with `serde` disabled).

use core::fmt;

use crate::bytes::AbiStr;

pub use cordis_permissions_contract::{
    CallerPermissionCheck, ContainerDirKind, ContainerDirs, FsAccessMode, FsScopeRule,
    LocalizedText, MAX_LOCALIZED_TEXT_CHARS, PERMISSIONS_SCHEMA_VERSION, PermissionDefinition,
    PermissionEntitlements, PermissionId, PermissionLevel, PermissionRequirement,
    RESERVED_PERMISSION_NAMESPACES, is_reserved_permission_namespace, sanitize_localized_display,
    validate_custom_permission_id, validate_plugin_id, validate_relative_locales_path,
};

/// Frozen ABI v1 major version.
pub const ABI_MAJOR: u16 = 1;
/// Frozen ABI v1 minor version (additive, backward-compatible).
pub const ABI_MINOR: u16 = 0;

/// Capability bitmask constants negotiated during plugin load handshake.
pub mod caps {
    /// Typed service RPC calls and provision.
    pub const CAP_RPC: u64 = 1 << 0;
    /// Typed event publish/subscribe.
    pub const CAP_EVENTS: u64 = 1 << 1;
    /// Bounded backpressured cross-boundary streams.
    pub const CAP_STREAMS: u64 = 1 << 2;
    /// JSON Schema Draft 2020-12 configuration export.
    pub const CAP_CONFIG_SCHEMA: u64 = 1 << 3;
    /// W3C Trace Context (`traceparent` / `tracestate`) propagation.
    pub const CAP_TRACING_CONTEXT: u64 = 1 << 4;
    /// Declarative iOS/Android-style sandbox & custom permissions.
    pub const CAP_PERMISSIONS: u64 = 1 << 5;

    /// Full v1 capability set supported by a production Cordis host.
    pub const CAP_ALL_V1: u64 = CAP_RPC
        | CAP_EVENTS
        | CAP_STREAMS
        | CAP_CONFIG_SCHEMA
        | CAP_TRACING_CONTEXT
        | CAP_PERMISSIONS;
}

/// Unified ABI v1 status/error codes shared 1-to-1 across `stabby`, thin-waist
/// C ABI, and WIT Component Model.
#[repr(u32)]
#[cfg_attr(not(target_arch = "wasm32"), stabby::stabby)]
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AbiStatusCode {
    /// Operation succeeded.
    Ok = 0,
    /// Caller supplied an invalid argument or malformed payload.
    InvalidArg = 1,
    /// Target plugin, service, method, or stream handle was not found.
    NotFound = 2,
    /// Operation denied by `PermissionChecker` or host trust policy.
    PermissionDenied = 3,
    /// Operation exceeded its deadline or Wasm epoch timeout.
    Timeout = 4,
    /// Operation was cancelled (e.g. caller dropped or `drain_timeout` forced cancel).
    Cancelled = 5,
    /// Bounded stream or call reservation queue is full.
    BackpressureFull = 6,
    /// Resource quota exceeded (Wasm memory, fuel, stream limit, or container disk quota).
    QuotaExceeded = 7,
    /// Target plugin instance is draining for hot reload (`retryable = true`).
    Draining = 8,
    /// Internal plugin or host failure.
    Internal = 9,
    /// ABI version, struct size, required capability, or service fingerprint mismatch.
    AbiMismatch = 10,
    /// Service, stream, or host capability is currently unavailable.
    Unavailable = 11,
    /// Requested wire codec is unsupported by the peer or listener set.
    CodecUnsupported = 12,
    /// An [`AbiFuture`](crate::future::AbiFuture) was polled again after completion.
    PolledAfterCompletion = 13,
    /// Event or service codec mask narrowed concurrently; caller should re-negotiate and retry once.
    CodecChanged = 14,
}

impl AbiStatusCode {
    /// Convert a raw `u32` ABI status code into [`AbiStatusCode`].
    #[must_use]
    pub const fn from_u32(raw: u32) -> Option<Self> {
        match raw {
            0 => Some(Self::Ok),
            1 => Some(Self::InvalidArg),
            2 => Some(Self::NotFound),
            3 => Some(Self::PermissionDenied),
            4 => Some(Self::Timeout),
            5 => Some(Self::Cancelled),
            6 => Some(Self::BackpressureFull),
            7 => Some(Self::QuotaExceeded),
            8 => Some(Self::Draining),
            9 => Some(Self::Internal),
            10 => Some(Self::AbiMismatch),
            11 => Some(Self::Unavailable),
            12 => Some(Self::CodecUnsupported),
            13 => Some(Self::PolledAfterCompletion),
            14 => Some(Self::CodecChanged),
            _ => None,
        }
    }

    /// Return whether callers should treat this status as retryable by default.
    #[must_use]
    pub const fn is_retryable(self) -> bool {
        matches!(self, Self::Timeout | Self::BackpressureFull | Self::Draining | Self::CodecChanged)
    }

    /// Canonical machine-readable error code string for this status.
    #[must_use]
    pub const fn default_code(self) -> &'static str {
        match self {
            Self::Ok => "cordis/ok",
            Self::InvalidArg => "cordis/invalid-arg",
            Self::NotFound => "cordis/not-found",
            Self::PermissionDenied => "cordis/permission-denied",
            Self::Timeout => "cordis/timeout",
            Self::Cancelled => "cordis/cancelled",
            Self::BackpressureFull => "cordis/backpressure-full",
            Self::QuotaExceeded => "cordis/quota-exceeded",
            Self::Draining => "cordis/draining",
            Self::Internal => "cordis/internal",
            Self::AbiMismatch => "cordis/abi-mismatch",
            Self::Unavailable => "cordis/unavailable",
            Self::CodecUnsupported => "cordis/codec-unsupported",
            Self::PolledAfterCompletion => "cordis/polled-after-completion",
            Self::CodecChanged => "cordis/event-codec-changed",
        }
    }
}

/// Structured cross-boundary error carried inside [`AbiOutcome::Err`].
#[repr(C)]
#[cfg_attr(not(target_arch = "wasm32"), stabby::stabby)]
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct AbiError {
    /// Canonical status code.
    pub status: AbiStatusCode,
    /// Machine-readable error code (e.g. `"cordis/permission-denied"`).
    pub code: AbiStr,
    /// Human-readable diagnostic message.
    pub message: AbiStr,
}

impl AbiError {
    /// Constructs a new [`AbiError`].
    #[must_use]
    pub fn new(status: AbiStatusCode, code: impl Into<AbiStr>, message: impl Into<AbiStr>) -> Self {
        Self {
            status,
            code: code.into(),
            message: message.into(),
        }
    }

    /// Constructs a [`AbiStatusCode::PolledAfterCompletion`] error.
    #[must_use]
    pub fn polled_after_completion() -> Self {
        Self::new(
            AbiStatusCode::PolledAfterCompletion,
            AbiStatusCode::PolledAfterCompletion.default_code(),
            "AbiFuture polled after completion",
        )
    }

    /// Constructs an [`AbiStatusCode::InvalidArg`] error.
    #[must_use]
    pub fn invalid_arg(message: impl Into<AbiStr>) -> Self {
        Self::new(
            AbiStatusCode::InvalidArg,
            AbiStatusCode::InvalidArg.default_code(),
            message,
        )
    }

    /// Constructs an [`AbiStatusCode::NotFound`] error.
    #[must_use]
    pub fn not_found(message: impl Into<AbiStr>) -> Self {
        Self::new(
            AbiStatusCode::NotFound,
            AbiStatusCode::NotFound.default_code(),
            message,
        )
    }

    /// Constructs an [`AbiStatusCode::PermissionDenied`] error.
    #[must_use]
    pub fn permission_denied(message: impl Into<AbiStr>) -> Self {
        Self::new(
            AbiStatusCode::PermissionDenied,
            AbiStatusCode::PermissionDenied.default_code(),
            message,
        )
    }

    /// Constructs an [`AbiStatusCode::Unavailable`] error.
    #[must_use]
    pub fn unavailable(message: impl Into<AbiStr>) -> Self {
        Self::new(
            AbiStatusCode::Unavailable,
            AbiStatusCode::Unavailable.default_code(),
            message,
        )
    }

    /// Constructs an [`AbiStatusCode::CodecUnsupported`] error.
    #[must_use]
    pub fn codec_unsupported(message: impl Into<AbiStr>) -> Self {
        Self::new(
            AbiStatusCode::CodecUnsupported,
            AbiStatusCode::CodecUnsupported.default_code(),
            message,
        )
    }

    /// Constructs an [`AbiStatusCode::Internal`] error.
    #[must_use]
    pub fn internal(message: impl Into<AbiStr>) -> Self {
        Self::new(
            AbiStatusCode::Internal,
            AbiStatusCode::Internal.default_code(),
            message,
        )
    }

    /// Ensures both `code` and `message` buffers are host-owned (anti-`dlclose` UAF).
    #[must_use]
    pub fn ensure_host_owned(&self) -> Self {
        Self {
            status: self.status,
            code: self.code.ensure_host_owned(),
            message: self.message.ensure_host_owned(),
        }
    }
}

impl fmt::Display for AbiError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "[{:?}:{}] {}", self.status, self.code, self.message)
    }
}

impl std::error::Error for AbiError {}

/// Unified structured outcome returned by synchronous and asynchronous FFI calls.
#[repr(C, u8)]
#[cfg_attr(not(target_arch = "wasm32"), stabby::stabby)]
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AbiOutcome<T> {
    /// Operation succeeded with value `T`.
    Ok(T),
    /// Operation failed with a structured [`AbiError`].
    Err(AbiError),
    /// Guest or host callback panicked; payload was safely caught and normalized.
    Panicked(AbiStr),
}

impl<T> AbiOutcome<T> {
    /// Returns `true` if the outcome is [`Self::Ok`].
    #[must_use]
    pub const fn is_ok(&self) -> bool {
        matches!(self, Self::Ok(_))
    }

    /// Returns `true` if the outcome is [`Self::Err`].
    #[must_use]
    pub const fn is_err(&self) -> bool {
        matches!(self, Self::Err(_))
    }

    /// Returns `true` if the outcome is [`Self::Panicked`].
    #[must_use]
    pub const fn is_panicked(&self) -> bool {
        matches!(self, Self::Panicked(_))
    }

    /// Converts this outcome into a standard `Result<T, AbiError>`, turning
    /// [`Self::Panicked`] into an [`AbiStatusCode::Internal`] error with code
    /// `"cordis/panic"`.
    pub fn into_result(self) -> Result<T, AbiError> {
        match self {
            Self::Ok(v) => Ok(v),
            Self::Err(e) => Err(e),
            Self::Panicked(msg) => Err(AbiError::new(AbiStatusCode::Internal, "cordis/panic", msg)),
        }
    }

    /// Transforms the `Ok` value while preserving `Err` and `Panicked`.
    pub fn map<U>(self, f: impl FnOnce(T) -> U) -> AbiOutcome<U> {
        match self {
            Self::Ok(v) => AbiOutcome::Ok(f(v)),
            Self::Err(e) => AbiOutcome::Err(e),
            Self::Panicked(p) => AbiOutcome::Panicked(p),
        }
    }
}

/// FFI-safe poll result returned by [`AbiFuture`](crate::future::AbiFuture).
#[repr(C, u8)]
#[cfg_attr(not(target_arch = "wasm32"), stabby::stabby)]
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum AbiPoll<T> {
    /// The future is not yet ready; its waker has been registered.
    Pending,
    /// The future completed with an [`AbiOutcome<T>`].
    Ready(AbiOutcome<T>),
}

/// Canonical Cordis v1 concrete wire codec bit identifier.
///
/// Maps cleanly to `cordis_core::event::WireCodecId` under the `core-bridge` feature.
#[repr(u8)]
#[cfg_attr(not(target_arch = "wasm32"), stabby::stabby)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum WireCodec {
    /// Universal self-describing text format (`JSON`, bit 0).
    Json = 1 << 0,
    /// Universal compact binary format (`CBOR`, bit 1).
    Cbor = 1 << 1,
    /// Zero-copy Rust-to-Rust format (`rkyv`, bit 2).
    Rkyv = 1 << 2,
    /// Compact universal binary wire format (`postcard`, bit 3).
    Postcard = 1 << 3,
}

impl WireCodec {
    /// Parses a single-bit mask into a [`WireCodec`], rejecting zero, multi-bit
    /// masks, and unknown bits (`count_ones() != 1` or bit `> 0x08`).
    #[must_use]
    pub const fn from_single_bit(bit: u8) -> Option<Self> {
        if bit.count_ones() != 1 {
            return None;
        }
        match bit {
            0x01 => Some(Self::Json),
            0x02 => Some(Self::Cbor),
            0x04 => Some(Self::Rkyv),
            0x08 => Some(Self::Postcard),
            _ => None,
        }
    }

    /// Returns the single-bit mask value (`1 << n`).
    #[must_use]
    pub const fn bit(self) -> u8 {
        self as u8
    }

    /// Returns a [`CodecMask`] containing only this codec.
    #[must_use]
    pub const fn into_mask(self) -> CodecMask {
        CodecMask(self as u8)
    }

    /// Returns the canonical lowercase codec name.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Json => "json",
            Self::Cbor => "cbor",
            Self::Rkyv => "rkyv",
            Self::Postcard => "postcard",
        }
    }
}

/// Validated bitmask of supported [`WireCodec`] values (upper nibble `> 0x0F`
/// is strictly forbidden).
#[repr(transparent)]
#[cfg_attr(not(target_arch = "wasm32"), stabby::stabby)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct CodecMask(u8);

impl CodecMask {
    /// Valid bit mask covering all 4 v1 wire codecs (`0x0F`).
    pub const ALL_BITS: u8 =
        (WireCodec::Json as u8) | (WireCodec::Cbor as u8) | (WireCodec::Rkyv as u8) | (WireCodec::Postcard as u8);

    /// Empty codec mask (no codecs supported).
    pub const EMPTY: Self = Self(0);
    /// Mask enabling all four v1 wire codecs (`Json | Cbor | Rkyv | Postcard`).
    pub const ALL: Self = Self(Self::ALL_BITS);
    /// Mask enabling universal polyglot codecs (`Json | Cbor`).
    pub const POLYGLOT: Self = Self((WireCodec::Json as u8) | (WireCodec::Cbor as u8));

    /// Constructs a validated [`CodecMask`], returning `None` if any unknown
    /// upper bit (`> 0x0F`) is set.
    #[must_use]
    pub const fn from_bits(bits: u8) -> Option<Self> {
        if (bits & !Self::ALL_BITS) != 0 {
            None
        } else {
            Some(Self(bits))
        }
    }

    /// Constructs a [`CodecMask`] containing a single [`WireCodec`].
    #[must_use]
    pub const fn from_codec(codec: WireCodec) -> Self {
        Self(codec.bit())
    }

    /// Returns the raw validated bitmask (`0x00..=0x0F`).
    #[must_use]
    pub const fn bits(self) -> u8 {
        self.0
    }

    /// Returns `true` if no codecs are set.
    #[must_use]
    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }

    /// Returns `true` if `codec` is present in this mask.
    #[must_use]
    pub const fn contains(self, codec: WireCodec) -> bool {
        (self.0 & codec.bit()) != 0
    }

    /// Returns the union of two codec masks.
    #[must_use]
    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    /// Returns the intersection of two codec masks.
    #[must_use]
    pub const fn intersection(self, other: Self) -> Self {
        Self(self.0 & other.0)
    }

    /// Selects the highest-priority codec from `preferred` supported by `self`.
    #[must_use]
    pub fn negotiate(self, preferred: &[WireCodec]) -> Option<WireCodec> {
        preferred.iter().copied().find(|&c| self.contains(c))
    }
}

/// Unified cross-boundary payload and recursion limits (single source of truth
/// across `cordis-plugin-sdk`, `cordis-executor`, and `cordis-loader`).
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub struct BoundaryLimits {
    /// Maximum service request/response payload size in bytes (16 MiB).
    pub max_payload_bytes: usize,
    /// Maximum event payload size in bytes (4 MiB).
    pub max_event_payload_bytes: usize,
    /// Maximum error diagnostic length in bytes (64 KiB).
    pub max_error_message_bytes: usize,
    /// Maximum CBOR / Postcard / JSON container nesting depth (64).
    pub max_nesting_depth: usize,
    /// Maximum service/event/method identifier length in bytes (256).
    pub max_identifier_bytes: usize,
}

impl BoundaryLimits {
    /// Canonical Cordis v1 cross-boundary limits.
    pub const DEFAULT: Self = Self {
        max_payload_bytes: 16 * 1024 * 1024,
        max_event_payload_bytes: 4 * 1024 * 1024,
        max_error_message_bytes: 64 * 1024,
        max_nesting_depth: 64,
        max_identifier_bytes: 256,
    };
}

impl Default for BoundaryLimits {
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// Deterministic 64-bit schema fingerprint carried across service publication
/// and invocation boundaries (replacing redundant string `contract_id` copies).
#[repr(transparent)]
#[cfg_attr(not(target_arch = "wasm32"), stabby::stabby)]
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Hash)]
pub struct ContractFingerprint(pub u64);

impl ContractFingerprint {
    /// Computes a deterministic 64-bit FNV-1a fingerprint from a schema/contract
    /// descriptor string at compile time or runtime.
    #[must_use]
    pub const fn from_schema(schema: &str) -> Self {
        let bytes = schema.as_bytes();
        let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
        let mut i = 0;
        while i < bytes.len() {
            hash ^= bytes[i] as u64;
            hash = hash.wrapping_mul(0x0100_0000_01b3);
            i += 1;
        }
        Self(hash)
    }

    /// Returns the raw `u64` fingerprint value.
    #[must_use]
    pub const fn as_u64(self) -> u64 {
        self.0
    }
}

/// Negotiate ABI version and capability bitmask between host and plugin.
///
/// Enforces:
/// - `plugin_major == host_major`
/// - `plugin_minor <= host_minor`
/// - `(plugin_required_caps & !host_caps) == 0`
///
/// Returns the negotiated capability intersection `(plugin_required_caps | plugin_optional_caps) & host_caps`.
pub const fn negotiate_abi(
    host_major: u16,
    host_minor: u16,
    host_caps: u64,
    plugin_major: u16,
    plugin_minor: u16,
    plugin_required_caps: u64,
    plugin_optional_caps: u64,
) -> Result<u64, AbiStatusCode> {
    if plugin_major != host_major || plugin_minor > host_minor {
        return Err(AbiStatusCode::AbiMismatch);
    }
    if (plugin_required_caps & !host_caps) != 0 {
        return Err(AbiStatusCode::AbiMismatch);
    }
    Ok((plugin_required_caps | plugin_optional_caps) & host_caps)
}

/// Standard W3C Trace Context propagated across plugin boundaries.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct W3cTraceContext {
    /// W3C `traceparent` header value.
    pub traceparent: Option<String>,
    /// W3C `tracestate` header value.
    pub tracestate: Option<String>,
}

/// Per-call metadata carried across every Cordis plugin boundary.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CallMeta {
    /// Optional relative deadline in milliseconds.
    pub deadline_ms: Option<u64>,
    /// W3C Trace Context for distributed tracing.
    pub trace: W3cTraceContext,
    /// Host-stamped direct caller plugin ID (read-only for callee; ignored and
    /// overwritten by the host on outbound calls to prevent spoofing).
    pub caller_plugin_id: Option<String>,
}

/// Canonical Host Capability Contract summarizing the negotiated runtime
/// version, capability mask, wire codecs, and safety limits.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct HostCapabilityContract {
    /// Host ABI major version.
    pub abi_major: u16,
    /// Host ABI minor version.
    pub abi_minor: u16,
    /// Supported host capability bitmask (`caps::CAP_*`).
    pub capabilities: u64,
    /// Supported wire codecs.
    pub codecs: CodecMask,
    /// Enforced boundary payload/depth limits.
    pub limits: BoundaryLimits,
}

impl HostCapabilityContract {
    /// Default v1 host capability contract supporting all v1 capabilities and codecs.
    pub const V1_DEFAULT: Self = Self {
        abi_major: ABI_MAJOR,
        abi_minor: ABI_MINOR,
        capabilities: caps::CAP_ALL_V1,
        codecs: CodecMask::ALL,
        limits: BoundaryLimits::DEFAULT,
    };
}

impl Default for HostCapabilityContract {
    fn default() -> Self {
        Self::V1_DEFAULT
    }
}
