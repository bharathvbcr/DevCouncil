//! `Store` is declared here and in `dup_b`: a bare type name says nothing.
pub struct Store {
    pub(crate) rows: u32,
}

impl Store {
    pub fn save(&self) -> u32 {
        self.rows
    }
}

pub fn open_a() -> Store {
    Store { rows: 1 }
}
