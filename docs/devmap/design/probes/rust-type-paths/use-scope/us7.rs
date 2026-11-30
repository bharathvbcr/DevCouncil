// us7: a glob in a fn body against the module's named `use` of the same name.
// The block's glob is the innermost scope that names `Store`, so `f` reads
// b::Store; `g` (no block glob) still reads a::Store.
mod a;
mod b;
use a::Store;
fn f() -> u8 {
    use b::*;
    Store::tag()
}
fn g() -> u8 {
    Store::tag()
}
fn main() {
    println!("f={} g={}", f(), g());
}
