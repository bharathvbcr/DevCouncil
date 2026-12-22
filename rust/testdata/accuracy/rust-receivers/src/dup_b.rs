pub struct Store {
    pub(crate) rows: u32,
}

impl Store {
    pub fn save(&self) -> u32 {
        self.rows + 1
    }
}

pub fn open_b() -> Store {
    Store { rows: 2 }
}
