use crate::dup_a::Store;

impl Store {
    /// The field is declared in `dup_a.rs`, on the `Store` this file imports.
    pub fn doubled(&self) -> u32 {
        self.rows * 2
    }
}
