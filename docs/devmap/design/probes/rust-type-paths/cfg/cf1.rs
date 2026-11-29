// cf1: the b2 shape with custom cfgs, so each arm can be switched on by a flag.
// Run with --cfg arm_a, --cfg arm_b, neither, and both.
mod a;
mod b;
#[cfg(arm_a)]
use crate::a::Store;
#[cfg(arm_b)]
use crate::b::Store;
fn main() {
    println!("{}", Store::tag());
}
