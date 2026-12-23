//! Dead-tier probes covering Rust field reads (direct, inside macros, struct
//! and enum-variant destructuring), #[repr(C)] FFI layout fields, trait impl
//! members, pub use re-exports, implicit format-string captures, #[cfg(test)]
//! helpers (inline + external module + #[ignore] tests), and method calls
//! through &T / Option<&T> (let-else) on crate-private structs.

struct ProbeRecord {
    direct_field: u32,
    macro_field: u32,
    destructured_field: u32,
    unused_field: u32,
}

enum ProbeEvent {
    Finished { status_code: u32 },
}

#[repr(C)]
struct FfiHeader {
    magic: u32,
    reserved_pad: u32,
}

pub trait ProbeTrait {
    fn trait_hook(&self) -> u32;
}

pub struct ProbeImpl;
impl ProbeTrait for ProbeImpl {
    fn trait_hook(&self) -> u32 {
        7
    }
}

mod internal_reexport {
    pub(crate) fn reexported_crate_fn() -> u32 {
        11
    }
}
pub use internal_reexport::reexported_crate_fn;

const IMPLICIT_FMT_CONST: &str = "probe";

pub(crate) struct PrivateView {
    val: u32,
}

impl PrivateView {
    fn read_via_ref(&self) -> u32 {
        self.val
    }

    fn read_via_let_else(&self) -> u32 {
        self.val + 1
    }
}

#[cfg_attr(not(test), allow(dead_code))]
fn cfg_not_test_helper() -> u32 {
    2
}

pub fn probe_entry(x: u32) -> (u32, String) {
    let rec = ProbeRecord {
        direct_field: x,
        macro_field: x + 1,
        destructured_field: x + 2,
        unused_field: x + 3,
    };
    let ev = ProbeEvent::Finished { status_code: x + 4 };
    let a = rec.direct_field;
    let s = format!("{} {IMPLICIT_FMT_CONST}", rec.macro_field);
    let ProbeRecord {
        destructured_field, ..
    } = rec;
    let b = match ev {
        ProbeEvent::Finished { status_code } => status_code,
    };
    let _hdr = FfiHeader {
        magic: 1,
        reserved_pad: 0,
    };
    (a + destructured_field + b, s)
}

pub fn probe_ref_params(direct: &PrivateView, maybe: Option<&PrivateView>) -> u32 {
    let a = direct.read_via_ref();
    let Some(view) = maybe else {
        return a;
    };
    a + view.read_via_let_else()
}

#[cfg(test)]
mod inline_tests {
    fn inline_test_helper() -> u32 {
        super::cfg_not_test_helper()
    }

    #[test]
    #[ignore]
    fn ignored_inline_test() {
        assert_eq!(inline_test_helper(), 2);
    }
}
