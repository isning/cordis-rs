//! Runtime-local diagnostic logging through exact exporter occurrences.
//!
//! [`Logger`] is a core foundation facility, not a Service. Each call assigns a
//! monotonic Runtime-local sequence (and optional wall-clock [`SystemTime`],
//! `None` on clockless `wasm32-unknown-unknown` targets), snapshots the current
//! copy-on-write exporter slice (`O(1)` zero-allocation fast return when empty),
//! and filters/invokes occurrences with no exporter-store lock held. Exporter
//! registrations are exact, generation-owned occurrences controlled by move-only
//! [`ExporterRegistration`] capabilities.

use crate::context::Context;
use crate::runtime::fetch_checked_add_one_u64;
use parking_lot::Mutex;
use std::cell::RefCell;
use std::collections::VecDeque;
use std::fmt;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::SystemTime;

/// Semantic log severity, ordered from least to most severe.
///
/// This is intentionally not a numeric enum: callers can compare semantic
/// severities but cannot reinterpret one as a wire/storage integer.
#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub struct Level(LevelKind);

#[derive(Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum LevelKind {
    Debug,
    Info,
    Warn,
    Error,
}

impl Level {
    /// Verbose diagnostic detail.
    #[allow(non_upper_case_globals)]
    pub const Debug: Self = Self(LevelKind::Debug);
    /// Routine operational message.
    #[allow(non_upper_case_globals)]
    pub const Info: Self = Self(LevelKind::Info);
    /// Recoverable anomaly worth surfacing.
    #[allow(non_upper_case_globals)]
    pub const Warn: Self = Self(LevelKind::Warn);
    /// Operation-blocking failure.
    #[allow(non_upper_case_globals)]
    pub const Error: Self = Self(LevelKind::Error);

    /// Stable lower-case severity name.
    pub fn as_str(self) -> &'static str {
        match self.0 {
            LevelKind::Debug => "debug",
            LevelKind::Info => "info",
            LevelKind::Warn => "warn",
            LevelKind::Error => "error",
        }
    }
}

impl fmt::Debug for Level {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(match self.0 {
            LevelKind::Debug => "Debug",
            LevelKind::Info => "Info",
            LevelKind::Warn => "Warn",
            LevelKind::Error => "Error",
        })
    }
}

/// One immutable Runtime-local log record.
#[derive(Debug, Clone)]
pub struct LogRecord {
    sequence: u64,
    timestamp: Option<SystemTime>,
    channel: String,
    level: Level,
    text: String,
}

impl LogRecord {
    /// Runtime-local record-assignment sequence.
    pub fn sequence(&self) -> u64 {
        self.sequence
    }
    /// Wall-clock time captured when this record was assigned, or `None` on
    /// clockless `wasm32-unknown-unknown` targets where causal order is carried
    /// by [`Self::sequence`].
    pub fn timestamp(&self) -> Option<SystemTime> {
        self.timestamp
    }
    /// Logger channel that emitted this record.
    pub fn channel(&self) -> &str {
        &self.channel
    }
    /// Semantic record severity.
    pub fn level(&self) -> Level {
        self.level
    }
    /// Rendered record text.
    pub fn text(&self) -> &str {
        &self.text
    }
}

#[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
fn capture_timestamp() -> Option<SystemTime> {
    None
}

#[cfg(not(all(target_arch = "wasm32", target_os = "unknown")))]
fn capture_timestamp() -> Option<SystemTime> {
    Some(SystemTime::now())
}

/// A sink for immutable log records.
///
/// `min_level(channel) == None` means use [`Exporter::default_level`].
/// Logger invokes filtering and export only after releasing its occurrence-store
/// lock, and contains callback panics per occurrence so one broken exporter
/// cannot block later attempts. An exporter must not panic when dropped;
/// containment of such a destructor panic is best-effort only (ADR 0041).
pub trait Exporter: Send + Sync {
    /// Receive one record that passed this exporter's threshold.
    fn export(&self, record: &LogRecord);
    /// Optional channel-specific threshold; `None` falls back to the default.
    fn min_level(&self, _channel: &str) -> Option<Level> {
        None
    }
    /// Fallback threshold for channels without an override.
    fn default_level(&self) -> Level {
        Level::Info
    }
}

/// A named Runtime logging channel sharing one Runtime-wide exporter set.
#[derive(Clone)]
pub struct Logger {
    name: String,
    service: Arc<LoggerService>,
}

impl fmt::Debug for Logger {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("Logger").field("name", &self.name).finish()
    }
}

thread_local! {
    static EXPORTER_CALLBACK_STACK: RefCell<Vec<usize>> = const { RefCell::new(Vec::new()) };
}

