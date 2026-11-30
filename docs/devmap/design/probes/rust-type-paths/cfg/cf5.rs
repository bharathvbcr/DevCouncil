// cf5: the b2 shape verbatim, with the real host cfgs. Built on a unix host:
// `unix` is set and `windows` is not, so only the first arm is live and the
// answer is a::Store's. Binding the second arm "at 1.0" would be wrong here.
mod a;
mod b;
#[cfg(unix)]
use crate::a::Store;
#[cfg(windows)]
use crate::b::Store;
fn main() {
    println!("{}", Store::tag());
}
