// il2: with no glob and no `use`, an inline-module type is not in file scope at
// all: the bare name is undeclared (E0433). Only the path `inner::Error` names it.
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
