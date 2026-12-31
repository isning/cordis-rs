//! Canonical zero-`serde` Cordis Plugin ABI v1 semantic contract.
//!
//! Defines the single source of truth for ABI status codes (`AbiStatusCode`),
//! structured outcomes/errors (`AbiOutcome`, `AbiError`), wire codecs
//! (`WireCodec`, `CodecMask`), cross-boundary limits (`BoundaryLimits`,
//! `MAX_STREAM_CREDIT`), non-zero contract fingerprints (`ContractFingerprint`),
//! backend-neutral `LogLevel`, and typed container/handle discriminants.
//!
//! All pure permission/manifest DTOs and validators are re-exported from
//! [`cordis_permissions_contract`] (with `serde` disabled).

use core::fmt;
use core::num::NonZeroU64;
use std::borrow::Cow;

use crate::bytes::AbiStr;
use crate::ffi_util::truncate_utf8_str;

pub use cordis_permissions_contract::{
    CallerPermissionCheck, ContainerDirKind, ContainerDirs, FsAccessMode, FsScopeRule,
    LocalizedText, MAX_LOCALIZED_TEXT_CHARS, PERMISSIONS_SCHEMA_VERSION, PermissionDefinition,
    PermissionEntitlements, PermissionId, PermissionLevel, PermissionRequirement,
    RESERVED_PERMISSION_NAMESPACES, is_reserved_permission_namespace, sanitize_localized_display,
    validate_custom_permission_id, validate_plugin_id, validate_relative_locales_path,
};

/// Frozen C-ABI v1 major version (`CORDIS_ABI_MAJOR`).
pub const ABI_MAJOR: u16 = 1;
/// Frozen C-ABI v1 minor version (`CORDIS_ABI_MINOR`).
pub const ABI_MINOR: u16 = 0;

/// Single source of truth for the maximum accumulated credit on any bounded
/// cross-boundary stream (`65_536`), aligned 1-to-1 with `cordis-core`.
pub const MAX_STREAM_CREDIT: u32 = 65_536;

/// Backend-neutral structured log severity level shared across `Static`,
/// `Stabby`, thin-waist `C-ABI` (`CORDIS_LOG_*`), and `Wasm` (`wit: log-level`).
#[repr(u8)]
#[cfg_attr(not(target_arch = "wasm32"), stabby::stabby)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum LogLevel {
    /// Error severity (`0`).
    Error = 0,
    /// Warning severity (`1`).
    Warn = 1,
    /// Info severity (`2`).
    Info = 2,
    /// Debug severity (`3`).
    Debug = 3,
    /// Trace severity (`4`).
    Trace = 4,
}

impl LogLevel {
    /// Parses a raw `u8` severity discriminant (`0..=4`).
    #[must_use]
    pub const fn from_u8(raw: u8) -> Option<Self> {
        match raw {
            0 => Some(Self::Error),
            1 => Some(Self::Warn),
            2 => Some(Self::Info),
            3 => Some(Self::Debug),
            4 => Some(Self::Trace),
            _ => None,
        }
    }

    /// Returns the raw `u8` severity discriminant (`0..=4`).
    #[must_use]
    pub const fn as_u8(self) -> u8 {
        self as u8
    }

    /// Returns the canonical lowercase level label.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Error => "error",
            Self::Warn => "warn",
            Self::Info => "info",
            Self::Debug => "debug",
            Self::Trace => "trace",
        }
    }
}

/// FFI-safe three-variant sandbox container directory selector (`0 = Data`,
/// `1 = Cache`, `2 = Tmp`), isomorphic to [`ContainerDirKind`].
#[repr(u8)]
#[cfg_attr(not(target_arch = "wasm32"), stabby::stabby)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AbiContainerDirKind {
    /// Persistent per-plugin data directory (`0`).
    Data = 0,
    /// Evictable per-plugin cache directory (`1`).
    Cache = 1,
    /// Ephemeral per-plugin temporary directory (`2`).
    Tmp = 2,
}

impl AbiContainerDirKind {
    /// Parses a raw `u32` C-ABI container directory discriminant (`0..=2`).
    #[must_use]
    pub const fn from_u32(raw: u32) -> Option<Self> {
        match raw {
            0 => Some(Self::Data),
            1 => Some(Self::Cache),
            2 => Some(Self::Tmp),
            _ => None,
        }
    }

