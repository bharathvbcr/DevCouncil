//! Regression fixtures for GitPulse Rust call-resolution improvements:
//! - Struct/tuple destructuring and HashMap/BTreeMap element slot typing
//! - Associated-type field chains (`self.inner.scale_p3()` via `R::Win`)
//! - Wrapper-chain field receivers (`self.state.lock().unwrap().push_p3()`)
//! - `if`/`else` branch-agreed local typing
//! - `#[cfg]` twin platform modules (0.4 Dispatch, no single 1.0 edge)
//! - Crate-root private `use` alias resolution (`crate::PrivateAliasP3::create_p3()`)
//! - `?` operator with 1-arg `Result<T>` alias across multiple `From` impls

use std::collections::HashMap;
use std::sync::Mutex;

pub struct WinP3;
impl WinP3 {
    pub fn scale_p3(&self) -> f64 {
        1.0
    }
}

pub struct ViewP3;
impl ViewP3 {
    pub fn eval_p3(&self) -> u8 {
        1
    }
}

pub struct EntryP3 {
    pub win: Option<WinP3>,
    pub view: Option<ViewP3>,
}

pub struct CtxP3 {
    pub views: HashMap<u32, EntryP3>,
}

pub fn p3_destructure_and_map(ctx: CtxP3, id: u32) -> f64 {
    let CtxP3 { views } = ctx;
    let pair = views.get(&id).map(|e| (e.win.as_ref(), e.view.as_ref()));
    let mut total = 0.0;
    if let Some((Some(win), Some(v))) = pair {
        total += win.scale_p3();
        total += v.eval_p3() as f64;
    }
    total
}

pub trait WinOpsP3 {
    fn ops_scale_p3(&self) -> f64;
}

impl WinOpsP3 for WinP3 {
    fn ops_scale_p3(&self) -> f64 {
        2.0
    }
}

pub trait RuntimeP3 {
    type Win: WinOpsP3;
}

pub struct ShellP3<R: RuntimeP3> {
    pub inner: R::Win,
}

impl<R: RuntimeP3> ShellP3<R> {
    pub fn p3_assoc_field_chain(&self) -> f64 {
        self.inner.ops_scale_p3()
    }
}

pub struct StoreP3 {
    pub count: usize,
}
impl StoreP3 {
    pub fn push_p3(&mut self) {
        self.count += 1;
    }
}

pub struct HolderP3 {
    pub state: Mutex<StoreP3>,
}
impl HolderP3 {
    pub fn p3_wrapper_field_chain(&self) {
        self.state.lock().unwrap().push_p3();
    }
}

pub struct ItemP3;
impl ItemP3 {
    pub fn mk_a_p3() -> Self {
        Self
    }
    pub fn mk_b_p3() -> Self {
        Self
    }
    pub fn read_p3(&self) -> u8 {
        3
    }
}

pub fn p3_if_branch_local(flag: bool) -> u8 {
    let item = if flag {
        ItemP3::mk_a_p3()
    } else {
        ItemP3::mk_b_p3()
    };
    item.read_p3()
}

pub struct AliasTargetP3;
impl AliasTargetP3 {
    pub fn create_p3() -> u8 {
        7
    }
}

pub fn p3_crate_root_private_alias() -> u8 {
    crate::PrivateAliasP3::create_p3()
}

pub struct Error;
impl From<std::io::Error> for Error {
    fn from(_: std::io::Error) -> Self {
        Error
    }
}
pub type Result<T> = std::result::Result<T, Error>;

pub fn p3_try_multi_from() -> Result<()> {
    let _ = std::fs::read_to_string("a")?;
    Ok(())
}
