// ih9: two inherent `f` on one non-generic type DO coexist when cfg keeps them
// apart: a variant set (R-cfg), not a plain ambiguity. Run with --cfg arm_a and
// --cfg arm_b; both together is E0592.
pub struct Typ;
#[cfg(arm_a)]
impl Typ {
    pub fn f() -> u8 {
        1
    }
}
#[cfg(arm_b)]
impl Typ {
    pub fn f() -> u8 {
        2
    }
}
fn main() {
    println!("{}", Typ::f());
}
