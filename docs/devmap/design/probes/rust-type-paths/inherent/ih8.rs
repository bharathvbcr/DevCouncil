// ih8: two inherent `f` DO coexist when the impls are for disjoint
// instantiations of a generic type. `W::<u8>::f()` and `W::<u16>::f()` reach
// different bodies, and the written name `W` alone does not say which.
pub struct W<T>(T);
impl W<u8> {
    pub fn f() -> u8 {
        1
    }
}
impl W<u16> {
    pub fn f() -> u8 {
        2
    }
}
fn main() {
    println!("{} {}", W::<u8>::f(), W::<u16>::f());
}
