// il4: an item declared directly in the file's own module outranks a glob.
// This is the only "declared at file level" the bare name sees.
use std::io::*;
struct Error;
impl Error {
    fn new() -> u8 {
        3
    }
}
fn main() {
    println!("{}", Error::new());
}
