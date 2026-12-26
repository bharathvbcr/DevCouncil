//! Values read out of a standard container held in a field: a lock guard, a
//! `RefCell` borrow, an opened `Option`, an element, a map value. `DecoyP3`
//! declares the same methods, so a call bound by name alone would show.

use std::cell::RefCell;
use std::collections::HashMap;
use std::sync::Mutex;

pub struct StoreP3 {
    pub count: usize,
}
impl StoreP3 {
    pub fn push_p3(&mut self) {
        self.count += 1;
    }
    pub fn peek_p3(&self) -> usize {
        self.count
    }
}

pub struct DecoyP3;
impl DecoyP3 {
    pub fn push_p3(&mut self) {}
    pub fn peek_p3(&self) -> usize {
        0
    }
}

pub struct HolderP3 {
    pub state: Mutex<StoreP3>,
    pub cell: RefCell<StoreP3>,
    pub last: Option<Box<StoreP3>>,
    pub all: Vec<StoreP3>,
    pub by_id: HashMap<u32, StoreP3>,
}

impl HolderP3 {
    pub fn p3_guard_chain(&self) {
        self.state.lock().unwrap().push_p3();
    }
    pub fn p3_guard_local(&self) {
        let mut held = self.state.lock().unwrap();
        held.push_p3();
    }
    pub fn p3_borrow(&self) -> usize {
        self.cell.borrow().peek_p3()
    }
    pub fn p3_option_pattern(&self) -> usize {
        if let Some(last) = &self.last {
            return last.peek_p3();
        }
        0
    }
    pub fn p3_element(&self) -> usize {
        self.all[0].peek_p3()
    }
    pub fn p3_map_value(&self, id: u32) -> usize {
        self.by_id.get(&id).unwrap().peek_p3()
    }
}