impl Logger {
    /// Assign one immutable record and synchronously attempt the current exporter snapshot.
    pub fn log(&self, level: Level, text: impl fmt::Display) {
        let sequence = self.service.next_sequence();
        self.service.dispatch_raw(sequence, &self.name, level, text);
    }
    /// Log at [`Level::Error`].
    pub fn error(&self, text: impl fmt::Display) {
        self.log(Level::Error, text);
    }
    /// Log at [`Level::Warn`].
    pub fn warn(&self, text: impl fmt::Display) {
        self.log(Level::Warn, text);
    }
    /// Log at [`Level::Info`].
    pub fn info(&self, text: impl fmt::Display) {
        self.log(Level::Info, text);
    }
    /// Log at [`Level::Debug`].
    pub fn debug(&self, text: impl fmt::Display) {
        self.log(Level::Debug, text);
    }
    /// Derive another channel over the same Runtime exporter set.
    #[must_use = "a derived logger that is dropped logs nothing"]
    pub fn with_name(&self, name: impl Into<String>) -> Logger {
        Logger {
            name: name.into(),
            service: self.service.clone(),
        }
    }
    #[cfg(feature = "internal-api")]
    pub(crate) fn for_fiber(&self, fiber_name: &str) -> Logger {
        self.service.logger_for_fiber(fiber_name)
    }
    /// This logger's channel name.
    pub fn name(&self) -> &str {
        &self.name
    }
    #[cfg(test)]
    pub(crate) fn new_for_test(service: Arc<LoggerService>) -> Self {
        Self {
            name: "contained-test".to_owned(),
            service,
        }
    }
}

/// Rejection for zero-capacity [`BufferExporter`] construction.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("buffer_size must be greater than zero")]
pub struct BufferSizeZero;

/// Explicitly installed bounded in-memory exporter.
///
/// Records are retained in exporter receipt order, oldest to newest. This type
/// intentionally has no `Clone`, `Default`, serde, or automatic installation.
pub struct BufferExporter {
    capacity: usize,
    buffer: Mutex<VecDeque<LogRecord>>,
    min_level: Level,
}

impl BufferExporter {
    /// Construct an opt-in bounded buffer with a nonzero capacity.
    pub fn new(capacity: usize, min_level: Level) -> std::result::Result<Self, BufferSizeZero> {
        if capacity == 0 {
            return Err(BufferSizeZero);
        }
        Ok(Self {
            capacity,
            buffer: Mutex::new(VecDeque::new()),
            min_level,
        })
    }
    /// Snapshot retained records in receipt order, oldest first.
    pub fn snapshot(&self) -> Vec<LogRecord> {
        self.buffer.lock().iter().cloned().collect()
    }
    /// Remove all retained records.
    pub fn clear(&self) {
        self.buffer.lock().clear();
    }
}

impl Exporter for BufferExporter {
    fn export(&self, record: &LogRecord) {
        let mut buffer = self.buffer.lock();
        if buffer.len() == self.capacity {
            buffer.pop_front();
        }
        buffer.push_back(record.clone());
    }
    fn default_level(&self) -> Level {
        self.min_level
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ExporterKey(u64);

#[derive(Clone)]
struct ExporterOccurrence {
    key: ExporterKey,
    exporter: Arc<dyn Exporter>,
}

/// Move-only control for one exact exporter occurrence.
///
/// Dropping this value is inert: generation cleanup remains the owner of an
/// unremoved occurrence. [`remove`](Self::remove) consumes the control.
pub struct ExporterRegistration {
    service: Arc<LoggerService>,
    key: ExporterKey,
    fiber: std::sync::Weak<crate::fiber::Fiber>,
    token: crate::effect::DisposableToken,
}

impl fmt::Debug for ExporterRegistration {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("ExporterRegistration")
            .finish_non_exhaustive()
    }
}

impl ExporterRegistration {
    /// Remove this exact occurrence if it is still current and reclaim its
    /// generation disposable slot (`AP-57`).
    #[must_use]
    pub fn remove(self) -> bool {
        if let Some(fiber) = self.fiber.upgrade() {
            drop(fiber.remove_disposable(self.token));
        }
        self.service.remove_exporter(self.key)
    }
}

pub(crate) struct LoggerService {
    sequence: AtomicU64,
    exporter_sequence: AtomicU64,
    exporters: Mutex<Arc<Vec<ExporterOccurrence>>>,
}

impl Default for LoggerService {
    fn default() -> Self {
        Self {
            sequence: AtomicU64::new(0),
            exporter_sequence: AtomicU64::new(0),
            exporters: Mutex::new(Arc::new(Vec::new())),
        }
    }
}

fn release_exporter_snapshot(snapshot: Arc<Vec<ExporterOccurrence>>) {
    if let Some(entries) = Arc::into_inner(snapshot) {
        for entry in entries {
            crate::contained::contain("log exporter drop", None, || drop(entry));
        }
    }
}

impl LoggerService {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    pub(crate) fn logger_for_fiber(self: &Arc<Self>, fiber_name: &str) -> Logger {
        Logger {
            name: hyphenate(fiber_name),
            service: self.clone(),
        }
    }

