//! What a Rust local is recorded as held through (`LocalBinding::held_by`),
//! and which references are receiver-typing slots rather than uses.

use devmap_extract::extract_file;
use devmap_extract::model::{is_receiver_slot, ExtractedReference, ReferenceKind};

fn held_by(body: &str, name: &str) -> Option<String> {
    let source = format!(
        "use std::sync::Arc;\npub struct G;\nimpl G {{ pub fn go(&self) {{}} }}\npub fn f() {{ {body} }}\n"
    );
    let extraction = extract_file("src/lib.rs", &source);
    extraction
        .local_bindings
        .iter()
        .filter(|binding| binding.name == name)
        .find_map(|binding| binding.held_by.clone())
}

/// `new` wraps its argument; `Arc::from`/`Rc::from` of a `Box` takes the
/// box's contents rather than wrapping the box.
#[test]
fn a_constructed_values_wrappers_follow_what_each_constructor_does() {
    for (body, name, want) in [
        (
            "let b = Box::new(Arc::new(G)); b.go();",
            "b",
            Some("Box/Arc"),
        ),
        (
            "let c = Box::from(Arc::new(G)); c.go();",
            "c",
            Some("Box/Arc"),
        ),
        ("let a = Arc::from(Box::new(G)); a.go();", "a", Some("Arc")),
        ("let r = Arc::new(G); r.go();", "r", Some("Arc")),
    ] {
        assert_eq!(held_by(body, name).as_deref(), want, "{body}");
    }
}

/// Only a slot's own key marks a reference a slot: an ordinary binding whose
/// name ends the same way is a use.
#[test]
fn only_a_slots_own_key_is_a_receiver_slot() {
    let reference = |assigned_to: &str| ExtractedReference {
        name: "Upgrader".to_string(),
        kind: ReferenceKind::Type,
        span: devmap_extract::model::Span {
            start_byte: 0,
            end_byte: 0,
        },
        enclosing_symbol: None,
        assigned_to: Some(assigned_to.to_string()),
        receiver_expr: None,
        receiver_chain: None,
        access_mode: None,
    };
    assert!(!is_receiver_slot(&reference("self.upgrade")));
    assert!(!is_receiver_slot(&reference("upgrade")));
    assert!(is_receiver_slot(&reference(&format!(
        "rt{}",
        devmap_extract::model::RUST_HELD_BY
    ))));
    assert!(is_receiver_slot(&reference(&format!(
        "w{}",
        devmap_extract::model::RUST_UPGRADE_SLOT
    ))));
}