    /// Returns the raw `u32` C-ABI container directory discriminant (`0..=2`).
    #[must_use]
    pub const fn as_u32(self) -> u32 {
        self as u32
    }
}

impl From<ContainerDirKind> for AbiContainerDirKind {
    #[inline]
    fn from(kind: ContainerDirKind) -> Self {
        match kind {
            ContainerDirKind::Data => Self::Data,
            ContainerDirKind::Cache => Self::Cache,
            ContainerDirKind::Tmp => Self::Tmp,
        }
    }
}

impl From<AbiContainerDirKind> for ContainerDirKind {
    #[inline]
    fn from(kind: AbiContainerDirKind) -> Self {
        match kind {
            AbiContainerDirKind::Data => Self::Data,
            AbiContainerDirKind::Cache => Self::Cache,
            AbiContainerDirKind::Tmp => Self::Tmp,
        }
    }
}

/// FFI-safe two-variant host handle kind selector passed to
/// `AbiHostVtable::drop_handle`.
#[repr(u8)]
#[cfg_attr(not(target_arch = "wasm32"), stabby::stabby)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum AbiHandleKind {
    /// Host `ServiceRealm` handle (`1`).
    ServiceRealm = 1,
    /// Host `Scope` handle (`2`).
    Scope = 2,
}

impl AbiHandleKind {
    /// Parses a raw `u8` handle kind tag (`1` or `2`).
    #[must_use]
    pub const fn from_u8(raw: u8) -> Option<Self> {
        match raw {
            1 => Some(Self::ServiceRealm),
            2 => Some(Self::Scope),
            _ => None,
        }
    }

    /// Returns the raw `u8` handle kind tag (`1` or `2`).
    #[must_use]
    pub const fn as_u8(self) -> u8 {
        self as u8
    }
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
    /// Resource quota exceeded (Wasm memory, fuel, stream limit, or payload limit).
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
    /// Exhaustive ordered slice of all 15 canonical [`AbiStatusCode`] variants.
    pub const ALL: [Self; 15] = [
        Self::Ok,
        Self::InvalidArg,
        Self::NotFound,
        Self::PermissionDenied,
        Self::Timeout,
        Self::Cancelled,
        Self::BackpressureFull,
        Self::QuotaExceeded,
        Self::Draining,
        Self::Internal,
        Self::AbiMismatch,
        Self::Unavailable,
        Self::CodecUnsupported,
        Self::PolledAfterCompletion,
        Self::CodecChanged,
    ];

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
        matches!(
            self,
            Self::Timeout | Self::BackpressureFull | Self::Draining | Self::CodecChanged
        )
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

    /// Strict 15-branch 1-to-1 inverse of [`Self::default_code`].
    ///
    /// Rejects all legacy non-canonical aliases (`None`).
    #[must_use]
    pub fn from_code(code: &str) -> Option<Self> {
        match code {
            "cordis/ok" => Some(Self::Ok),
            "cordis/invalid-arg" => Some(Self::InvalidArg),
            "cordis/not-found" => Some(Self::NotFound),
            "cordis/permission-denied" => Some(Self::PermissionDenied),
            "cordis/timeout" => Some(Self::Timeout),
            "cordis/cancelled" => Some(Self::Cancelled),
            "cordis/backpressure-full" => Some(Self::BackpressureFull),
            "cordis/quota-exceeded" => Some(Self::QuotaExceeded),
            "cordis/draining" => Some(Self::Draining),
            "cordis/internal" => Some(Self::Internal),
            "cordis/abi-mismatch" => Some(Self::AbiMismatch),
            "cordis/unavailable" => Some(Self::Unavailable),
            "cordis/codec-unsupported" => Some(Self::CodecUnsupported),
            "cordis/polled-after-completion" => Some(Self::PolledAfterCompletion),
            "cordis/event-codec-changed" => Some(Self::CodecChanged),
            _ => None,
        }
    }
}

/// Conversion into a `64 KiB`-bounded (`BoundaryLimits::DEFAULT.max_error_message_bytes`)
/// [`AbiStr`], truncating on a UTF-8 character boundary **before** allocating.
pub trait IntoBoundedAbiStr {
    /// Converts `self` into a UTF-8-safe `64 KiB`-bounded [`AbiStr`].
    fn into_bounded_abi_str(self) -> AbiStr;
}

