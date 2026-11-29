// ih3: the `<Typ as Tr>::new()` form names the trait item, whatever is in scope
// and whatever inherent items exist.
mod a;
mod b;
fn main() {
    println!("{}", <a::Typ as b::Tr>::new());
}
