use std::collections::HashMap;

pub struct Rec {
    pub width: u32,
}

impl Rec {
    pub fn touch(&self) -> bool {
        self.width > 0
    }
    pub fn rank(&self) -> u32 {
        self.width
    }
    pub fn len(&self) -> usize {
        0
    }
}

/// Same method names as `Rec`, on an unrelated type.
#[derive(Default)]
pub struct Tile {
    pub width: u32,
}

impl Tile {
    pub fn touch(&self) -> bool {
        false
    }
    pub fn rank(&self) -> u32 {
        1
    }
}

pub struct Fault;

impl Fault {
    pub fn touch(&self) -> bool {
        true
    }
}

pub struct Repo {
    pub recs: Vec<Rec>,
    pub by_id: HashMap<u32, Rec>,
}

impl Repo {
    pub fn find(&self, _id: u32) -> Option<&Rec> {
        self.recs.first()
    }
    pub fn load(&self, _id: u32) -> Result<Rec, Fault> {
        Err(Fault)
    }
    pub fn only(&self) -> &Rec {
        &self.recs[0]
    }
    pub fn pair(&self) -> (Rec, Tile) {
        (Rec { width: 1 }, Tile { width: 1 })
    }
    pub fn all(&self) -> Vec<Rec> {
        Vec::new()
    }
    pub fn title(&self) -> String {
        String::new()
    }
    pub fn convert<T: Default>(&self) -> T {
        T::default()
    }
}

pub struct TileRepo;

impl TileRepo {
    pub fn only(&self) -> Tile {
        Tile { width: 2 }
    }
}
