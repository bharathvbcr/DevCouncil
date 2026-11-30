// us2: a file-level `use` is not inherited by an inline module. Module scopes do
// not nest lexically, so the lookup for `Store` inside `m` never reaches the
// file's own `use`.
mod a {
    pub struct Store;
    impl Store {
        pub fn tag() -> u8 {
            1
        }
    }
}
use a::Store;
mod m {
    pub fn f() -> u8 {
        Store::tag()
    }
}
fn main() {
    println!("{}", m::f());
}
