//! Panic containment — the single named boundary around user code that has
//! no caller to propagate to (ADR 0004).
//!
//! Framework wrappers invoke user code in places where a panic has nowhere
//! to go: effect cleanups during a generation drain, a fiber-bound task's
//! drain-join, lifecycle notifications without a caller, log exporters
//! mid-fan-out. The discipline is the same every time — catch the unwind,
//! render the payload, report, continue with the remaining work (upstream's
//! `_unload` disposes through `Promise.all` and logs each failure,
//! fiber.ts:437-447). This module owns the reusable containment/reporting
//! helpers for framework-owned work with no caller. Operation-specific adapters
//! such as Event dispatch and update control also contain user callbacks locally
//! when they must cover both synchronous callback construction and asynchronous
//! polling in one semantic boundary. Event dispatch also contains destruction
//! of a claimed callback after its invocation completes; dropping a pending
//! operation future is a separate caller-owned cancellation path. Two reusable
//! policies live here:
//!
//! - [`contain_join`] recovers a panicked task through its join handle and
//!   reports it while allowing the drain to continue;
//!   recovering a panicked task's payload from the handle's error arm;
//! - [`catch_contained`] — catch, normalize, and consume the user panic payload
//!   before handing its owned diagnostic back to wrappers whose policy is
//!   "convert the panic into a failure" (a panicking plugin apply becomes the
//!   Failed state; a panicking effect cleanup becomes a `Panic`-kind failure).
//!   Framework-only sites that intentionally resume an unwind use
//!   [`payload_text`] without consuming the payload.
//!
//! The report routes through the given [`Logger`] when the site has one —
//! attached exporters see contained panics as warn records — and falls
//! back to stderr otherwise. Pass `None` deliberately when reporting
//! through a logger would re-enter the contained surface: the logger's
//! own exporter dispatch is the canonical case (an always-panicking
//! exporter would turn the report into unbounded recursion), so dispatch
//! itself reports via stderr.
//!
//! This module is framework code and holds no locks. The *contained*
//! closure or future is user code: callers keep the closed-critical-section
//! law (ADR 0010) — containment never widens a critical section.
//!
//! [`Logger`]: crate::logger::Logger

use crate::logger::Logger;
use futures::FutureExt;
use std::future::Future;

/// Catch-and-convert containment: the caught user payload is normalized and
/// consumed here, then its owned diagnostic is handed to the caller instead of
/// being reported. The wrapper turns that diagnostic into its own failure
/// channel (e.g. the Failed fiber state). Operation-specific callback adapters
/// may own an equivalent local boundary when their semantic failure type must
/// cover synchronous construction and asynchronous polling together.
pub(crate) async fn catch_contained<F>(future: F) -> Result<F::Output, String>
where
    F: Future,
{
    // The future may borrow state the panic leaves inconsistent; containing
    // beats refusing. Normalize and consume the payload here so arbitrary
    // user-authored Drop cannot escape later, after the semantic boundary
    // believes the panic has already been contained.
    match std::panic::AssertUnwindSafe(future).catch_unwind().await {
        Ok(output) => Ok(output),
        Err(payload) => Err(consume_panic_payload(payload, "non-string panic payload")),
    }
}

/// Hard UTF-8 byte cap applied before allocating owned panic diagnostic strings.
pub(crate) const MAX_PANIC_DIAGNOSTIC_BYTES: usize = 4096;

fn truncate_diagnostic(text: &str) -> &str {
    &text[..text.floor_char_boundary(MAX_PANIC_DIAGNOSTIC_BYTES)]
}

/// The one copy of the payload rendering: `&str`/`String` payloads render
/// truncated to at most [`MAX_PANIC_DIAGNOSTIC_BYTES`] UTF-8 bytes; anything
/// else degrades to a fixed marker.
pub(crate) fn payload_text(payload: &Box<dyn std::any::Any + Send>) -> String {
    payload_text_or(payload, "non-string panic payload")
}

fn payload_text_or(payload: &Box<dyn std::any::Any + Send>, fallback: &'static str) -> String {
    if let Some(s) = payload.downcast_ref::<&str>() {
        return truncate_diagnostic(s).to_owned();
    }
    if let Some(s) = payload.downcast_ref::<String>() {
        return truncate_diagnostic(s.as_str()).to_owned();
    }
    truncate_diagnostic(fallback).to_owned()
}

