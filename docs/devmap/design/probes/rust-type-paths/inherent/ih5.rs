// ih5: a trait-only `f`. `Typ::f()` binds the trait's impl only where the trait
// is in scope; the `with` module imports it, the `without` module does not
// (ih5n holds that half, because it must not compile).
mod m {
    pub struct Typ;
    pub trait Tr {
        fn f() -> u8;
    }
    impl Tr for Typ {
        fn f() -> u8 {
            2
        }
    }
}
mod with {
    use crate::m::{Tr, Typ};
    pub fn go() -> u8 {
        Typ::f()
    }
}
fn main() {
    println!("{}", with::go());
}
