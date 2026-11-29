// il1: the b3 shape. An inline-module type named `Error` sits beside
// `use std::io::*;`. File-level `Error` is std::io::Error: the 2-argument
// `new` compiles and `inner::Error` (whose `new` takes none) is not in file scope.
use std::io::*;
mod inner {
    pub(super) struct Error;
    impl Error {
        pub(super) fn new() -> Error {
            Error
        }
    }
}
fn main() {
    let e = Error::new(ErrorKind::Other, "x");
    println!("{}", e.kind() == ErrorKind::Other);
}