/// Normalize and consume one caught user panic payload.
///
/// A panic payload is arbitrary user-owned state. Its destructor can therefore
/// panic too. Letting that second panic escape after the first one was already
/// contained would turn a user failure into a framework-task failure. Consume
/// the original payload under one bounded unwind boundary; if its destructor
/// panics with another arbitrary payload, retain that secondary diagnostic and
/// deliberately forget only an opaque secondary payload whose destructor safety
/// cannot be known. String payloads are safe to destroy normally.
pub(crate) fn consume_panic_payload(
    payload: Box<dyn std::any::Any + Send>,
    fallback: &'static str,
) -> String {
    let mut diagnostic = payload_text_or(&payload, fallback);
    if let Err(secondary) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| drop(payload)))
    {
        let secondary_text = payload_text(&secondary);
        diagnostic.push_str("; panic payload destructor panicked: ");
        diagnostic.push_str(&secondary_text);
        diagnostic.truncate(diagnostic.floor_char_boundary(MAX_PANIC_DIAGNOSTIC_BYTES));

        if secondary.is::<&'static str>() || secondary.is::<String>() {
            drop(secondary);
        } else {
            // Destroying an opaque panic-from-Drop payload could recurse
            // indefinitely. Keep containment bounded instead.
            std::mem::forget(secondary);
        }
    }
    diagnostic
}

/// Run one user callback, containing its panic — the [module
/// docs](self) spell out the policy and the report routing.
///
/// A panicking callback is reported (logger or stderr) and discarded;
/// execution continues with the caller's next work. The callback's own
/// return value is dropped on panic — sites that need an outcome should
/// deliver it through their own channel, not a return type.
pub(crate) fn contain<F>(what: &'static str, logger: Option<&Logger>, callback: F)
where
    F: FnOnce(),
{
    // AssertUnwindSafe: the alternative is refusing to contain callbacks
    // that borrow shared state — exactly the callbacks that need it. State
    // possibly left inconsistent by the panic is why the policy is "report
    // and continue", never "retry".
    if let Err(payload) = std::panic::catch_unwind(std::panic::AssertUnwindSafe(callback)) {
        let diagnostic = consume_panic_payload(payload, "non-string panic payload");
        report_text(logger, format!("cordis: {what} panicked: {diagnostic}"));
    }
}

/// Recover and report a panic from a spawned task's join handle.
/// A task that
/// panicked does not panic the join — tokio catches it at the task
/// boundary, so the handle resolves `Ok(Err(err))` with the payload
/// inside the error — and that arm is recovered and reported here,
/// making the drain-join's "contained and reported" contract
/// (`Context::run`'s ordering-trick doc) observable. The cancellation
/// arm stays silent: nothing in-tree aborts the handle, and a runtime
/// shutdown cancels the joining cleanup with it.
pub(crate) async fn contain_join(
    what: &'static str,
    logger: Option<&Logger>,
    join: tokio::task::JoinHandle<()>,
) {
    match std::panic::AssertUnwindSafe(join).catch_unwind().await {
        // a panic on the join's own poll: same posture as contain_async
        Err(payload) => {
            let diagnostic = consume_panic_payload(payload, "non-string panic payload");
            report_text(logger, format!("cordis: {what} panicked: {diagnostic}"));
        }
        Ok(Ok(())) => {}
        Ok(Err(join_error)) if join_error.is_panic() => {
            let diagnostic =
                consume_panic_payload(join_error.into_panic(), "non-string panic payload");
            report_text(logger, format!("cordis: {what} panicked: {diagnostic}"));
        }
        Ok(Err(_cancelled)) => {}
    }
}

/// The one copy of the report routing: a rendered line goes through the
/// logger's exporters as a warn record when a logger is given, stderr
/// otherwise (the module docs name the deliberate `None` sites). Panic
/// reports and already-normalized failure reports share this routing —
/// one `cordis:`-prefixed format for both, so an operator greps the
/// prefix without caring where the report landed.
pub(crate) fn report_text(logger: Option<&Logger>, text: String) {
    match logger {
        Some(logger) => logger.warn(text),
        None => report_stderr(&text),
    }
}

// Keep the host write independently injectable without changing the supported API.
fn report_stderr(text: &str) {
    use std::io::Write;
    let write = || writeln!(std::io::stderr().lock(), "{text}");
    #[cfg(test)]
    let write = || {
        if FAIL_STDERR_WRITE.with(std::cell::Cell::get) {
            Err(std::io::Error::other("injected host write failure"))
        } else {
            write()
        }
    };
    let result = write();
    #[cfg(test)]
    if MUTATE_STDERR_ESCAPE.with(std::cell::Cell::get) {
        result.expect("T112 diagnostic escape mutant");
        return;
    }
    // Diagnostics are observational. A host stderr failure must never replace
    // the source lifecycle outcome or escape its containment boundary.
    let _ = result;
}

#[cfg(test)]
std::thread_local! {
    static FAIL_STDERR_WRITE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
    static MUTATE_STDERR_ESCAPE: std::cell::Cell<bool> = const { std::cell::Cell::new(false) };
}

#[cfg(test)]
#[test]
#[should_panic(expected = "T112 diagnostic escape mutant")]
fn t112_mutation_diagnostic_escape_is_killed() {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            FAIL_STDERR_WRITE.with(|flag| flag.set(false));
            MUTATE_STDERR_ESCAPE.with(|flag| flag.set(false));
        }
    }
    FAIL_STDERR_WRITE.with(|flag| flag.set(true));
    MUTATE_STDERR_ESCAPE.with(|flag| flag.set(true));
    let _reset = Reset;
    report_text(None, "source failure".into());
}

