// cf2: an UNGATED named `use` beside a gated twin. The default build compiles
// and reads the ungated arm; switching the gate on makes both arms live and
// the file stops compiling. So in every build that compiles, the ungated named
// arm is the only live one.
mod a;
mod b;
use crate::a::Store;
#[cfg(arm_b)]
use crate::b::Store;
fn main() {
    println!("{}", Store::tag());
}
