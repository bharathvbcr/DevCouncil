//! `Dial::make_lane().size()` is `Lane::size`, never `Dial::size`.
pub struct Lane;

impl Lane {
    pub fn size(&self) -> usize {
        1
    }
}

pub struct Dial;

impl Dial {
    pub fn new() -> Self {
        Dial
    }
    pub fn make_lane() -> Lane {
        Lane
    }
    pub fn label() -> String {
        String::new()
    }
    pub fn size(&self) -> usize {
        2
    }
    pub fn len(&self) -> usize {
        3
    }
}

pub fn head_own() -> usize {
    Dial::new().size()
}

pub fn head_other() -> usize {
    Dial::make_lane().size()
}

pub fn head_external() -> usize {
    Dial::label().len()
}