#[cfg(test)]
#[test]
fn t112_host_diagnostic_write_failure_must_not_escape() {
    struct Reset;
    impl Drop for Reset {
        fn drop(&mut self) {
            FAIL_STDERR_WRITE.with(|flag| flag.set(false));
        }
    }
    FAIL_STDERR_WRITE.with(|flag| flag.set(true));
    let _reset = Reset;
    let outcome = std::panic::catch_unwind(|| report_text(None, "source failure".into()));
    assert!(
        outcome.is_ok(),
        "host diagnostic delivery replaced the source outcome with a panic"
    );
}

/// Silence the default panic hook for the duration of `f` — tests that
/// deliberately panic inside containment use this so the contained panic
/// does not print a backtrace between test output.
#[cfg(test)]
pub(crate) fn quiet_hook<T>(f: impl FnOnce() -> T) -> T {
    let default = std::panic::take_hook();
    std::panic::set_hook(Box::new(|_| {}));
    let out = f();
    std::panic::set_hook(default);
    out
}

#[cfg(test)]
mod tests {
    // The containment policy's one test home: payload rendering, logger
    // routing, the stderr fallback, and the async arm are asserted HERE,
    // once; the contained sites (fiber drain, drain-join, log dispatch)
    // keep only per-site survival smokes in the contract tier.
    use super::{catch_contained, contain, contain_join, quiet_hook};
    use crate::logger::{BufferExporter, Level, Logger, LoggerService};
    use std::sync::Arc;

    fn logger_with_buffer() -> (Logger, Arc<BufferExporter>) {
        let service = LoggerService::new();
        let buffer = Arc::new(BufferExporter::new(16, Level::Debug).unwrap());
        let id = service.reserve_exporter();
        service.insert_reserved(id, buffer.clone());
        // a bare channel: name/level routing is dispatch's business, this
        // set pins the containment policy only
        (Logger::new_for_test(Arc::new(service)), buffer)
    }

    fn texts(exporter: &BufferExporter) -> Vec<String> {
        exporter
            .snapshot()
            .into_iter()
            .map(|record| record.text().to_owned())
            .collect()
    }

    #[test]
    fn sync_panicking_callback_is_contained_and_reaches_exporters() {
        let (logger, buffer) = logger_with_buffer();
        quiet_hook(|| {
            contain("test callback", Some(&logger), || {
                panic!("boom &str");
            })
        });
        // containment: contain returned; routing: the report went through
        // the logger's exporters as a warn (severity checked via the
        // record, not just the text)
        let records = buffer.snapshot();
        assert_eq!(records.len(), 1, "exactly one report per contained panic");
        assert_eq!(records[0].level(), Level::Warn);
        assert_eq!(
            records[0].text(),
            "cordis: test callback panicked: boom &str"
        );
    }

