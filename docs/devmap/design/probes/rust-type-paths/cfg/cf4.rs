// cf4: two inline modules of one name, each cfg-gated. The module path `imp`
// is declared twice in one file; each arm has its own `use`. Run with
// --cfg arm_a, --cfg arm_b, and both (E0428: `imp` defined multiple times).
mod a;
mod b;
#[cfg(arm_a)]
mod imp {
    use crate::a::Store;
    pub fn go() -> u8 {
        Store::tag()
    }
}
#[cfg(arm_b)]
mod imp {
    use crate::b::Store;
    pub fn go() -> u8 {
        Store::tag()
    }
}
fn main() {
    println!("{}", imp::go());
}
