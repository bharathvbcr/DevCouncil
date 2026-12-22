//! External #[cfg(test)] module declared in lib.rs to verify test-scope
//! propagation across external test module files and #[ignore] tests.

fn external_test_helper() -> u32 {
    42
}

#[test]
#[ignore]
fn external_ignored_test() {
    assert_eq!(external_test_helper(), 42);
}
