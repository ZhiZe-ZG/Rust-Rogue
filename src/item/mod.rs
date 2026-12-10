//! Inventory items and their gameplay behavior.
//!
//! Item categories, inventory management, allocation, naming, and equipment
//! behavior live under this module.
//!
//! Dependencies are separate function parameters, not a shared item context.
//! Repeat command/direction/selection slots use shared `CommandValue` cells;
//! repeat counts use relaxed atomics. Neither holds a lock across callbacks.
//! Read-only metadata can be borrowed from local snapshots. Take write locks
//! briefly for updates so they do not span UI, combat, or daemon callbacks.
//! External gameplay/UI helpers still form singleton-backed boundaries outside
//! this module: supplying a separate dungeon does not retarget those helpers.

pub mod arena;
pub mod armor;
pub mod item_type;
pub mod pack;
pub mod potions;
pub mod rings;
pub mod scrolls;
pub mod sticks;
pub mod things;
pub mod weapons;
