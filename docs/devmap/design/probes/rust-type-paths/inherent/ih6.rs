// ih6: two traits both give `Typ` an `f`. Each module imports only one trait
// and reaches that trait's impl. Which impl `Typ::f()` means is decided by which
// trait the CALLING MODULE imported.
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
mod one {
    use crate::m::{Typ, T1};
    pub fn go() -> u8 {
        Typ::f()
    }
}
mod two {
    use crate::m::{Typ, T2};
    pub fn go() -> u8 {
        Typ::f()
    }
}
fn main() {
    println!("one={} two={}", one::go(), two::go());
}