impl IntoBoundedAbiStr for &str {
    #[inline]
    fn into_bounded_abi_str(self) -> AbiStr {
        AbiStr::from_str_truncated(self)
    }
}

impl IntoBoundedAbiStr for String {
    #[inline]
    fn into_bounded_abi_str(self) -> AbiStr {
        AbiStr::from_str_truncated(self.as_str())
    }
}

impl IntoBoundedAbiStr for &String {
    #[inline]
    fn into_bounded_abi_str(self) -> AbiStr {
        AbiStr::from_str_truncated(self.as_str())
    }
}

impl IntoBoundedAbiStr for Cow<'_, str> {
    #[inline]
    fn into_bounded_abi_str(self) -> AbiStr {
        AbiStr::from_str_truncated(self.as_ref())
    }
}

impl IntoBoundedAbiStr for AbiStr {
    #[inline]
    fn into_bounded_abi_str(self) -> AbiStr {
        if self.len() <= BoundaryLimits::DEFAULT.max_error_message_bytes {
            self
        } else {
            AbiStr::from_str_truncated(self.as_str())
        }
    }
}

/// Conversion into a `64 KiB`-bounded (`BoundaryLimits::DEFAULT.max_error_message_bytes`)
/// owned [`String`], truncating on a UTF-8 character boundary **before**
/// allocating (or truncating an owned `String` in place).
pub trait IntoBoundedString {
    /// Converts `self` into a UTF-8-safe `64 KiB`-bounded [`String`].
    fn into_bounded_string(self) -> String;
}

impl IntoBoundedString for &str {
    #[inline]
    fn into_bounded_string(self) -> String {
        truncate_utf8_str(self, BoundaryLimits::DEFAULT.max_error_message_bytes).to_owned()
    }
}

impl IntoBoundedString for String {
    #[inline]
    fn into_bounded_string(mut self) -> String {
        let max = BoundaryLimits::DEFAULT.max_error_message_bytes;
        if self.len() > max {
            let end = truncate_utf8_str(self.as_str(), max).len();
            self.truncate(end);
        }
        self
    }
}

impl IntoBoundedString for &String {
    #[inline]
    fn into_bounded_string(self) -> String {
        truncate_utf8_str(
            self.as_str(),
            BoundaryLimits::DEFAULT.max_error_message_bytes,
        )
        .to_owned()
    }
}

impl IntoBoundedString for Cow<'_, str> {
    #[inline]
    fn into_bounded_string(self) -> String {
        match self {
            Cow::Borrowed(s) => s.into_bounded_string(),
            Cow::Owned(s) => s.into_bounded_string(),
        }
    }
}

impl IntoBoundedString for AbiStr {
    #[inline]
    fn into_bounded_string(self) -> String {
        self.as_str().into_bounded_string()
    }
}

