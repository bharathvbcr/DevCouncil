// us5: two same-named `use`s in ONE module scope never compile (unless cfg
// separates them, see ../cfg). A per-file "last use wins" table therefore only
// ever disagrees with rustc across scopes, never within one.
mod a;
mod b;
use a::Store;
use b::Store;
fn main() {
    println!("{}", Store::tag());
}
