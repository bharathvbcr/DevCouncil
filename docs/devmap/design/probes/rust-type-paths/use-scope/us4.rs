// us4: a `use` in a fn body binds in that block, not in the module. `f` reads
// b::Store, `g` (same module, same name) still reads the file's a::Store.
mod a;
mod b;
use a::Store;
fn f() -> u8 {
    use b::Store;
    Store::tag()
}
fn g() -> u8 {
    Store::tag()
}
fn main() {
    println!("f={} g={}", f(), g());
}
