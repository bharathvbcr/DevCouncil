// us1n: the distinguishing compile error. Inside `one`, `Store` is a::Store, so
// reading it as b::Store is a type error. If the file had one binding for
// `Store` (last `use` wins, i.e. b::Store) this would compile.
mod a;
mod b;
mod one {
    use crate::a::Store;
    pub fn x() -> u8 {
        let _: crate::b::Store = Store;
        0
    }
}
mod two {
    use crate::b::Store;
    pub fn y() -> u8 {
        let _: crate::b::Store = Store;
        0
    }
}
fn main() {
    one::x();
    two::y();
}
