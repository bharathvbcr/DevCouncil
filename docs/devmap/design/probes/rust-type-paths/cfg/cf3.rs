// cf3: an ungated GLOB beside a gated NAMED `use`. A named import outranks a
// glob, so both configurations compile and they differ. The variant set here is
// {gated named arm, whatever the glob publishes}.
mod a {
    pub struct Store;
    impl Store {
        pub fn tag() -> u8 {
            1
        }
    }
}
mod b {
    pub struct Store;
    impl Store {
        pub fn tag() -> u8 {
            2
        }
    }
}
use a::*;
#[cfg(arm_b)]
use b::Store;
fn main() {
    println!("{}", Store::tag());
}