    #[test]
    fn payload_kinds_render_once_each() {
        // &str (panic!), String (panic_any), and non-string payloads are
        // the ritual's whole matrix — pinned here so no site re-derives it
        let (logger, buffer) = logger_with_buffer();
        quiet_hook(|| {
            contain("site", Some(&logger), || panic!("as str"));
            contain("site", Some(&logger), || {
                std::panic::panic_any("as String".to_owned())
            });
            contain("site", Some(&logger), || std::panic::panic_any(7u32));
        });
        assert_eq!(
            texts(&buffer),
            [
                "cordis: site panicked: as str",
                "cordis: site panicked: as String",
                "cordis: site panicked: non-string panic payload",
            ]
        );
    }

    struct PanickingPayloadDrop;

    impl Drop for PanickingPayloadDrop {
        fn drop(&mut self) {
            panic!("payload drop boom");
        }
    }

    #[test]
    fn async_containment_consumes_a_panicking_panic_payload() {
        let diagnostic = quiet_hook(|| {
            futures::executor::block_on(catch_contained(async {
                std::panic::panic_any(PanickingPayloadDrop);
            }))
            .unwrap_err()
        });
        assert_eq!(
            diagnostic,
            "non-string panic payload; panic payload destructor panicked: payload drop boom"
        );
    }

    #[test]
    fn sync_without_logger_falls_back_to_stderr() {
        // None is the deliberate no-logger arm (dispatch uses it to avoid
        // re-entering itself): the observable contract is that the panic
        // neither escapes nor derails the caller — the stderr text itself
        // is not capturable without new deps and stays unasserted
        quiet_hook(|| contain("no logger", None, || panic!("quiet boom")));
    }

    use crate::test_harness as harness;
    use harness::cordis_test;

    cordis_test! {
        async fn panicked_task_is_reported_through_the_join_handle() {
            let (logger, buffer) = logger_with_buffer();
            let join = tokio::spawn(async {
                panic!("join boom");
            });
            contain_join("join site", Some(&logger), join).await;
            assert_eq!(texts(&buffer), ["cordis: join site panicked: join boom"]);
        }
    }

    struct PanicTruncateCase {
        name: &'static str,
        ascii_prefix: usize,
        tail: &'static str,
        expected_len: usize,
    }

    const PANIC_TRUNCATE_CASES: &[PanicTruncateCase] = &[
        PanicTruncateCase {
            name: "empty_zero_bytes",
            ascii_prefix: 0,
            tail: "",
            expected_len: 0,
        },
        PanicTruncateCase {
            name: "boundary_4095_bytes",
            ascii_prefix: 4095,
            tail: "",
            expected_len: 4095,
        },
        PanicTruncateCase {
            name: "exact_4096_bytes",
            ascii_prefix: 4096,
            tail: "",
            expected_len: 4096,
        },
        PanicTruncateCase {
            name: "boundary_4097_ascii_truncates_to_4096",
            ascii_prefix: 4097,
            tail: "",
            expected_len: 4096,
        },
        PanicTruncateCase {
            name: "huge_100kib_ascii_truncates_to_4096",
            ascii_prefix: 100 * 1024,
            tail: "",
            expected_len: 4096,
        },
        PanicTruncateCase {
            name: "two_byte_utf8_e_acute_fits_at_4094",
            ascii_prefix: 4094,
            tail: "é_after",
            expected_len: 4096,
        },
        PanicTruncateCase {
            name: "two_byte_utf8_e_acute_straddles_4095",
            ascii_prefix: 4095,
            tail: "é_after",
            expected_len: 4095,
        },
        PanicTruncateCase {
            name: "three_byte_cjk_fits_at_4093",
            ascii_prefix: 4093,
            tail: "中_after",
            expected_len: 4096,
        },
        PanicTruncateCase {
            name: "three_byte_cjk_straddles_4094",
            ascii_prefix: 4094,
            tail: "中_after",
            expected_len: 4094,
        },
        PanicTruncateCase {
            name: "three_byte_cjk_straddles_4095",
            ascii_prefix: 4095,
            tail: "中_after",
            expected_len: 4095,
        },
        PanicTruncateCase {
            name: "four_byte_crab_fits_at_4092",
            ascii_prefix: 4092,
            tail: "🦀_after",
            expected_len: 4096,
        },
        PanicTruncateCase {
            name: "four_byte_crab_straddles_4093",
            ascii_prefix: 4093,
            tail: "🦀_after",
            expected_len: 4093,
        },
        PanicTruncateCase {
            name: "four_byte_crab_straddles_4094",
            ascii_prefix: 4094,
            tail: "🦀_after",
            expected_len: 4094,
        },
        PanicTruncateCase {
            name: "four_byte_crab_straddles_4095",
            ascii_prefix: 4095,
            tail: "🦀_after",
            expected_len: 4095,
        },
    ];

