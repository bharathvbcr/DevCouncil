// us1: the b1 shape. Two inline modules each `use` a different `Store`; the file
// itself uses a third reading. Each call reaches its own module's binding.
mod a;
mod b;
use a::Store;
mod one {
    use crate::a::Store;
    pub fn x() -> u8 {
        Store::tag()
    }
}
mod two {
    use crate::b::Store;
    pub fn y() -> u8 {
        Store::tag()
    }
}
fn top() -> u8 {
    Store::tag()
}
fn main() {
    println!("one={} two={} top={}", one::x(), two::y(), top());
}
