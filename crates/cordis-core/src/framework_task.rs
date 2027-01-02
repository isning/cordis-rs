//! Failure boundary for framework-owned spawned tasks.
//!
//! This is deliberately distinct from [`crate::contained`]. User-code
//! containment catches a panic and converts or discards it according to the
//! surrounding operation. A framework invariant panic is not recoverable: this
//! boundary only adds Runtime logger context, then resumes the same unwind so
//! the task still terminates as panicked. No lifecycle state is repaired here.

use crate::logger::Logger;
use futures::FutureExt;
use std::future::Future;
use std::panic::AssertUnwindSafe;

/// Runtime logger context for a framework task that may panic with nobody
/// left to receive the unwind.
pub(crate) struct PanicReport {
    pub(crate) logger: Logger,
    pub(crate) operation: &'static str,
    pub(crate) context: String,
}

impl PanicReport {
    /// Log one caught framework-task panic; the caller resumes the unwind.
    pub(crate) fn report(&self, payload: &Box<dyn std::any::Any + Send>) {
        self.logger.error(format!(
            "cordis: framework task {} panicked ({}): {}",
            self.operation,
            self.context,
            crate::contained::payload_text(payload)
        ));
    }
}

/// Add diagnostics while preserving a framework invariant panic as a panic.
pub(crate) async fn report_panic<F>(
    logger: Logger,
    operation: &'static str,
    context: String,
    future: F,
) -> F::Output
where
    F: Future + Send + 'static,
    F::Output: Send + 'static,
{
    match AssertUnwindSafe(future).catch_unwind().await {
        Ok(output) => output,
        Err(payload) => {
            PanicReport {
                logger,
                operation,
                context,
            }
            .report(&payload);
            std::panic::resume_unwind(payload);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::report_panic;
    use crate::contained::MAX_PANIC_DIAGNOSTIC_BYTES;
    use crate::logger::{BufferExporter, Level, Logger, LoggerService};
    use std::panic::{AssertUnwindSafe, catch_unwind};
    use std::sync::Arc;

    fn logger_with_buffer() -> (Logger, Arc<BufferExporter>) {
        let service = LoggerService::new();
        let buffer = Arc::new(BufferExporter::new(16, Level::Debug).unwrap());
        let id = service.reserve_exporter();
        service.insert_reserved(id, buffer.clone());
        (Logger::new_for_test(Arc::new(service)), buffer)
    }

    #[test]
    fn normal_completion_returns_output_without_logging() {
        let (logger, buffer) = logger_with_buffer();
        let value = futures::executor::block_on(report_panic(
            logger,
            "convergence",
            "fiber=alpha".to_owned(),
            async { 42usize },
        ));
        assert_eq!(value, 42);
        assert!(buffer.snapshot().is_empty());
    }

    struct FrameworkPanicCase {
        name: &'static str,
        operation: &'static str,
        context: &'static str,
        ascii_prefix: usize,
        tail: &'static str,
        expected_diag_len: usize,
    }

    #[test]
    fn panicking_framework_task_logs_4kib_utf8_truncated_error_and_resumes_unwind() {
        const CASES: &[FrameworkPanicCase] = &[
            FrameworkPanicCase {
                name: "short_message_verbatim",
                operation: "inertia_pass",
                context: "fiber=one",
                ascii_prefix: 0,
                tail: "invariant violated",
                expected_diag_len: 18,
            },
            FrameworkPanicCase {
                name: "exact_4096_bytes_preserved",
                operation: "era_handoff",
                context: "fiber=two",
                ascii_prefix: 4096,
                tail: "",
                expected_diag_len: MAX_PANIC_DIAGNOSTIC_BYTES,
            },
            FrameworkPanicCase {
                name: "oversized_multibyte_utf8_straddling_4096_truncated_at_char_boundary",
                operation: "group_drain",
                context: "fiber=three",
                ascii_prefix: 4094,
                tail: "🦀_extra_tail_beyond_4kib",
                expected_diag_len: 4094,
            },
        ];

        let mut failures = Vec::new();
        for case in CASES {
            let (logger, buffer) = logger_with_buffer();
            let mut full = "m".repeat(case.ascii_prefix);
            full.push_str(case.tail);
            let expected_raw = full.clone();

            let caught = catch_unwind(AssertUnwindSafe(|| {
                futures::executor::block_on(report_panic(
                    logger,
                    case.operation,
                    case.context.to_owned(),
                    async move {
                        std::panic::panic_any(full);
                    },
                ));
            }));

            match caught {
                Ok(()) => failures.push(format!("[{}] expected resumed unwind", case.name)),
                Err(payload) => {
                    let resumed = payload.downcast_ref::<String>().map(String::as_str);
                    if resumed != Some(expected_raw.as_str()) {
                        failures.push(format!(
                            "[{}] resumed payload did not preserve original panic message",
                            case.name
                        ));
                    }
                }
            }

            let records = buffer.snapshot();
            if records.len() != 1 || records[0].level() != Level::Error {
                failures.push(format!(
                    "[{}] expected 1 Error record, got {}",
                    case.name,
                    records.len()
                ));
                continue;
            }
            let expected_prefix = format!(
                "cordis: framework task {} panicked ({}): ",
                case.operation, case.context
            );
            let text = records[0].text();
            if !text.starts_with(&expected_prefix)
                || text.len() != expected_prefix.len() + case.expected_diag_len
            {
                failures.push(format!(
                    "[{}] unexpected logged length {} (expected {})",
                    case.name,
                    text.len(),
                    expected_prefix.len() + case.expected_diag_len
                ));
            }
        }

        assert!(
            failures.is_empty(),
            "FrameworkPanicCase failures ({}):\n{}",
            failures.len(),
            failures.join("\n")
        );
    }
}
