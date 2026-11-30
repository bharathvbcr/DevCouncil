// ih1: the b4 shape. Inherent `new` in a.rs, trait `new` implemented for the
// same type in b.rs. The trait is NOT imported at the call site.
mod a;
mod b;
fn main() {
    println!("{}", a::Typ::new());
}
