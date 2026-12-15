//! Negative application-facade surface checks.

#[test]
fn internal_core_seams_do_not_escape_the_application_facade() {
    let _ = cordis_core::__internal::admit_prepared_retaining_initial_failure;
    let t = trybuild::TestCases::new();
    t.compile_fail("tests/ui-facade/fail/*.rs");
}
