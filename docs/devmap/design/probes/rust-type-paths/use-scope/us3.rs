// us3: a `use` inside an inline module does not bind in the file's own scope.
// `m::f` compiles; `g`, at file level, does not see `m`'s `Store`.
mod a {
    pub struct Store;
    impl Store {
        pub fn tag() -> u8 {
            1
        }
    }
}
mod m {
    use crate::a::Store;
    pub fn f() -> u8 {
        Store::tag()
    }
}
fn g() -> u8 {
    Store::tag()
}
fn main() {
    println!("{} {}", m::f(), g());
}
