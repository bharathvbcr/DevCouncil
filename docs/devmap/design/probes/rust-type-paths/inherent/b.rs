use crate::a::Typ;
pub trait Tr {
    fn new() -> u8;
}
impl Tr for Typ {
    fn new() -> u8 {
        2
    }
}
