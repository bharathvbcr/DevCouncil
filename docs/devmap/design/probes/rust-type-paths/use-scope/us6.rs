// us6: the one way a file-level `use` reaches an inline module is a glob
// `use super::*;` (the `mod tests` idiom). It carries the parent's private `use`
// into the child as a glob binding; a child's own named `use` still outranks it.
mod a;
mod b;
use a::Store;
mod viaglob {
    use super::*;
    pub fn f() -> u8 {
        Store::tag()
    }
}
mod override_glob {
    use super::*;
    use crate::b::Store;
    pub fn g() -> u8 {
        Store::tag()
    }
}
fn main() {
    println!("viaglob={} override={}", viaglob::f(), override_glob::g());
}
