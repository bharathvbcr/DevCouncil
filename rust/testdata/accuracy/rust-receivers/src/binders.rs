use crate::model::{Fault, Repo, Tile, TileRepo};

pub fn chain_plain(repo: &Repo) -> bool {
    let rec = repo.only();
    rec.touch()
}

pub fn chain_question(repo: &Repo) -> Result<bool, Fault> {
    let rec = repo.load(1)?;
    Ok(rec.touch())
}

pub fn chain_unwrap(repo: &Repo) -> bool {
    let rec = repo.find(1).unwrap();
    rec.touch()
}

pub fn chain_field(repo: &Repo) -> u32 {
    let rec = repo.only();
    rec.width
}

/// The second `let` shadows the first with another type.
pub fn chain_shadowed(repo: &Repo, tiles: &TileRepo) -> bool {
    let item = repo.only();
    let _ = item.width;
    let item = tiles.only();
    item.touch()
}

/// `title` returns std's `String`; `Rec::len` is a namesake.
pub fn chain_external(repo: &Repo) -> usize {
    let title = repo.title();
    title.len()
}

/// The callee's return type is its own parameter: no declared type to read.
pub fn chain_generic(repo: &Repo) -> bool {
    let made: Tile = repo.convert();
    made.touch()
}

pub fn if_let_some(repo: &Repo) -> bool {
    if let Some(rec) = repo.find(1) {
        return rec.touch();
    }
    false
}

pub fn let_else(repo: &Repo) -> bool {
    let Some(rec) = repo.find(1) else {
        return false;
    };
    rec.touch()
}

pub fn match_ok(repo: &Repo) -> bool {
    match repo.load(1) {
        Ok(rec) => rec.touch(),
        Err(_) => false,
    }
}

/// The error arm binds `Fault`, never the success type.
pub fn match_err(repo: &Repo) -> bool {
    match repo.load(1) {
        Ok(_) => false,
        Err(fault) => fault.touch(),
    }
}

pub fn tuple_first(repo: &Repo) -> bool {
    let (left, _right) = repo.pair();
    left.touch()
}

pub fn tuple_second(repo: &Repo) -> bool {
    let (_left, right) = repo.pair();
    right.touch()
}

pub fn loop_over_call(repo: &Repo) -> u32 {
    let mut total = 0;
    for rec in repo.all() {
        total += rec.rank();
    }
    total
}

pub fn loop_enumerate(repo: &Repo) -> u32 {
    let mut total = 0;
    for (_at, rec) in repo.recs.iter().enumerate() {
        total += rec.rank();
    }
    total
}

pub fn closure_sort(repo: &mut Repo) {
    repo.recs.sort_by_key(|rec| rec.rank());
}

pub fn closure_option(repo: &Repo) -> bool {
    repo.find(1).is_some_and(|rec| rec.touch())
}

pub fn index_element(repo: &Repo) -> bool {
    repo.recs[0].touch()
}

pub fn map_value(repo: &Repo) -> bool {
    repo.by_id.get(&1).unwrap().touch()
}