    #[test]
    fn panic_truncate_table_enforces_4kib_utf8_boundary_across_str_and_string() {
        let mut failures = Vec::new();
        for case in PANIC_TRUNCATE_CASES {
            let mut full = "a".repeat(case.ascii_prefix);
            full.push_str(case.tail);
            let leaked: &'static str = Box::leak(full.clone().into_boxed_str());

            let str_payload: Box<dyn std::any::Any + Send> = Box::new(leaked);
            let string_payload: Box<dyn std::any::Any + Send> = Box::new(full.clone());

            for (carrier, rendered) in [
                ("&str", super::payload_text(&str_payload)),
                ("String", super::payload_text(&string_payload)),
            ] {
                if rendered.len() != case.expected_len {
                    failures.push(format!(
                        "[{} / {carrier}] expected len {}, got {}",
                        case.name,
                        case.expected_len,
                        rendered.len()
                    ));
                }
                if rendered != full[..case.expected_len] {
                    failures.push(format!(
                        "[{} / {carrier}] rendered prefix mismatch",
                        case.name
                    ));
                }
            }
        }
        assert!(
            failures.is_empty(),
            "PanicTruncateCase failures ({}):\n{}",
            failures.len(),
            failures.join("\n")
        );
    }

    #[test]
    fn consume_panic_payload_isolates_recursive_opaque_and_oversized_destructor_panics() {
        struct RecursiveDropBomb;
        impl Drop for RecursiveDropBomb {
            fn drop(&mut self) {
                // Opaque non-string secondary payload whose Drop would panic again if dropped!
                std::panic::panic_any(RecursiveDropBomb);
            }
        }

        struct OversizedDropPanic;
        impl Drop for OversizedDropPanic {
            fn drop(&mut self) {
                let mut huge = "d".repeat(4094);
                huge.push_str("🦀_secondary_overflow");
                std::panic::panic_any(huge);
            }
        }

        let rec_diag =
            super::consume_panic_payload(Box::new(RecursiveDropBomb), "non-string panic payload");
        assert_eq!(
            rec_diag,
            "non-string panic payload; panic payload destructor panicked: non-string panic payload"
        );

        let oversized_diag =
            super::consume_panic_payload(Box::new(OversizedDropPanic), "non-string panic payload");
        assert_eq!(oversized_diag.len(), super::MAX_PANIC_DIAGNOSTIC_BYTES);
        assert!(
            oversized_diag.starts_with(
                "non-string panic payload; panic payload destructor panicked: dddddddd"
            )
        );
    }

    #[cfg(feature = "internal-api")]
    #[test]
    fn internal_api_consume_panic_payload_matches_4kib_containment_contract() {
        let mut s = "z".repeat(4095);
        s.push('é');
        let out = crate::__internal::consume_panic_payload(Box::new(s));
        assert_eq!(out.len(), 4095);
    }

    #[cfg(not(target_family = "wasm"))]
    #[test]
    fn payload_text_pre_slices_100kib_string_with_single_4096b_allocation() {
        let payload: Box<dyn std::any::Any + Send> = Box::new("x".repeat(100 * 1024));
        let mut rendered = String::new();
        let stats = crate::test_harness::CountingAlloc::measure(|| {
            rendered = super::payload_text(&payload);
        });
        assert_eq!(rendered.len(), super::MAX_PANIC_DIAGNOSTIC_BYTES);
        assert_eq!(
            stats.count, 1,
            "must allocate once after slicing: {stats:?}"
        );
        assert_eq!(
            stats.bytes,
            super::MAX_PANIC_DIAGNOSTIC_BYTES,
            "must not clone 100 KiB before truncating: {stats:?}"
        );
    }
}
