//! Compile-time evidence for Loader auto traits, error families, facade closure, and public surfaces.

use trybuild::TestCases;

#[test]
fn promised_auto_traits() {
    let t = TestCases::new();
    t.pass("tests/ui-auto-traits/pass/*.rs");
}

#[test]
fn loader_error_families_compile() {
    let t = TestCases::new();
    t.pass("tests/ui-error57/pass/*.rs");
    t.compile_fail("tests/ui-error57/fail/*.rs");
}

#[test]
fn loader_flat_facade_is_closed() {
    let t = TestCases::new();
    t.pass("tests/ui-facade59/pass/*.rs");
    t.compile_fail("tests/ui-facade59/fail/*.rs");
}

#[test]
fn outcome_public_surface() {
    let t = TestCases::new();
    t.compile_fail("tests/ui-outcome/fail/*.rs");
    t.pass("tests/ui-outcome/pass/*.rs");
}

#[test]
fn plan_public_surface() {
    let t = TestCases::new();
    t.compile_fail("tests/ui-plan/fail/*.rs");
    t.pass("tests/ui-plan/pass/*.rs");
}

#[test]
fn realm_policy_public_surface() {
    let t = TestCases::new();
    t.compile_fail("tests/ui-realm-policy/fail/*.rs");
}

#[test]
fn resolver_public_surface() {
    let t = TestCases::new();
    t.compile_fail("tests/ui-resolver/fail/*.rs");
    t.pass("tests/ui-resolver/pass/*.rs");
}
