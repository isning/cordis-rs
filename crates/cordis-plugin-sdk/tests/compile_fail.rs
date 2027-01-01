//! Compile-fail UI tests verifying high-signal proc-macro diagnostics for
//! `#[cordis_plugin]` and `#[cordis_require_permission]`.

#[test]
fn proc_macro_compile_fail_diagnostics() {
    let t = trybuild::TestCases::new();
    t.pass("tests/ui-pass/*.rs");
    t.compile_fail("tests/ui/*.rs");
}
