// us10: a module glob against a block glob of one name. The block's glob is
// the innermost scope that names `Store`.
mod a;
mod b;
use a::*;
fn f() -> u8 {
    use b::*;
    Store::tag()
}
fn main() {
    println!("f={}", f());
}
