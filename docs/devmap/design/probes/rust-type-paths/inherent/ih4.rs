// ih4: `Tr::new()` with no self type does not compile (E0790). The trait path
// alone never selects an impl, so it is not a `Type::f()` shape at all.
mod a;
mod b;
fn main() {
    println!("{}", b::Tr::new());
}
