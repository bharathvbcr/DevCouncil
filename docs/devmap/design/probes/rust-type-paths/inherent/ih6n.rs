// ih6n: both traits in scope in one module. Rust refuses (E0034 "multiple
// applicable items in scope"), so compiling code never has two trait candidates
// live at one `Type::f()` site.
mod m {
    pub struct Typ;
    pub trait T1 {
        fn f() -> u8;
    }
    pub trait T2 {
        fn f() -> u8;
    }
    impl T1 for Typ {
        fn f() -> u8 {
            1
        }
    }
    impl T2 for Typ {
        fn f() -> u8 {
            2
        }
    }
}
mod both {
    use crate::m::*;
    pub fn go() -> u8 {
        Typ::f()
    }
}
fn main() {
    println!("{}", both::go());
}