    fn next_sequence(&self) -> u64 {
        fetch_checked_add_one_u64(&self.sequence, Ordering::Relaxed)
            .expect("log record sequence space exhausted")
            + 1
    }

    pub(crate) fn reserve_exporter(&self) -> ExporterKey {
        let previous = fetch_checked_add_one_u64(&self.exporter_sequence, Ordering::Relaxed)
            .expect("exporter occurrence identity space exhausted");
        ExporterKey(previous + 1)
    }

    pub(crate) fn insert_reserved(&self, key: ExporterKey, exporter: Arc<dyn Exporter>) {
        let previous = {
            let mut guard = self.exporters.lock();
            let mut next = Vec::with_capacity(guard.len() + 1);
            next.extend(guard.iter().cloned());
            next.push(ExporterOccurrence { key, exporter });
            std::mem::replace(&mut *guard, Arc::new(next))
        };
        release_exporter_snapshot(previous);
    }

    fn remove_exporter(&self, key: ExporterKey) -> bool {
        let previous = {
            let mut guard = self.exporters.lock();
            let Some(index) = guard.iter().position(|entry| entry.key == key) else {
                return false;
            };
            let mut next = Vec::with_capacity(guard.len() - 1);
            for (i, entry) in guard.iter().enumerate() {
                if i != index {
                    next.push(entry.clone());
                }
            }
            Some(std::mem::replace(&mut *guard, Arc::new(next)))
        };
        // Release the old snapshot outside the exporter-store lock with per-entry
        // panic containment so user `Exporter::drop` callbacks cannot deadlock or abort.
        if let Some(previous) = previous {
            release_exporter_snapshot(previous);
        }
        true
    }

    fn dispatch_raw(&self, sequence: u64, channel: &str, level: Level, text: impl fmt::Display) {
        let identity = self as *const Self as usize;
        if EXPORTER_CALLBACK_STACK.with(|stack| stack.borrow().contains(&identity)) {
            crate::contained::report_text(
                None,
                format!(
                    "cordis: reentrant log suppressed [{}] {}: {}",
                    level.as_str(),
                    channel,
                    text
                ),
            );
            return;
        }
        let snapshot = {
            let guard = self.exporters.lock();
            if guard.is_empty() {
                return;
            }
            Arc::clone(&*guard)
        };
        let record = LogRecord {
            sequence,
            timestamp: capture_timestamp(),
            channel: channel.to_owned(),
            level,
            text: text.to_string(),
        };
        for entry in snapshot.iter() {
            let exporter = &entry.exporter;
            crate::contained::contain("log exporter", None, || {
                EXPORTER_CALLBACK_STACK.with(|stack| {
                    struct Reset<'a>(&'a RefCell<Vec<usize>>, usize);
                    impl Drop for Reset<'_> {
                        fn drop(&mut self) {
                            let popped = self.0.borrow_mut().pop();
                            debug_assert_eq!(popped, Some(self.1));
                        }
                    }
                    stack.borrow_mut().push(identity);
                    let _reset = Reset(stack, identity);
                    let threshold = exporter
                        .min_level(record.channel())
                        .unwrap_or_else(|| exporter.default_level());
                    if record.level() >= threshold {
                        exporter.export(&record);
                    }
                });
            });
        }
        // Multiple exporters may remove their own occurrences inside `export()`,
        // making `snapshot` the final owner of several `Arc<dyn Exporter>` values.
        // Drop each entry in its own containment boundary so two panicking
        // destructors cannot compound into a double-panic process abort.
        release_exporter_snapshot(snapshot);
    }
}

impl Context {
    /// Obtain the current Fiber's default hyphenated Logger channel.
    pub fn logger(&self) -> Logger {
        self.root.logger.logger_for_fiber(&self.fiber.name)
    }

    /// Atomically publish one exact exporter occurrence and generation cleanup.
    pub fn add_exporter(
        &self,
        exporter: Arc<dyn Exporter>,
    ) -> std::result::Result<ExporterRegistration, crate::effect::EffectRegistrationError> {
        let service = self.root.logger.clone();
        let key = service.reserve_exporter();
        let mut step = ExporterPublish {
            service: &self.root.logger,
            key,
            exporter: Some(exporter),
        };
        let cleanup_service = service.clone();
        let (token, ()) = crate::gated::push_gated(
            self.fiber(),
            crate::effect::sync_cleanup(move || {
                cleanup_service.remove_exporter(key);
            }),
            &mut step,
        )
        .map_err(|_| crate::effect::EffectRegistrationError::InactiveContext)?;
        Ok(ExporterRegistration {
            service,
            key,
            fiber: Arc::downgrade(self.fiber()),
            token,
        })
    }
}

