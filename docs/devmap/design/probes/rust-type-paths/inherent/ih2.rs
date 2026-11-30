// ih2: as ih1, but the trait IS in scope at the call site. The inherent `new`
// still wins; the trait item is not even consulted.
mod a;
mod b;
use crate::b::Tr;
fn main() {
    println!("{}", a::Typ::new());
}
