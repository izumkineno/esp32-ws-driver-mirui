//! Application logic: the monitor state model (`model`) and the
//! pure calculations behind the resource page (`monitor`: CPU
//! busy-window percentage, battery charge curve and trend state).
//! No esp-hal or mirui rendering dependencies beyond the model
//! macros in `model`.

pub mod model;
pub mod debug_ops;
pub mod monitor;
pub mod mp3;
pub mod sd_browser;
pub mod storage;
pub mod sd_ops;
pub mod memdump;
pub mod mic;
pub mod debug_log;
pub mod doro;
pub mod theme_cfg;
pub mod time_sync;