pub(crate) struct ExporterPublish<'a> {
    service: &'a LoggerService,
    key: ExporterKey,
    exporter: Option<Arc<dyn Exporter>>,
}

impl crate::gated::PublishStep for ExporterPublish<'_> {
    type Output = ();
    type Error = crate::gated::PublishRefused;

    fn publish(&mut self) -> std::result::Result<(), crate::gated::PublishRefused> {
        self.service
            .insert_reserved(self.key, self.exporter.take().expect("publish runs once"));
        Ok(())
    }
}

/// Convert `PascalCase` / `camelCase` / `snake_case` to `kebab-case` in a
/// single pass without allocating a `Vec<char>` — a faithful port of
/// cosmokit-1.8.1 `tokenize(source, [45, 95], 45)` (`paramCase` / `hyphenate`):
/// `-` and `_` collapse into a single `-`, leading delimiters are stripped,
/// digits and non-ASCII characters pass through without resetting the `Lower`
/// state (so `foo2B` splits at `B`), and an `Upper -> lower` boundary splits
/// only when the peeked next char is ASCII lowercase (`HTTPServer` -> `http-server`).
fn hyphenate(name: &str) -> String {
    #[derive(Clone, Copy, PartialEq, Eq)]
    enum State {
        Delim,
        Upper,
        Lower,
    }
    let mut chars = name.chars().peekable();
    let mut out = String::with_capacity(name.len() + 4);
    let mut state = State::Delim;
    while let Some(ch) = chars.next() {
        if ch.is_ascii_uppercase() {
            if state == State::Upper {
                if chars.peek().is_some_and(char::is_ascii_lowercase) {
                    out.push('-');
                }
            } else if state != State::Delim {
                out.push('-');
            }
            out.push(ch.to_ascii_lowercase());
            state = State::Upper;
        } else if ch.is_ascii_lowercase() {
            out.push(ch);
            state = State::Lower;
        } else if ch == '-' || ch == '_' {
            if state != State::Delim {
                out.push('-');
            }
            state = State::Delim;
        } else {
            out.push(ch);
        }
    }
    out
}

#[cfg(test)]
mod tests {
    use super::hyphenate;

    struct HyphenateCase {
        name: &'static str,
        input: &'static str,
        expected: &'static str,
    }

    const HYPHENATE_CASES: &[HyphenateCase] = &[
        HyphenateCase {
            name: "empty_string",
            input: "",
            expected: "",
        },
        HyphenateCase {
            name: "pascal_case",
            input: "FooBar",
            expected: "foo-bar",
        },
        HyphenateCase {
            name: "camel_case",
            input: "fooBar",
            expected: "foo-bar",
        },
        HyphenateCase {
            name: "acronym_run_before_word",
            input: "HTTPServer",
            expected: "http-server",
        },
        HyphenateCase {
            name: "trailing_acronym_run",
            input: "parseJSON",
            expected: "parse-json",
        },
        HyphenateCase {
            name: "single_lowercase_word",
            input: "root",
            expected: "root",
        },
        HyphenateCase {
            name: "snake_case",
            input: "foo_bar",
            expected: "foo-bar",
        },
        HyphenateCase {
            name: "collapsed_repeated_delimiters",
            input: "Foo--__Bar",
            expected: "foo-bar",
        },
        HyphenateCase {
            name: "leading_delimiters_stripped",
            input: "-_Foo",
            expected: "foo",
        },
        HyphenateCase {
            name: "digits_preserve_lower_state_before_capital",
            input: "foo2B",
            expected: "foo2-b",
        },
        HyphenateCase {
            name: "single_letter_digit_capital",
            input: "x9Y",
            expected: "x9-y",
        },
        HyphenateCase {
            name: "trailing_underscore_becomes_hyphen",
            input: "foo_",
            expected: "foo-",
        },
        HyphenateCase {
            name: "trailing_hyphen_preserved",
            input: "Bar-",
            expected: "bar-",
        },
        HyphenateCase {
            name: "slash_passes_through_without_resetting_lower",
            input: "audit/Probe",
            expected: "audit/-probe",
        },
        HyphenateCase {
            name: "multibyte_utf8_preserved_across_ascii_split",
            input: "logger核心Probe",
            expected: "logger核心-probe",
        },
    ];

    #[test]
    fn hyphenates_names_like_cosmokit_single_pass_table() {
        let mut failures = Vec::new();
        for c in HYPHENATE_CASES {
            let actual = hyphenate(c.input);
            if actual != c.expected {
                failures.push(format!(
                    "case [{}]: input={:?} expected={:?} got={:?}",
                    c.name, c.input, c.expected, actual
                ));
            }
        }
        assert!(
            failures.is_empty(),
            "HyphenateCase table failures:\n{}",
            failures.join("\n")
        );
    }
}
