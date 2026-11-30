// us9: a block glob that does not name `Store` does not hide the module's
// named `use`: the lookup goes outward to a::Store.
mod a;
mod b;
mod c {
    pub struct Other;
}
use a::Store;
fn f() -> u8 {
    use c::*;
    Store::tag()
}
fn main() {
    println!("f={}", f());
}
