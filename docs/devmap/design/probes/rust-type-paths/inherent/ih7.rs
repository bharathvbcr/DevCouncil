// ih7: two inherent `f` on one non-generic type: E0592 (duplicate definitions).
mod a {
    pub struct Typ;
    impl Typ {
        pub fn f() -> u8 {
            1
        }
    }
}
mod c {
    impl crate::a::Typ {
        pub fn f() -> u8 {
            2
        }
    }
}
fn main() {
    println!("{}", a::Typ::f());
}
