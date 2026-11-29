// ih5n: the same trait-only `f`, trait not in scope in module `without`.
mod m {
    pub struct Typ;
    pub trait Tr {
        fn f() -> u8;
    }
    impl Tr for Typ {
        fn f() -> u8 {
            2
        }
    }
}
mod without {
    use crate::m::Typ;
    pub fn go() -> u8 {
        Typ::f()
    }
}
fn main() {
    println!("{}", without::go());
}
