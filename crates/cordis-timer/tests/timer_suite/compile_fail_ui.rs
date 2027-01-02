//! Compile-time evidence for Timer auto traits, error families, facade closure, and public surface.

use trybuild::TestCases;

#[test]
fn promised_auto_traits() {
    let t = TestCases::new();
    t.pass("tests/ui-auto-traits/pass/*.rs");
}

#[test]
fn timer_error_families_compile() {
    let t = TestCases::new();
    t.pass("tests/ui-error57/pass/*.rs");
}

#[test]
fn timer_flat_facade_is_closed() {
    let t = TestCases::new();
    t.pass("tests/ui-facade59/pass/*.rs");
    t.compile_fail("tests/ui-facade59/fail/*.rs");
}

#[test]
fn timer_public_surface() {
    let t = TestCases::new();
    t.compile_fail("tests/ui-timer/fail/*.rs");
    t.pass("tests/ui-timer/pass/*.rs");
}
