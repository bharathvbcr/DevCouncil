use devmap_extract::model::WiringKind;
use devmap_extract::treesitter::extract_treesitter;
use devmap_extract::wiring::{is_rust_cfg_test_attribute, RUST_CFG_TEST_SCOPE};

#[test]
fn cfg_test_attribute_parser_distinguishes_test_only_from_production() {
    for attr in [
        "#[cfg(test)]",
        "#![cfg(test)]",
        "#[cfg( test )]",
        "#[core::cfg(test)]",
        "#[cfg(all(test, feature = \"parse\"))]",
        "#[cfg(all(unix, all(test, feature = \"extra\")))]",
        "#[cfg(any(test))]",
    ] {
        assert!(
            is_rust_cfg_test_attribute(attr),
            "{attr} should be recognized as test-only"
        );
    }

    for attr in [
        "#[cfg(not(test))]",
        "#[cfg(any(test, feature = \"bench\"))]",
        "#[cfg(feature = \"test\")]",
        "#[cfg(unix)]",
        "#[test]",
        "#[allow(dead_code)]",
    ] {
        assert!(
            !is_rust_cfg_test_attribute(attr),
            "{attr} must not be classified as test-only"
        );
    }
}

#[test]
fn helpers_inside_cfg_test_mod_carry_test_scope_without_marking_production_siblings() {
    let source = r#"
fn prod_helper() -> i32 {
    42
}

pub fn prod_api() -> i32 {
    prod_helper()
}

#[cfg(not(test))]
fn prod_only_helper() -> i32 {
    1
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TestFixture {
        value: i32,
    }

    impl TestFixture {
        fn build() -> Self {
            Self { value: prod_helper() }
        }
    }

    fn test_helper_one() -> i32 {
        TestFixture::build().value
    }

    #[test]
    fn exercises_prod() {
        assert_eq!(test_helper_one(), 42);
    }
}

#[cfg(all(test, feature = "parse"))]
fn gated_test_helper() -> i32 {
    prod_helper()
}
"#;

    let ext = extract_treesitter("src/lib.rs", "rust", source);
    let test_scoped: Vec<&str> = ext
        .wiring
        .iter()
        .filter(|w| w.kind == WiringKind::TestScope)
        .map(|w| w.target_symbol.as_str())
        .collect();

    for expected in [
        "src/lib.rs::TestFixture",
        "src/lib.rs::TestFixture.build",
        "src/lib.rs::test_helper_one",
        "src/lib.rs::exercises_prod",
        "src/lib.rs::gated_test_helper",
    ] {
        assert!(
            test_scoped.contains(&expected),
            "expected {expected} to carry WiringKind::TestScope; got {test_scoped:?}"
        );
    }

    for prod in [
        "src/lib.rs",
        "src/lib.rs::prod_helper",
        "src/lib.rs::prod_api",
        "src/lib.rs::prod_only_helper",
    ] {
        assert!(
            !test_scoped.contains(&prod),
            "production symbol {prod} must not carry WiringKind::TestScope; got {test_scoped:?}"
        );
    }

    assert!(ext
        .wiring
        .iter()
        .filter(|w| w.kind == WiringKind::TestScope)
        .all(|w| w.details == RUST_CFG_TEST_SCOPE));
}
