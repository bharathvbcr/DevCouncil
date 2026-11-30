// il3: a NAMED `use inner::Error;` outranks the glob, so the bare name is the
// inline module's type and `new()` takes no argument.
use inner::Error;
use std::io::*;
mod inner {
    pub struct Error;
    impl Error {
        pub fn new() -> u8 {
            1
        }
    }
}
fn main() {
    println!("{}", Error::new());
}