impl IntoBoundedString for &AbiStr {
    #[inline]
    fn into_bounded_string(self) -> String {
        self.as_str().into_bounded_string()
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
    /// Human-readable diagnostic message (`<= 64 KiB`).
    pub message: AbiStr,
}

impl AbiError {
    /// Constructs a new `64 KiB`-bounded [`AbiError`].
    #[must_use]
    pub fn new(
        status: AbiStatusCode,
        code: impl IntoBoundedAbiStr,
        message: impl IntoBoundedAbiStr,
    ) -> Self {
        let code_str = code.into_bounded_abi_str();
        let code = if code_str.is_empty() {
            AbiStr::from_str_slice(status.default_code())
        } else {
            code_str
        };
        Self {
            status,
            code,
            message: message.into_bounded_abi_str(),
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
    pub fn invalid_arg(message: impl IntoBoundedAbiStr) -> Self {
        Self::new(
            AbiStatusCode::InvalidArg,
            AbiStatusCode::InvalidArg.default_code(),
            message,
        )
    }

    /// Constructs an [`AbiStatusCode::NotFound`] error.
    #[must_use]
    pub fn not_found(message: impl IntoBoundedAbiStr) -> Self {
        Self::new(
            AbiStatusCode::NotFound,
            AbiStatusCode::NotFound.default_code(),
            message,
        )
    }

    /// Constructs an [`AbiStatusCode::PermissionDenied`] error.
    #[must_use]
    pub fn permission_denied(message: impl IntoBoundedAbiStr) -> Self {
        Self::new(
            AbiStatusCode::PermissionDenied,
            AbiStatusCode::PermissionDenied.default_code(),
            message,
        )
    }

    /// Constructs an [`AbiStatusCode::Timeout`] error.
    #[must_use]
    pub fn timeout(message: impl IntoBoundedAbiStr) -> Self {
        Self::new(
            AbiStatusCode::Timeout,
            AbiStatusCode::Timeout.default_code(),
            message,
        )
    }

    /// Constructs an [`AbiStatusCode::Cancelled`] error.
    #[must_use]
    pub fn cancelled(message: impl IntoBoundedAbiStr) -> Self {
        Self::new(
            AbiStatusCode::Cancelled,
            AbiStatusCode::Cancelled.default_code(),
            message,
        )
    }

    /// Constructs an [`AbiStatusCode::BackpressureFull`] error.
    #[must_use]
    pub fn backpressure_full(message: impl IntoBoundedAbiStr) -> Self {
        Self::new(
            AbiStatusCode::BackpressureFull,
            AbiStatusCode::BackpressureFull.default_code(),
            message,
        )
    }

    /// Constructs an [`AbiStatusCode::QuotaExceeded`] error.
    #[must_use]
    pub fn quota_exceeded(message: impl IntoBoundedAbiStr) -> Self {
        Self::new(
            AbiStatusCode::QuotaExceeded,
            AbiStatusCode::QuotaExceeded.default_code(),
            message,
        )
    }

    /// Constructs an [`AbiStatusCode::Draining`] error.
    #[must_use]
    pub fn draining(message: impl IntoBoundedAbiStr) -> Self {
        Self::new(
            AbiStatusCode::Draining,
            AbiStatusCode::Draining.default_code(),
            message,
        )
    }

    /// Constructs an [`AbiStatusCode::Internal`] error.
    #[must_use]
    pub fn internal(message: impl IntoBoundedAbiStr) -> Self {
        Self::new(
            AbiStatusCode::Internal,
            AbiStatusCode::Internal.default_code(),
            message,
        )
    }

    /// Constructs an [`AbiStatusCode::AbiMismatch`] error.
    #[must_use]
    pub fn abi_mismatch(message: impl IntoBoundedAbiStr) -> Self {
        Self::new(
            AbiStatusCode::AbiMismatch,
            AbiStatusCode::AbiMismatch.default_code(),
            message,
        )
    }

    /// Constructs an [`AbiStatusCode::Unavailable`] error.
    #[must_use]
    pub fn unavailable(message: impl IntoBoundedAbiStr) -> Self {
        Self::new(
            AbiStatusCode::Unavailable,
            AbiStatusCode::Unavailable.default_code(),
            message,
        )
    }

    /// Constructs an [`AbiStatusCode::CodecUnsupported`] error.
    #[must_use]
    pub fn codec_unsupported(message: impl IntoBoundedAbiStr) -> Self {
        Self::new(
            AbiStatusCode::CodecUnsupported,
            AbiStatusCode::CodecUnsupported.default_code(),
            message,
        )
    }

    /// Constructs an [`AbiStatusCode::CodecChanged`] error.
    #[must_use]
    pub fn codec_changed(message: impl IntoBoundedAbiStr) -> Self {
        Self::new(
            AbiStatusCode::CodecChanged,
            AbiStatusCode::CodecChanged.default_code(),
            message,
        )
    }

    /// Constructs an [`AbiStatusCode::Internal`] error representing a caught
    /// guest or callback panic (`default_code` `"cordis/internal"`).
    #[must_use]
    pub fn plugin_panicked(message: impl IntoBoundedAbiStr) -> Self {
        Self::internal(message)
    }

    /// Ensures both `code` and `message` buffers are host-owned and bounded to
    /// `64 KiB` before copying (anti-`dlclose` UAF & anti-OOM).
    #[must_use]
    pub fn ensure_host_owned(&self) -> Self {
        Self {
            status: self.status,
            code: self.code.ensure_host_owned_truncated(),
            message: self.message.ensure_host_owned_truncated(),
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
    /// [`Self::Panicked`] into [`AbiError::plugin_panicked`].
    pub fn into_result(self) -> Result<T, AbiError> {
        match self {
            Self::Ok(v) => Ok(v),
            Self::Err(e) => Err(e),
            Self::Panicked(msg) => {
                Err(AbiError::plugin_panicked(msg.ensure_host_owned_truncated()))
            }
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
    pub const ALL_BITS: u8 = 0x0F;

    /// Empty codec mask (no codecs supported).
    pub const EMPTY: Self = Self(0);
    /// Mask enabling all four v1 wire codecs (`Json | Cbor | Rkyv | Postcard`).
    pub const ALL: Self = Self(Self::ALL_BITS);
    /// Mask enabling universal polyglot codecs (`Json | Cbor`).
    pub const POLYGLOT: Self = Self(0x03);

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

    /// Byte-level JSON container nesting-depth scanner (`{` / `[` outside string
    /// literals), enforcing `depth <= max_depth` **before** invoking any
    /// recursive parser.
    pub fn validate_json_nesting_depth(bytes: &[u8], max_depth: usize) -> Result<(), AbiError> {
        let mut depth: usize = 0;
        let mut in_string = false;
        let mut escaped = false;
        for &b in bytes {
            if in_string {
                if escaped {
                    escaped = false;
                } else if b == b'\\' {
                    escaped = true;
                } else if b == b'"' {
                    in_string = false;
                }
                continue;
            }
            match b {
                b'"' => in_string = true,
                b'{' | b'[' => {
                    depth = depth.saturating_add(1);
                    if depth > max_depth {
                        return Err(AbiError::invalid_arg(format!(
                            "JSON nesting depth exceeds limit {max_depth}"
                        )));
                    }
                }
                b'}' | b']' => {
                    depth = depth.saturating_sub(1);
                }
                _ => {}
            }
        }
        Ok(())
    }
}

impl Default for BoundaryLimits {
    fn default() -> Self {
        Self::DEFAULT
    }
}

/// Non-zero deterministic 64-bit schema fingerprint carried across service
/// publication and invocation boundaries.
///
/// Intentionally does **not** implement `Default` (`0` is never a valid
/// [`ContractFingerprint`]; absence is represented via `Option<ContractFingerprint>`).
#[repr(transparent)]
#[cfg_attr(not(target_arch = "wasm32"), stabby::stabby)]
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct ContractFingerprint(pub NonZeroU64);

impl ContractFingerprint {
    /// Wraps a raw `u64`, returning `None` when `raw == 0`.
    #[must_use]
    pub const fn new(raw: u64) -> Option<Self> {
        match NonZeroU64::new(raw) {
            Some(nz) => Some(Self(nz)),
            None => None,
        }
    }

    /// Wraps a verified [`NonZeroU64`].
    #[must_use]
    pub const fn from_nonzero(nz: NonZeroU64) -> Self {
        Self(nz)
    }

    /// Computes a deterministic non-zero 64-bit FNV-1a fingerprint from a
    /// schema/contract descriptor string at compile time or runtime (`0 -> 1`).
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
        let non_zero = if hash == 0 { 1 } else { hash };
        // SAFETY: `non_zero` is guaranteed `!= 0`.
        Self(unsafe { NonZeroU64::new_unchecked(non_zero) })
    }

    /// Returns the underlying [`NonZeroU64`].
    #[must_use]
    pub const fn get(self) -> NonZeroU64 {
        self.0
    }

    /// Returns the raw non-zero `u64` fingerprint value.
    #[must_use]
    pub const fn as_u64(self) -> u64 {
        self.0.get()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashSet;

    // =========================================================================
    // 1. Runner & Rig
    // =========================================================================

    struct StatusBijectionRow {
        variant: AbiStatusCode,
        raw: u32,
        code: &'static str,
        retryable: bool,
    }

    const fn exhaustive_status_row(status: AbiStatusCode) -> StatusBijectionRow {
        // Wildcard-free match locking all 15 variants at compile time.
        match status {
            AbiStatusCode::Ok => StatusBijectionRow {
                variant: status,
                raw: 0,
                code: "cordis/ok",
                retryable: false,
            },
            AbiStatusCode::InvalidArg => StatusBijectionRow {
                variant: status,
                raw: 1,
                code: "cordis/invalid-arg",
                retryable: false,
            },
            AbiStatusCode::NotFound => StatusBijectionRow {
                variant: status,
                raw: 2,
                code: "cordis/not-found",
                retryable: false,
            },
            AbiStatusCode::PermissionDenied => StatusBijectionRow {
                variant: status,
                raw: 3,
                code: "cordis/permission-denied",
                retryable: false,
            },
            AbiStatusCode::Timeout => StatusBijectionRow {
                variant: status,
                raw: 4,
                code: "cordis/timeout",
                retryable: true,
            },
            AbiStatusCode::Cancelled => StatusBijectionRow {
                variant: status,
                raw: 5,
                code: "cordis/cancelled",
                retryable: false,
            },
            AbiStatusCode::BackpressureFull => StatusBijectionRow {
                variant: status,
                raw: 6,
                code: "cordis/backpressure-full",
                retryable: true,
            },
            AbiStatusCode::QuotaExceeded => StatusBijectionRow {
                variant: status,
                raw: 7,
                code: "cordis/quota-exceeded",
                retryable: false,
            },
            AbiStatusCode::Draining => StatusBijectionRow {
                variant: status,
                raw: 8,
                code: "cordis/draining",
                retryable: true,
            },
            AbiStatusCode::Internal => StatusBijectionRow {
                variant: status,
                raw: 9,
                code: "cordis/internal",
                retryable: false,
            },
            AbiStatusCode::AbiMismatch => StatusBijectionRow {
                variant: status,
                raw: 10,
                code: "cordis/abi-mismatch",
                retryable: false,
            },
            AbiStatusCode::Unavailable => StatusBijectionRow {
                variant: status,
                raw: 11,
                code: "cordis/unavailable",
                retryable: false,
            },
            AbiStatusCode::CodecUnsupported => StatusBijectionRow {
                variant: status,
                raw: 12,
                code: "cordis/codec-unsupported",
                retryable: false,
            },
            AbiStatusCode::PolledAfterCompletion => StatusBijectionRow {
                variant: status,
                raw: 13,
                code: "cordis/polled-after-completion",
                retryable: false,
            },
            AbiStatusCode::CodecChanged => StatusBijectionRow {
                variant: status,
                raw: 14,
                code: "cordis/event-codec-changed",
                retryable: true,
            },
        }
    }

    struct JsonDepthCase {
        name: &'static str,
        payload: Vec<u8>,
        max_depth: usize,
        expect_ok: bool,
    }

    // =========================================================================
    // 2. Positive & Single-Field Perturbation Table
    // =========================================================================

    #[test]
    fn exhaustive_fifteen_variant_status_code_bijection_and_distinct_codes_hold() {
        let mut failures = Vec::new();
        let mut seen_codes = HashSet::new();

        for variant in AbiStatusCode::ALL {
            let row = exhaustive_status_row(variant);
            if (row.variant as u32) != row.raw {
                failures.push(format!("{variant:?}: discriminant != {}", row.raw));
            }
            if AbiStatusCode::from_u32(row.raw) != Some(row.variant) {
                failures.push(format!("{variant:?}: from_u32({}) mismatch", row.raw));
            }
            if row.variant.default_code() != row.code || row.code.is_empty() {
                failures.push(format!("{variant:?}: default_code != {}", row.code));
            }
            if !seen_codes.insert(row.code) {
                failures.push(format!("duplicate default_code `{}`", row.code));
            }
            if AbiStatusCode::from_code(row.code) != Some(row.variant) {
                failures.push(format!("{variant:?}: from_code(`{}`) mismatch", row.code));
            }
            if row.variant.is_retryable() != row.retryable {
                failures.push(format!("{variant:?}: is_retryable mismatch"));
            }
        }
        assert_eq!(seen_codes.len(), 15);
        assert!(failures.is_empty(), "{}", failures.join("\n"));
    }

    #[test]
    fn boundary_limits_log_level_container_dir_and_handle_kind_tables_hold() {
        let d = BoundaryLimits::DEFAULT;
        assert_eq!(d.max_payload_bytes, 16 * 1024 * 1024);
        assert_eq!(d.max_event_payload_bytes, 4 * 1024 * 1024);
        assert_eq!(d.max_error_message_bytes, 64 * 1024);
        assert_eq!(d.max_nesting_depth, 64);
        assert_eq!(d.max_identifier_bytes, 256);
        assert_eq!(MAX_STREAM_CREDIT, 65_536);

        for (raw, lvl, label) in [
            (0u8, LogLevel::Error, "error"),
            (1, LogLevel::Warn, "warn"),
            (2, LogLevel::Info, "info"),
            (3, LogLevel::Debug, "debug"),
            (4, LogLevel::Trace, "trace"),
        ] {
            assert_eq!(LogLevel::from_u8(raw), Some(lvl));
            assert_eq!(lvl.as_u8(), raw);
            assert_eq!(lvl.as_str(), label);
        }
        assert_eq!(LogLevel::from_u8(5), None);

        for (raw, abi_kind, contract_kind) in [
            (0u32, AbiContainerDirKind::Data, ContainerDirKind::Data),
            (1, AbiContainerDirKind::Cache, ContainerDirKind::Cache),
            (2, AbiContainerDirKind::Tmp, ContainerDirKind::Tmp),
        ] {
            assert_eq!(AbiContainerDirKind::from_u32(raw), Some(abi_kind));
            assert_eq!(abi_kind.as_u32(), raw);
            assert_eq!(AbiContainerDirKind::from(contract_kind), abi_kind);
            assert_eq!(ContainerDirKind::from(abi_kind), contract_kind);
        }
        assert_eq!(AbiContainerDirKind::from_u32(3), None);

        assert_eq!(AbiHandleKind::from_u8(1), Some(AbiHandleKind::ServiceRealm));
        assert_eq!(AbiHandleKind::from_u8(2), Some(AbiHandleKind::Scope));
        assert_eq!(AbiHandleKind::from_u8(0), None);
        assert_eq!(AbiHandleKind::from_u8(3), None);
    }

    // =========================================================================
    // 3. Boundary & Fail-Closed Table
    // =========================================================================

    #[test]
    fn status_from_u32_from_code_and_contract_fingerprint_reject_out_of_domain_inputs() {
        for bad_raw in [15u32, 16, 255, u32::MAX] {
            assert_eq!(AbiStatusCode::from_u32(bad_raw), None);
        }
        for non_canonical in [
            "",
            "cordis/panic",
            "cordis/stale-generation",
            "cordis/service-unavailable",
            "cordis/unknown",
            "CORDIS/OK",
        ] {
            assert_eq!(
                AbiStatusCode::from_code(non_canonical),
                None,
                "non-canonical code `{non_canonical}` must be rejected"
            );
        }

        assert_eq!(ContractFingerprint::new(0), None);
        let fp = ContractFingerprint::from_schema("cordis.test.EchoService");
        assert_eq!(ContractFingerprint::new(fp.as_u64()), Some(fp));
        assert_ne!(
            fp,
            ContractFingerprint::from_schema("cordis.test.OtherService")
        );
    }

    #[test]
    fn json_nesting_depth_and_abi_outcome_bounded_error_tables_hold() {
        let cases = [
            JsonDepthCase {
                name: "exact_64_nested_arrays_accepted",
                payload: format!("{}{}", "[".repeat(64), "]".repeat(64)).into_bytes(),
                max_depth: 64,
                expect_ok: true,
            },
            JsonDepthCase {
                name: "65_nested_arrays_rejected",
                payload: format!("{}{}", "[".repeat(65), "]".repeat(65)).into_bytes(),
                max_depth: 64,
                expect_ok: false,
            },
            JsonDepthCase {
                name: "brackets_inside_escaped_string_ignored",
                payload: format!("\"{}\"", "\\\"[[[[[[".repeat(32)).into_bytes(),
                max_depth: 2,
                expect_ok: true,
            },
        ];
        let mut failures = Vec::new();
        for case in &cases {
            let res = BoundaryLimits::validate_json_nesting_depth(&case.payload, case.max_depth);
            if res.is_ok() != case.expect_ok {
                failures.push(format!("json_depth `{}`: got {res:?}", case.name));
            }
        }
        assert!(failures.is_empty(), "{}", failures.join("\n"));

        // AbiOutcome::map & into_result 3-state verification + 64 KiB pre-truncation
        assert_eq!(AbiOutcome::Ok(21u32).map(|x| x * 2), AbiOutcome::Ok(42));
        let err_out: AbiOutcome<u32> =
            AbiOutcome::Err(AbiError::new(AbiStatusCode::NotFound, "", "missing"));
        assert!(err_out.is_err() && !err_out.is_ok() && !err_out.is_panicked());
        let mapped_err = err_out.map(|x| x + 1).into_result().unwrap_err();
        assert_eq!(mapped_err.code.as_str(), "cordis/not-found");

        let max_msg = BoundaryLimits::DEFAULT.max_error_message_bytes;
        let huge = format!("{}🦀overflow", "a".repeat(max_msg - 1));
        let panicked: AbiOutcome<()> = AbiOutcome::Panicked(AbiStr::from_string(huge.clone()));
        assert!(panicked.is_panicked());
        let conv = panicked.into_result().unwrap_err();
        assert_eq!(conv.status, AbiStatusCode::Internal);
        assert_eq!(conv.code.as_str(), "cordis/internal");
        assert_eq!(conv.message.len(), max_msg - 1);
        assert_eq!(huge.into_bounded_string().len(), max_msg - 1);

        // Exhaustive AbiStatusCode::as_u8, WireCodec helpers, BoundaryLimits::default,
        // ContractFingerprint::from_nonzero/get, IntoBoundedAbiStr/IntoBoundedString,
        // and all AbiError convenience constructors + Display + ensure_host_owned.
        assert_eq!(
            AbiStatusCode::from_u32(AbiStatusCode::Timeout as u32),
            Some(AbiStatusCode::Timeout)
        );
        assert_eq!(BoundaryLimits::default(), BoundaryLimits::DEFAULT);
        let nz = NonZeroU64::new(0x1234_5678_9ABC_DEF0).unwrap();
        let fp = ContractFingerprint::from_nonzero(nz);
        assert_eq!(fp.get(), nz);
        for (codec, label) in [
            (WireCodec::Json, "json"),
            (WireCodec::Cbor, "cbor"),
            (WireCodec::Rkyv, "rkyv"),
            (WireCodec::Postcard, "postcard"),
        ] {
            assert_eq!(codec.as_str(), label);
            assert!(codec.into_mask().contains(codec));
        }
        assert_eq!(
            CodecMask::ALL_BITS,
            (WireCodec::Json as u8)
                | (WireCodec::Cbor as u8)
                | (WireCodec::Rkyv as u8)
                | (WireCodec::Postcard as u8)
        );
        assert_eq!(
            CodecMask::POLYGLOT,
            CodecMask::from_bits((WireCodec::Json as u8) | (WireCodec::Cbor as u8)).unwrap()
        );
        assert_eq!(CodecMask::from_bits(0x80), None);
        let cow_b: std::borrow::Cow<'_, str> = std::borrow::Cow::Borrowed("borrowed");
        let cow_o: std::borrow::Cow<'_, str> = std::borrow::Cow::Owned("owned".to_owned());
        assert_eq!(cow_b.clone().into_bounded_abi_str().as_str(), "borrowed");
        assert_eq!(cow_b.into_bounded_string(), "borrowed");
        assert_eq!(cow_o.into_bounded_string(), "owned");
        let box_s: Box<str> = "boxed".into();
        assert_eq!(box_s.into_bounded_abi_str().as_str(), "boxed");
        let arc_s: std::sync::Arc<str> = "arced".into();
        assert_eq!(arc_s.as_ref().into_bounded_string(), "arced");
        let abistr_s = AbiStr::from("abistr");
        assert_eq!(abistr_s.clone().into_bounded_string(), "abistr");
        assert_eq!((&abistr_s).into_bounded_string(), "abistr");

        for (err, expected_status) in [
            (AbiError::timeout("t"), AbiStatusCode::Timeout),
            (AbiError::cancelled("c"), AbiStatusCode::Cancelled),
            (
                AbiError::backpressure_full("b"),
                AbiStatusCode::BackpressureFull,
            ),
            (AbiError::quota_exceeded("q"), AbiStatusCode::QuotaExceeded),
            (AbiError::abi_mismatch("m"), AbiStatusCode::AbiMismatch),
            (AbiError::codec_changed("cc"), AbiStatusCode::CodecChanged),
        ] {
            assert_eq!(err.status, expected_status);
            let owned = err.ensure_host_owned();
            assert_eq!(owned.status, expected_status);
            assert!(format!("{owned}").contains(owned.code.as_str()));
        }
        assert_eq!(AbiOutcome::<u32>::Ok(7).into_result().unwrap(), 7);
        assert!(
            AbiOutcome::<u32>::Panicked(AbiStr::from("boom"))
                .map(|x| x + 1)
                .is_panicked()
        );
    }
}
