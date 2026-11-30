// us8: us7 with the glob in a nested block. The glob covers only that block;
// the statement before it reads the module's a::Store.
mod a;
mod b;
use a::Store;
fn f() -> (u8, u8) {
    let before = Store::tag();
    let inside = {
        use b::*;
        Store::tag()
    };
    (before, inside)
}
fn main() {
    println!("f={:?}", f());
}
