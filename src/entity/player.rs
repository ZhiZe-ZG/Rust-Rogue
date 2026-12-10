//! Player movement, running, and the player/monster `THING` types.
//!
//! Ported from `src/c/move.c` to Rust, together with the shared `THING`,
//! `PLACE`, and `COORD` layouts the rest of the port relies on.
//!
//! Raw dependency pointers must be valid and initialized for the entire call,
//! including reentrant helpers. Callers must serialize access and must not keep
//! references to those slots alive across calls that can mutate them.
//! Repeat `count` is a shared atomic accessed with relaxed ordering, not a raw
//! dependency pointer.
use crate::config::GameConfig;
use std::sync::atomic::{AtomicU8, Ordering};
use crate::draw::{
    enter_room_in, leave_room_in, turnref_in,
};
use crate::entity::chase::{diag_ok, roomin};
use crate::entity::fight::{fight, swing};
use crate::entity::monsters::save;
use crate::entity::monsters::MonsterType;
use crate::game::globals::{MonsterInfo, ObjInfo};
use crate::item::arena::new_item_id;
use crate::item::armor::rust_armor_id;
use crate::item::pack::floor_at;
use crate::item::rings::RingType;
use crate::item::weapons::{fall, init_weapon};
use crate::dungeon::Dungeon;
use crate::machdep::flush_type;
use crate::misc::spread;
use crate::rip::death;
use crate::rnd::Random;
use crate::tile::{TrapHit, TrapType};
use crate::ui::output::msg_str;
use glam::IVec2;
use serde::{Deserialize, Serialize};
use std::ops::{BitAnd, BitAndAssign, BitOr, BitOrAssign, Not};

use crate::item::arena::ThingId;

pub use crate::entity::stats::Stats;

/// Actor (monster/player) status flags — the typed replacement for the legacy
/// `t_flags` bit field of [`ThingMonster`].
///
/// The original 16-bit pattern is preserved exactly so save files stay
/// byte-compatible; callers use the named constants and bit operations below
/// instead of raw octal literals.
#[derive(Copy, Clone, PartialEq, Eq, Default, Debug, Serialize, Deserialize)]
#[serde(transparent)]
pub struct MonsterFlags(i16);

impl MonsterFlags {
    pub const NONE: Self = Self(0);
    pub const CANHUH: Self = Self(0o0000001);
    pub const CANSEE: Self = Self(0o0000002);
    pub const BLIND: Self = Self(0o0000004);
    /// Monster "cancel" flag; shares the bit used by [`Self::LEVIT`].
    pub const CANCELLED: Self = Self(0o0000010);
    pub const LEVIT: Self = Self(0o0000010);
    pub const FOUND: Self = Self(0o0000020);
    pub const GREED: Self = Self(0o0000040);
    pub const HASTE: Self = Self(0o0000100);
    pub const TARGET: Self = Self(0o0000200);
    pub const HELD: Self = Self(0o0000400);
    pub const HUH: Self = Self(0o0001000);
    pub const INVIS: Self = Self(0o0002000);
    pub const MEAN: Self = Self(0o0004000);
    pub const HALU: Self = Self(0o0004000);
    pub const FLY: Self = Self(0o0004000);
    pub const REGEN: Self = Self(0o0010000);
    pub const RUN: Self = Self(0o0020000);
    pub const SEEMONST: Self = Self(0o0040000);
    pub const SLOW: Self = Self(0o0100000u16 as i16);

    /// Build from a raw bit pattern (used by the save/load layer).
    #[inline]
    pub const fn from_bits(bits: i16) -> Self {
        Self(bits)
    }

    /// The raw bit pattern (used by the save/load layer).
    #[inline]
    pub const fn bits(self) -> i16 {
        self.0
    }

    #[inline]
    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }

    /// Mirrors the legacy C test `(flags & flag) != 0` (any shared bit).
    #[inline]
    pub const fn contains(self, other: Self) -> bool {
        (self.0 & other.0) != 0
    }

    #[inline]
    pub fn insert(&mut self, other: Self) {
        self.0 |= other.0;
    }

    #[inline]
    pub fn remove(&mut self, other: Self) {
        self.0 &= !other.0;
    }

    #[inline]
    pub fn set(&mut self, other: Self, on: bool) {
        if on {
            self.insert(other);
        } else {
            self.remove(other);
        }
    }
}

impl BitOr for MonsterFlags {
    type Output = Self;
    #[inline]
    fn bitor(self, rhs: Self) -> Self {
        Self(self.0 | rhs.0)
    }
}

impl BitOrAssign for MonsterFlags {
    #[inline]
    fn bitor_assign(&mut self, rhs: Self) {
        self.0 |= rhs.0;
    }
}

impl BitAnd for MonsterFlags {
    type Output = Self;
    #[inline]
    fn bitand(self, rhs: Self) -> Self {
        Self(self.0 & rhs.0)
    }
}

impl BitAndAssign for MonsterFlags {
    #[inline]
    fn bitand_assign(&mut self, rhs: Self) {
        self.0 &= rhs.0;
    }
}

impl Not for MonsterFlags {
    type Output = Self;
    #[inline]
    fn not(self) -> Self {
        Self(!self.0)
    }
}

impl From<i16> for MonsterFlags {
    #[inline]
    fn from(bits: i16) -> Self {
        Self(bits)
    }
}

impl From<MonsterFlags> for i16 {
    #[inline]
    fn from(flags: MonsterFlags) -> Self {
        flags.0
    }
}

/// Object (item) flags — the typed replacement for the legacy `o_flags` bit
/// field of [`ThingObject`]. The 32-bit pattern is preserved exactly so save
/// files stay byte-compatible.
#[derive(Copy, Clone, PartialEq, Eq, Default, Debug, Serialize, Deserialize)]
#[serde(transparent)]
pub struct ObjectFlags(i32);

impl ObjectFlags {
    pub const NONE: Self = Self(0);
    pub const CURSED: Self = Self(0o0000001);
    pub const KNOW: Self = Self(0o0000002);
    pub const MISL: Self = Self(0o0000004);
    pub const MANY: Self = Self(0o0000010);
    pub const FOUND: Self = Self(0o0000020);
    pub const PROT: Self = Self(0o0000040);

    /// Build from a raw bit pattern (used by the save/load layer).
    #[inline]
    pub const fn from_bits(bits: i32) -> Self {
        Self(bits)
    }

    /// The raw bit pattern (used by the save/load layer).
    #[inline]
    pub const fn bits(self) -> i32 {
        self.0
    }

    /// Bitwise union of two flag sets as a `const` (the `BitOr` impl is not
    /// `const`, so `static` initialisers compose flags with this instead).
    #[inline]
    pub const fn union(self, other: Self) -> Self {
        Self(self.0 | other.0)
    }

    #[inline]
    pub const fn is_empty(self) -> bool {
        self.0 == 0
    }

    /// Mirrors the legacy C test `(flags & flag) != 0` (any shared bit).
    #[inline]
    pub const fn contains(self, other: Self) -> bool {
        (self.0 & other.0) != 0
    }

    #[inline]
    pub fn insert(&mut self, other: Self) {
        self.0 |= other.0;
    }

    #[inline]
    pub fn remove(&mut self, other: Self) {
        self.0 &= !other.0;
    }

    #[inline]
    pub fn set(&mut self, other: Self, on: bool) {
        if on {
            self.insert(other);
        } else {
            self.remove(other);
        }
    }
}

impl BitOr for ObjectFlags {
    type Output = Self;
    #[inline]
    fn bitor(self, rhs: Self) -> Self {
        Self(self.0 | rhs.0)
    }
}

impl BitOrAssign for ObjectFlags {
    #[inline]
    fn bitor_assign(&mut self, rhs: Self) {
        self.0 |= rhs.0;
    }
}

impl BitAnd for ObjectFlags {
    type Output = Self;
    #[inline]
    fn bitand(self, rhs: Self) -> Self {
        Self(self.0 & rhs.0)
    }
}

impl BitAndAssign for ObjectFlags {
    #[inline]
    fn bitand_assign(&mut self, rhs: Self) {
        self.0 &= rhs.0;
    }
}

impl Not for ObjectFlags {
    type Output = Self;
    #[inline]
    fn not(self) -> Self {
        Self(!self.0)
    }
}

impl From<i32> for ObjectFlags {
    #[inline]
    fn from(bits: i32) -> Self {
        Self(bits)
    }
}

impl From<ObjectFlags> for i32 {
    #[inline]
    fn from(flags: ObjectFlags) -> Self {
        flags.0
    }
}

const DOOR: u8 = b'+' as u8;
const FLOOR: u8 = b'.' as u8;
const PASSAGE: u8 = b'#' as u8;
const TRAP: u8 = b'^' as u8;
const STAIRS: u8 = b'%' as u8;
const SPACE: u8 = b' ' as u8;
const H_WALL: u8 = b'-' as u8;
const V_WALL: u8 = b'|' as u8;

const F_PASS: u8 = 0x80u8 as u8;
const F_REAL: u8 = 0x10u8 as u8;

const ARROW: i32 = 3;
const VS_POISON: i32 = 0;

/// The live chase destination of an actor, replacing the legacy stored
/// `*mut IVec2`.
///
/// Every variant names its target by a stable handle or index; the actual
/// coordinate is resolved on demand. No raw pointer to a monster, item, or
/// room-gold slot is ever stored on a [`ThingMonster`].
#[derive(Copy, Clone, PartialEq, Eq, Debug, Default)]
pub enum DestRef {
    /// No chase target.
    #[default]
    None,
    /// Chasing the hero (position read live from the supplied dungeon).
    Hero,
    /// Chasing the live monster with this id.
    Monster(crate::game::MonsterId),
    /// Chasing the floor object with this id.
    Object(crate::item::arena::ThingId),
    /// Heading for the gold stash of this room index.
    RoomGold(usize),
}

impl DestRef {
    /// Whether this destination is the hero.
    #[inline]
    pub const fn is_hero(self) -> bool {
        matches!(self, DestRef::Hero)
    }
}

/// Monster/player (actor) data for a [`Thing`], using native Rust types.
#[derive(Clone)]
pub struct ThingMonster {
    pub t_pos: IVec2,
    pub t_turn: bool,
    /// The monster's real identity (its kind).
    pub t_type: Option<MonsterType>,
    /// The glyph actually drawn (usually `t_type.glyph()`, but hidden as an
    /// item for Xerocs and randomized under hallucination).
    pub t_disguise: u8,
    pub t_oldch: u8,
    /// Chase destination, stored as a stable handle (see [`DestRef`]).
    pub t_dest: DestRef,
    pub t_flags: MonsterFlags,
    pub t_stats: Stats,
    pub t_room: Option<usize>,
    /// Items carried in this actor's pack, as arena handles (head first).
    pub t_pack: Vec<ThingId>,
    pub t_reserved: i32,
}

/// Object (item) data for a [`Thing`], using native Rust types. The `o_text`
/// and `o_label` string fields are owned Rust `String`s rather than C pointers.
///
/// This is a pure value type (no pointers), so it derives `Serialize` /
/// `Deserialize` for the RON save format directly.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct ThingObject {
    /// The item's kind (typed replacement for the legacy ASCII `o_type`).
    pub o_type: crate::item::item_type::ItemType,
    pub o_pos: IVec2,
    pub o_text: Option<String>,
    pub o_launch: i32,
    pub o_packch: u8,
    pub o_damage: [u8; 8],
    pub o_hurldmg: [u8; 8],
    pub o_count: i32,
    pub o_which: i32,
    pub o_hplus: i32,
    pub o_dplus: i32,
    pub o_arm: i32,
    pub o_flags: ObjectFlags,
    pub o_group: i32,
    pub o_label: Option<String>,
}

/// A game thing: either an actor (monster/player) or an object (item). This is
/// a pure Rust enum (`union`/C ABI and the intrusive list header have been
/// removed). It is `Clone` but not `Copy` because object string fields and the
/// actor pack are owned values.
#[derive(Clone)]
pub enum Thing {
    Monster { data: ThingMonster },
    Object { data: ThingObject },
}

// `Thing` is automatically `Send + Sync` because every field it holds
// (`ThingMonster`/`ThingObject` and their owned `String`/`Vec` members) is
// itself `Send + Sync`. It is stored inside `Mutex`/`RwLock`, which require
// those bounds, so no manual `unsafe impl` is needed.
impl Thing {
    /// Build an actor thing.
    pub const fn actor(data: ThingMonster) -> Self {
        Thing::Monster { data }
    }

    /// Build an object thing.
    pub const fn object(data: ThingObject) -> Self {
        Thing::Object { data }
    }
}

impl Default for ThingMonster {
    fn default() -> Self {
        ThingMonster {
            t_pos: IVec2 { x: 0, y: 0 },
            t_turn: false,
            t_type: None,
            t_disguise: 0,
            t_oldch: 0,
            t_dest: DestRef::None,
            t_flags: MonsterFlags::NONE,
            t_stats: Stats::default(),
            t_room: None,
            t_pack: Vec::new(),
            t_reserved: 0,
        }
    }
}

impl Default for ThingObject {
    fn default() -> Self {
        ThingObject {
            o_type: crate::item::item_type::ItemType::None,
            o_pos: IVec2 { x: 0, y: 0 },
            o_text: None,
            o_launch: 0,
            o_packch: 0,
            o_damage: [0; 8],
            o_hurldmg: [0; 8],
            o_count: 0,
            o_which: 0,
            o_hplus: 0,
            o_dplus: 0,
            o_arm: 0,
            o_flags: ObjectFlags::NONE,
            o_group: 0,
            o_label: None,
        }
    }
}

// ─── Pointer-free actor (monster) accessors ─────────────────────────────────

/// Read the actor's chase destination (a stable [`DestRef`] handle).
#[inline]
pub fn monster_dest(id: crate::game::MonsterId, dungeon: &Dungeon) -> DestRef {
    dungeon.monster_list
        .with(id, |t| match t {
            Thing::Monster { data } => data.t_dest,
            Thing::Object { .. } => DestRef::None,
        })
        .unwrap_or(DestRef::None)
}

/// Set the actor's chase destination.
#[inline]
pub fn set_monster_dest(id: crate::game::MonsterId, value: DestRef, dungeon: &Dungeon) {
    dungeon.monster_list.with_mut(id, |t| {
        if let Thing::Monster { data } = t {
            data.t_dest = value;
        }
    });
}

/// Whether the actor is chasing the hero.
#[inline]
pub fn is_monster_dest_hero(id: crate::game::MonsterId, dungeon: &Dungeon) -> bool {
    matches!(monster_dest(id, dungeon), DestRef::Hero)
}

/// Make the actor chase the hero (clearing any stored destination).
#[inline]
pub fn set_monster_dest_hero(id: crate::game::MonsterId, dungeon: &Dungeon) {
    set_monster_dest(id, DestRef::Hero, dungeon);
}

/// The actor's pack as arena handles, head first.
#[inline]
pub fn monster_pack(id: crate::game::MonsterId, dungeon: &Dungeon) -> Vec<ThingId> {
    dungeon.monster_list
        .with(id, |t| match t {
            Thing::Monster { data } => data.t_pack.clone(),
            Thing::Object { .. } => Vec::new(),
        })
        .unwrap_or_default()
}

/// Replace the actor's pack with `pack`.
#[inline]
pub fn set_monster_pack(id: crate::game::MonsterId, pack: Vec<ThingId>, dungeon: &Dungeon) {
    dungeon.monster_list.with_mut(id, |t| {
        if let Thing::Monster { data } = t {
            data.t_pack = pack;
        }
    });
}

/// Prepend the object `item` to the actor `owner`'s pack.
pub fn attach_pack_id(owner: crate::game::MonsterId, item: ThingId, dungeon: &Dungeon) {
    dungeon.monster_list.with_mut(owner, |t| {
        if let Thing::Monster { data } = t {
            data.t_pack.insert(0, item);
        }
    });
}

/// Unlink the object `item` from the actor `owner`'s pack.
pub fn detach_pack_id(owner: crate::game::MonsterId, item: ThingId, dungeon: &Dungeon) {
    dungeon.monster_list.with_mut(owner, |t| {
        if let Thing::Monster { data } = t {
            data.t_pack.retain(|&x| x != item);
        }
    });
}

/// Drop every item in the actor `owner`'s pack.
pub fn free_pack_id(owner: crate::game::MonsterId, dungeon: &Dungeon) {
    let pack = dungeon.monster_list
        .with_mut(owner, |t| match t {
            Thing::Monster { data } => std::mem::take(&mut data.t_pack),
            Thing::Object { .. } => Vec::new(),
        })
        .unwrap_or_default();
    for id in pack {
        let _ = dungeon.objects.remove(id);
    }
}

/// Remove the monster `id` from the live monster list.
pub fn discard_monster(id: crate::game::MonsterId, dungeon: &Dungeon) {
    let _ = dungeon.monster_list.remove(id);
}

#[inline]
fn player_has(flag: MonsterFlags, dungeon: &Dungeon) -> bool {
    dungeon.player.has_flag(flag)
}

/// Rendering glyph from the supplied model, without a monster overlay.
pub(crate) fn cell_glyph(y: i32, x: i32, dungeon: &Dungeon) -> u8 {
    let items = dungeon.with_level(|level| level.items.clone());
    for id in items {
        if let Some(glyph) = dungeon.objects.with_object(id, |object| {
            (object.o_pos == IVec2::new(x, y)).then(|| crate::draw::item_glyph(object.o_type) as u8)
        }).flatten() {
            return glyph;
        }
    }
    dungeon.with_level(|level| {
        use crate::tile::Tile;
        let pos = IVec2::new(x, y);
        let idx = y as usize * GameConfig::LEVEL_WIDTH + x as usize;
        let wall = || {
            let is_wall = |pos| matches!(level.map.get(pos), Some(Tile::Wall | Tile::HiddenDoor | Tile::Door));
            if y > 0 && is_wall(pos - IVec2::Y) && is_wall(pos + IVec2::Y) {
                V_WALL
            } else {
                H_WALL
            }
        };
        match level.map.get(pos).unwrap_or(Tile::Empty) {
            Tile::Empty => SPACE,
            Tile::Floor => FLOOR,
            Tile::Wall => wall(),
            Tile::HiddenDoor if !level.flags.real[idx] => wall(),
            Tile::HiddenDoor | Tile::Door => DOOR,
            Tile::Passage => PASSAGE,
            Tile::Stairs => STAIRS,
            Tile::Trap(_) if level.flags.seen[idx] => TRAP,
            Tile::Trap(_) => FLOOR,
        }
    })
}

fn winat(y: i32, x: i32, dungeon: &Dungeon) -> u8 {
    dungeon.monster_map.at(y as usize, x as usize)
        .and_then(|id| dungeon.monster_list.with(id, |thing| match thing {
            Thing::Monster { data } => Some(data.t_disguise),
            Thing::Object { .. } => None,
        }).flatten())
        .unwrap_or_else(|| cell_glyph(y, x, dungeon))
}

fn flat_at(y: i32, x: i32, dungeon: &Dungeon) -> u8 {
    dungeon.with_level(|level| {
        let idx = y as usize * GameConfig::LEVEL_WIDTH + x as usize;
        let mut flags = level.flags.passnum[idx] & crate::draw::F_PNUM;
        if level.flags.passage[idx] { flags |= F_PASS; }
        if level.flags.seen[idx] { flags |= crate::draw::F_SEEN; }
        if level.flags.real[idx] { flags |= F_REAL; }
        flags | (level.tile_at(y as usize, x as usize).trap() as u8 & crate::draw::F_TMASK)
    })
}

/// Update the supplied hero's experience level and hit points.
///
/// `e_levels` must point to a valid, zero-terminated experience table.
pub unsafe fn check_level(random: &mut Random, dungeon: &Dungeon, e_levels: *const [i32; 21]) {
    let experience = dungeon.player.stats().experience;
    let mut level = 0;
    while level < 21 && (*e_levels)[level] != 0 && (*e_levels)[level] <= experience {
        level += 1;
    }
    let level = level as i32 + 1;
    let old_level = dungeon.player.level();
    dungeon.player.with_stats_mut(|stats| stats.level = level);
    if level > old_level {
        let add = random.roll(level - old_level, 10);
        dungeon.player.with_stats_mut(|stats| {
            stats.max_hit_points += add;
            stats.hit_points += add;
        });
        msg_str(&format!("welcome to level {level}"));
    }
}

/// Change the supplied hero's strength and update its unmodified maximum.
///
/// The maximum's write lock recovers poison and is acquired only after other
/// gameplay calls, so no guard spans a callback or reentrant helper.
pub unsafe fn chg_str(amt: i32, dungeon: &Dungeon, max_stats: &std::sync::RwLock<Stats>) {
    if amt == 0 { return; }
    let strength = (dungeon.player.stats().strength as i32 + amt).clamp(3, 31) as u32;
    dungeon.player.with_stats_mut(|stats| stats.strength = strength);
    let mut unmodified = strength;
    for hand in 0..2 {
        if let Some(bonus) = dungeon.player.equipment().ring_arm(hand) {
            unmodified = (unmodified as i32 - bonus).max(3) as u32;
        }
    }
    let mut maximum = max_stats.write().unwrap_or_else(|poison| poison.into_inner());
    if unmodified > maximum.strength {
        maximum.strength = unmodified;
    }
}

#[inline]
unsafe fn coord_eq(a: IVec2, b: IVec2) -> bool {
    a.x == b.x && a.y == b.y
}

#[inline]
unsafe fn is_upper(ch: u8) -> bool {
    (ch as u8).is_ascii_uppercase()
}

/// turn_ok:
/// Decide whether it is legal to turn onto the given space.
pub unsafe fn turn_ok(y: i32, x: i32, dungeon: &Dungeon) -> u8 {
    let flags = flat_at(y, x, dungeon) as u8;
    if dungeon.with_level(|level| level.is_door_at(y as usize, x as usize))
        || (flags & (F_REAL as u8 | F_PASS as u8)) == (F_REAL as u8 | F_PASS as u8)
    {
        true as u8
    } else {
        0
    }
}

#[inline]
unsafe fn move_stuff(next_pos: &mut IVec2, fl: u8, dungeon: &Dungeon, ui: &crate::ui::terminal::UiState, random: &mut Random, history: &crate::dungeon::LampHistory) {
    let hero = dungeon.player.pos();
    move_stuff_with_callbacks(*next_pos, fl, dungeon, history,
        || ui.write_glyph_at(hero, floor_at(dungeon) as char),
        |position| leave_room_in(dungeon, ui, position, random));
}

fn move_stuff_with_callbacks(next_pos: IVec2, fl: u8, dungeon: &Dungeon,
    history: &crate::dungeon::LampHistory, redraw: impl FnOnce(), leave: impl FnOnce(IVec2)) {
    redraw();
    if (fl as u8 & F_PASS as u8) != 0
        && history_was_door(dungeon, history)
    {
        leave(next_pos);
    }
    dungeon.player.set_pos(next_pos);
}

/// Read history here, not at movement entry: earlier callbacks can call look.
fn history_was_door(dungeon: &Dungeon, history: &crate::dungeon::LampHistory) -> bool {
    let (oldpos, _) = history.get();
    dungeon.with_level(|level| level.is_door_at(oldpos.y as usize, oldpos.x as usize))
}

/// Applies the trap at the given map cell, returning the trap kind that fired.
///
/// The cell's trap nibble holds the trap number (0-7). If the hero is
/// levitating, no trap effect applies. Uses the C engine helpers (`msg`,
/// `roll`, `spread`, `teleport`, ...) exactly as the legacy `be_trapped` did,
/// but is callable only from Rust.
pub unsafe fn be_trapped(
    pos: IVec2,
    dungeon: &Dungeon,
    random: &mut Random,
    running: &std::sync::atomic::AtomicU8,
    count: &std::sync::atomic::AtomicI32,
    no_move: &std::sync::atomic::AtomicI32,
    no_command: &std::sync::atomic::AtomicI32,
    group: &std::sync::atomic::AtomicI32,
    has_hit: &std::sync::atomic::AtomicU8,
    weap_info: *const [ObjInfo; 10],
    to_death: &std::sync::atomic::AtomicU8,
    terse: *const u8,
    max_stats: &std::sync::RwLock<Stats>,
    see_floor: &AtomicU8,
    jump: &AtomicU8,
    firstmove: &AtomicU8,
    door_stop: &AtomicU8,
    runch: &crate::command_dispatch::CommandValue<crate::direction::Direction>,
    history: &crate::dungeon::LampHistory,
) -> TrapType {
    be_trapped_in(pos, dungeon, &crate::ui::terminal::UI,
        random, running, count, no_move, no_command, group, has_hit, weap_info, to_death,
        terse, max_stats, see_floor, jump, firstmove, door_stop, runch, history)
}

unsafe fn be_trapped_in(
    pos: IVec2,
    dungeon: &Dungeon,
    ui: &crate::ui::terminal::UiState,
    random: &mut Random,
    running: &std::sync::atomic::AtomicU8,
    count: &std::sync::atomic::AtomicI32,
    no_move: &std::sync::atomic::AtomicI32,
    no_command: &std::sync::atomic::AtomicI32,
    group: &std::sync::atomic::AtomicI32,
    has_hit: &std::sync::atomic::AtomicU8,
    weap_info: *const [ObjInfo; 10],
    to_death: &std::sync::atomic::AtomicU8,
    terse: *const u8,
    max_stats: &std::sync::RwLock<Stats>,
    see_floor: &AtomicU8,
    jump: &AtomicU8,
    firstmove: &AtomicU8,
    door_stop: &AtomicU8,
    runch: &crate::command_dispatch::CommandValue<crate::direction::Direction>,
    history: &crate::dungeon::LampHistory,
) -> TrapType {
    let trap =
        dungeon.with_level(|current| current.trap_at(pos.y as usize, pos.x as usize));

    if dungeon.player.has_flag(MonsterFlags::LEVIT) {
        return TrapType::Rust;
    }

    running.store(false as u8, Ordering::Relaxed);
    count.store(0, Ordering::Relaxed);
    dungeon.with_level_mut(|current| {
        current.reveal_trap(pos.y as usize, pos.x as usize);
    });

    let mut hit = TrapHit::Miss;

    match trap {
        TrapType::Door => {
            dungeon.set_current_depth(dungeon.current_depth() + 1);
            dungeon.new_level_with_random(random);
        }
        TrapType::Bear => {
            crate::command_dispatch::add_disabled_turns(no_move, spread(3, random));
        }
        TrapType::Mystery => {}
        TrapType::Sleep => {
            crate::command_dispatch::add_disabled_turns(no_command, spread(5, random));
            dungeon.player.remove_flag(MonsterFlags::RUN);
        }
        TrapType::Arrow => {
            let stats = dungeon.player.stats();
            let hit_roll = swing(stats.level - 1, stats.armor, 1, random);
            if hit_roll != 0 {
                let damage = random.roll(1, 6);
                dungeon.player.with_stats_mut(|stats| {
                    stats.hit_points -= damage;
                });
                hit = if dungeon.player.stats().hit_points <= 0 {
                    TrapHit::Kill
                } else {
                    TrapHit::Hit
                };
            } else {
                let arrow = new_item_id(&dungeon.objects);
                init_weapon(
                    arrow,
                    ARROW,
                    random,
                    dungeon,
                    group,
                );
                dungeon.objects.with_object_mut(arrow, |o| {
                    o.o_count = 1;
                    o.o_pos = dungeon.player.pos();
                });
                let weap_info = (*weap_info).clone();
                fall(
                    arrow,
                    false,
                    has_hit,
                    random,
                    dungeon,
                    &weap_info,
                );
                hit = TrapHit::Miss;
            }
        }
        TrapType::Teleport => {
            crate::wizard::teleport_in(dungeon, ui, random, see_floor, jump, firstmove, door_stop, runch, history, no_move);
        }
        TrapType::Dart => {
            let stats = dungeon.player.stats();
            let hit_roll = swing(stats.level + 1, stats.armor, 1, random);
            if hit_roll == 0 {
                hit = TrapHit::Miss;
            } else {
                let damage = random.roll(1, 4);
                dungeon.player.with_stats_mut(|stats| {
                    stats.hit_points -= damage;
                });
                if dungeon.player.stats().hit_points <= 0 {
                    hit = TrapHit::Kill;
                } else {
                    if !dungeon.player.wearing_ring(RingType::SustainStrength) && save(VS_POISON, random, dungeon) == 0 {
                        chg_str(-1, dungeon, max_stats);
                    }
                    hit = TrapHit::Hit;
                }
            }
        }
        TrapType::Rust => {
            let message = trap.msg(hit, random);
            if let Some(msg) = message {
                crate::ui::output::msg_str_in(ui, &msg);
            }
            rust_armor_id(
                dungeon.player.equipment().armor_id(),
                dungeon,
                to_death.load(Ordering::Relaxed),
                *terse,
            );
        }
    }

    // Send the message after the effect for every trap except `Rust`, which
    // prints its message before applying the effect above.
    if trap != TrapType::Rust {
        let message = trap.msg(hit, random);
        if let Some(msg) = message {
            crate::ui::output::msg_str_in(ui, &msg);
        }
    }

    if hit == TrapHit::Kill {
        if !std::ptr::eq(dungeon, &crate::dungeon::DUNGEON) {
            dungeon.set_playing(false);
            return trap;
        }
        death(if trap == TrapType::Arrow {
            b'a' as u8
        } else {
            b'd' as u8
        });
        if crate::startup::exit_requested() {
            return trap;
        }
    }

    if std::ptr::eq(ui, &crate::ui::terminal::UI) {
        flush_type();
    }
    trap
}

#[inline]
unsafe fn try_passgo_turn(
    dy: &mut i32, dx: &mut i32, dungeon: &Dungeon, ui: &crate::ui::terminal::UiState,
    passgo: &std::sync::atomic::AtomicU8, running: &std::sync::atomic::AtomicU8, runch: &crate::command_dispatch::CommandValue<crate::direction::Direction>,
    jump: &AtomicU8,
) -> bool {
    try_passgo_turn_with_redraw(dy, dx, dungeon, passgo, running, runch, || turnref_in(dungeon, ui, jump))
}

/// Release direction access before redrawing; callbacks may change run state.
unsafe fn try_passgo_turn_with_redraw(
    dy: &mut i32, dx: &mut i32, dungeon: &Dungeon,
    passgo: &AtomicU8, running: &std::sync::atomic::AtomicU8,
    runch: &crate::command_dispatch::CommandValue<crate::direction::Direction>,
    mut redraw: impl FnMut(),
) -> bool {
    let current_room = dungeon.player.room();
    if passgo.load(Ordering::Relaxed) == 0
        || running.load(Ordering::Relaxed) == 0
        || current_room.is_none()
        || !dungeon.with_level(|level| level.room_gone(current_room))
        || player_has(MonsterFlags::BLIND, dungeon)
    {
        return false;
    }

    let hero = dungeon.player.pos();
    if runch.get() == crate::direction::Direction::West || runch.get() == crate::direction::Direction::East {
        let b1 = hero.y != 1 && turn_ok(hero.y - 1, hero.x, dungeon) != 0;
        let b2 = hero.y != GameConfig::SCREEN_LINES - 2 && turn_ok(hero.y + 1, hero.x, dungeon) != 0;
        if !(b1 ^ b2) {
            return false;
        }
        if b1 {
            runch.set(crate::direction::Direction::North);
            *dy = -1;
        } else {
            runch.set(crate::direction::Direction::South);
            *dy = 1;
        }
        *dx = 0;
        redraw();
        true
    } else if runch.get() == crate::direction::Direction::South
        || runch.get() == crate::direction::Direction::North
    {
        let b1 = hero.x != 0 && turn_ok(hero.y, hero.x - 1, dungeon) != 0;
        let b2 = hero.x != GameConfig::SCREEN_COLS - 1 && turn_ok(hero.y, hero.x + 1, dungeon) != 0;
        if !(b1 ^ b2) {
            return false;
        }
        if b1 {
            runch.set(crate::direction::Direction::West);
            *dx = -1;
        } else {
            runch.set(crate::direction::Direction::East);
            *dx = 1;
        }
        *dy = 0;
        redraw();
        true
    } else {
        false
    }
}

/// Global "next hero position" used by the save/load subsystem (state.c).
///
/// Re-exported from [`crate::game::globals`], the single owner of process-wide
/// game state.

/// do_run:
/// Start the hero running in the chosen direction.
pub unsafe fn do_run(
    direction: crate::direction::Direction,
    running: &std::sync::atomic::AtomicU8,
    after: &std::sync::atomic::AtomicU8,
    runch: &crate::command_dispatch::CommandValue<crate::direction::Direction>,
) {
    running.store(true as u8, Ordering::Relaxed);
    after.store(false as u8, Ordering::Relaxed);
    runch.set(direction);
}

/// do_move:
/// Check to see that a move is legal. If it is, handle the consequences.
pub unsafe fn do_move(
    dy: i32,
    dx: i32,
    dungeon: &Dungeon,
    random: &mut Random,
    firstmove: &std::sync::atomic::AtomicU8,
    no_move: &std::sync::atomic::AtomicI32,
    after: &std::sync::atomic::AtomicU8,
    running: &std::sync::atomic::AtomicU8,
    to_death: &std::sync::atomic::AtomicU8,
    passgo: &std::sync::atomic::AtomicU8,
    runch: &crate::command_dispatch::CommandValue<crate::direction::Direction>,
    oldpos: &crate::dungeon::LampHistory,
    count: &std::sync::atomic::AtomicI32,
    no_command: &std::sync::atomic::AtomicI32,
    group: &std::sync::atomic::AtomicI32,
    has_hit: &std::sync::atomic::AtomicU8,
    weap_info: *const [ObjInfo; 10],
    terse: *const u8,
    max_stats: &std::sync::RwLock<Stats>,
    quiet: &std::sync::atomic::AtomicI32,
    kamikaze: &std::sync::atomic::AtomicU8,
    vf_hit: &std::sync::atomic::AtomicI32,
    fight_flush: &std::sync::atomic::AtomicU8,
    monsters: &std::sync::RwLock<[MonsterInfo; 26]>,
    e_levels: *const [i32; 21],
    jump: &AtomicU8,
    see_floor: &AtomicU8,
    door_stop: &AtomicU8,
) -> Option<u8> {
    do_move_in(dy, dx, dungeon, &crate::ui::terminal::UI,
        random, firstmove, no_move, after, running, to_death, passgo, runch, oldpos, count,
        no_command, group, has_hit, weap_info, terse, max_stats, quiet, kamikaze, vf_hit, fight_flush, monsters, e_levels, jump, see_floor, door_stop)
}

pub(crate) unsafe fn do_move_in(
    dy: i32,
    dx: i32,
    dungeon: &Dungeon,
    ui: &crate::ui::terminal::UiState,
    random: &mut Random,
    firstmove: &std::sync::atomic::AtomicU8,
    no_move: &std::sync::atomic::AtomicI32,
    after: &std::sync::atomic::AtomicU8,
    running: &std::sync::atomic::AtomicU8,
    to_death: &std::sync::atomic::AtomicU8,
    passgo: &std::sync::atomic::AtomicU8,
    runch: &crate::command_dispatch::CommandValue<crate::direction::Direction>,
    oldpos: &crate::dungeon::LampHistory,
    count: &std::sync::atomic::AtomicI32,
    no_command: &std::sync::atomic::AtomicI32,
    group: &std::sync::atomic::AtomicI32,
    has_hit: &std::sync::atomic::AtomicU8,
    weap_info: *const [ObjInfo; 10],
    terse: *const u8,
    max_stats: &std::sync::RwLock<Stats>,
    quiet: &std::sync::atomic::AtomicI32,
    kamikaze: &std::sync::atomic::AtomicU8,
    vf_hit: &std::sync::atomic::AtomicI32,
    fight_flush: &std::sync::atomic::AtomicU8,
    monsters: &std::sync::RwLock<[MonsterInfo; 26]>,
    e_levels: *const [i32; 21],
    jump: &AtomicU8,
    see_floor: &AtomicU8,
    door_stop: &AtomicU8,
) -> Option<u8> {
    let mut pickup = None;
    let mut next_pos = IVec2 { x: 0, y: 0 };
    let mut current_dy = dy;
    let mut current_dx = dx;
    let hero = dungeon.player.pos();
    let mut ch: u8;
    let fl: u8;

    firstmove.store(0, Ordering::Relaxed);
    if no_move.load(Ordering::Relaxed) != 0 {
        no_move.store(no_move.load(Ordering::Relaxed) - 1, Ordering::Relaxed);
        crate::ui::output::msg_str_in(ui, "you are still stuck in the bear trap");
        return None;
    }

    if player_has(MonsterFlags::HUH, dungeon) && random.rnd(5) != 0
    {
        next_pos = crate::entity::rndmove::rndmove_from(hero, random, dungeon);
        if coord_eq(next_pos, hero) {
            after.store(false as u8, Ordering::Relaxed);
            running.store(false as u8, Ordering::Relaxed);
            to_death.store(false as u8, Ordering::Relaxed);
            return None;
        }
    } else {
        next_pos.y = hero.y + current_dy;
        next_pos.x = hero.x + current_dx;
    }

    loop {
        if next_pos.x < 0
            || next_pos.x >= GameConfig::SCREEN_COLS
            || next_pos.y <= 0
            || next_pos.y >= GameConfig::SCREEN_LINES - 1
        {
            if try_passgo_turn(&mut current_dy, &mut current_dx, dungeon, ui, passgo, running, runch, jump) {
                next_pos.y = hero.y + current_dy;
                next_pos.x = hero.x + current_dx;
                continue;
            }
            running.store(false as u8, Ordering::Relaxed);
            after.store(false as u8, Ordering::Relaxed);
            return None;
        }
        break;
    }

    if diag_ok(hero, next_pos, dungeon) == 0 {
        after.store(false as u8, Ordering::Relaxed);
        running.store(false as u8, Ordering::Relaxed);
        return None;
    }

    if running.load(Ordering::Relaxed) != 0 && coord_eq(hero, next_pos) {
        running.store(false as u8, Ordering::Relaxed);
    }

    fl = flat_at(next_pos.y, next_pos.x, dungeon);
    ch = winat(next_pos.y, next_pos.x, dungeon);

    if (fl as u8 & F_REAL as u8) == 0 && ch == FLOOR {
        if !player_has(MonsterFlags::LEVIT, dungeon) {
            dungeon.with_level_mut(|level| {
                level.reveal_trap(next_pos.y as usize, next_pos.x as usize);
            });
            ch = TRAP;
        }
    } else if player_has(MonsterFlags::HELD, dungeon) && ch != b'F' as u8 {
        crate::ui::output::msg_str_in(ui, "you are being held");
        return None;
    }
    match ch {
        SPACE | H_WALL | V_WALL => {
            running.store(false as u8, Ordering::Relaxed);
            after.store(false as u8, Ordering::Relaxed);
        }
        DOOR => {
            running.store(false as u8, Ordering::Relaxed);
            if (flat_at(hero.y, hero.x, dungeon) as u8 & F_PASS as u8) != 0 {
                enter_room_in(dungeon, ui, next_pos, random);
            }
            move_stuff(&mut next_pos, fl, dungeon, ui, random, oldpos);
        }
        TRAP => {
            let trap = be_trapped_in(next_pos, dungeon, ui, random, running, count, no_move,
                no_command, group, has_hit, weap_info, to_death, terse, max_stats,
                see_floor, jump, firstmove, door_stop, runch, oldpos);
            if trap == TrapType::Door || trap == TrapType::Teleport {
                return None;
            }
            move_stuff(&mut next_pos, fl, dungeon, ui, random, oldpos);
        }
        PASSAGE => {
            dungeon.player.set_room(roomin(hero, dungeon));
            move_stuff(&mut next_pos, fl, dungeon, ui, random, oldpos);
        }
        FLOOR => {
            if (fl as u8 & F_REAL as u8) == 0 {
                be_trapped_in(dungeon.player.pos(), dungeon, ui, random, running, count, no_move,
                    no_command, group, has_hit, weap_info, to_death, terse, max_stats,
                    see_floor, jump, firstmove, door_stop, runch, oldpos);
            }
            move_stuff(&mut next_pos, fl, dungeon, ui, random, oldpos);
        }
        STAIRS => {
            dungeon.set_seen_stairs(true);
            running.store(false as u8, Ordering::Relaxed);
            if is_upper(ch) || dungeon.monster_map.at(next_pos.y as usize, next_pos.x as usize).is_some() {
                fight(next_pos, dungeon.player.weapon_id(), false as u8, random, dungeon,
                    count, quiet, has_hit, to_death, kamikaze, vf_hit, fight_flush,
                    monsters, weap_info, e_levels);
            } else {
                pickup = Some(ch);
                move_stuff(&mut next_pos, fl, dungeon, ui, random, oldpos);
            }
        }
        _ => {
            running.store(false as u8, Ordering::Relaxed);
            if is_upper(ch) || dungeon.monster_map.at(next_pos.y as usize, next_pos.x as usize).is_some() {
                fight(next_pos, dungeon.player.weapon_id(), false as u8, random, dungeon,
                    count, quiet, has_hit, to_death, kamikaze, vf_hit, fight_flush,
                    monsters, weap_info, e_levels);
            } else {
                if ch != STAIRS {
                    pickup = Some(ch);
                }
                move_stuff(&mut next_pos, fl, dungeon, ui, random, oldpos);
            }
        }
    }
    pickup
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::item::arena::{allocated_count, new_item_id, new_object_id};

    #[test]
    fn passgo_turn_updates_owned_direction_before_reentrant_redraw() {
        use crate::direction::Direction;
        for (initial, target) in [(Direction::East, Direction::North),
            (Direction::West, Direction::South), (Direction::North, Direction::West),
            (Direction::South, Direction::East)] {
            let dungeon = Dungeon::empty();
            let hero = IVec2::new(10, 10);
            dungeon.player.set_pos(hero);
            dungeon.player.set_room(Some(0));
            dungeon.with_level_mut(|level| {
                level.rooms[0].gone = true;
                level.map.set(hero + target.delta(), crate::tile::Tile::Door);
            });
            let runch = &dungeon.command_state.runch;
            runch.set(initial);
            let mut dy = initial.delta().y;
            let mut dx = initial.delta().x;
            let running = AtomicU8::new(1);
            let passgo = AtomicU8::new(1);
            let mut calls = 0;
            unsafe {
                assert!(try_passgo_turn_with_redraw(&mut dy, &mut dx, &dungeon,
                    &passgo, &running, runch, || {
                        calls += 1;
                        assert_eq!(runch.get(), target);
                        runch.set(Direction::None);
                    }));
            }
            assert_eq!(calls, 1);
            assert_eq!(IVec2::new(dx, dy), target.delta());
            assert_eq!(runch.get(), Direction::None, "callback update must survive redraw");
            passgo.store(0, Ordering::Relaxed);
            runch.set(initial);
            unsafe {
                assert!(!try_passgo_turn_with_redraw(&mut dy, &mut dx, &dungeon,
                    &passgo, &running, runch, || panic!("disabled passgo redrew")));
            }
            assert_eq!(runch.get(), initial);
        }
    }

    #[test]
    fn passgo_rejects_ambiguous_corridors_and_non_cardinal_directions() {
        use crate::direction::Direction;
        let dungeon = Dungeon::empty();
        let hero = IVec2::new(10, 10);
        dungeon.player.set_pos(hero);
        dungeon.player.set_room(Some(0));
        dungeon.with_level_mut(|level| {
            level.rooms[0].gone = true;
            for direction in [Direction::North, Direction::South, Direction::East, Direction::West] {
                level.map.set(hero + direction.delta(), crate::tile::Tile::Door);
            }
        });
        for direction in [Direction::None, Direction::North, Direction::South, Direction::East,
            Direction::West, Direction::NorthWest, Direction::NorthEast,
            Direction::SouthWest, Direction::SouthEast] {
            dungeon.command_state.runch.set(direction);
            let mut dy = direction.delta().y;
            let mut dx = direction.delta().x;
            unsafe {
                assert!(!try_passgo_turn_with_redraw(&mut dy, &mut dx, &dungeon,
                    &AtomicU8::new(1), &AtomicU8::new(1), &dungeon.command_state.runch,
                    || panic!("ambiguous turn redrew")));
            }
            assert_eq!(dungeon.command_state.runch.get(), direction);
            assert_eq!(IVec2::new(dx, dy), direction.delta());
        }
    }

    #[test]
    fn movement_history_is_read_after_a_callback_updates_it() {
        let dungeon = Dungeon::empty();
        let floor = IVec2::new(4, 5);
        let door = IVec2::new(6, 7);
        dungeon.with_level_mut(|level| {
            level.map.set(floor, crate::tile::Tile::Floor);
            level.map.set(door, crate::tile::Tile::Door);
        });
        dungeon.lamp_history.set(floor, Some(1));
        assert!(!history_was_door(&dungeon, &dungeon.lamp_history));
        let callback = || dungeon.lamp_history.set(door, Some(2));
        callback();
        assert!(history_was_door(&dungeon, &dungeon.lamp_history));
        assert_eq!(dungeon.lamp_history.get(), (door, Some(2)));
    }

    #[test]
    fn move_stuff_observes_history_changed_by_render_callback() {
        let dungeon = Dungeon::empty();
        let floor = IVec2::new(4, 5);
        let door = IVec2::new(6, 7);
        let destination = IVec2::new(8, 9);
        dungeon.with_level_mut(|level| {
            level.map.set(floor, crate::tile::Tile::Floor);
            level.map.set(door, crate::tile::Tile::Door);
        });
        dungeon.lamp_history.set(floor, None);
        let left = std::cell::Cell::new(false);
        move_stuff_with_callbacks(destination, F_PASS, &dungeon, &dungeon.lamp_history,
            || dungeon.lamp_history.set(door, Some(1)),
            |pos| { assert_eq!(pos, destination); left.set(true); });
        assert!(left.get(), "door history must be read after redraw callback");
        assert_eq!(dungeon.player.pos(), destination);
        // The inverse transition must also be observed, rather than cached true.
        left.set(false);
        move_stuff_with_callbacks(floor, F_PASS, &dungeon, &dungeon.lamp_history,
            || dungeon.lamp_history.set(floor, None), |_| left.set(true));
        assert!(!left.get());
        assert_eq!(dungeon.player.pos(), floor);
    }

    /// Retained test serialization; all model state below is dungeon-local.
    fn serial() -> std::sync::MutexGuard<'static, ()> {
        static LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());
        LOCK.lock().unwrap_or_else(|poison| poison.into_inner())
    }

    /// Attaching then detaching a pack handle preserves the remaining order.
    #[test]
    fn blocked_movement_returns_no_pickup_code() {
        let dungeon = Dungeon::empty();
        let mut random = crate::dungeon::DUNGEON.random.lock().unwrap();
        let firstmove = &dungeon.command_state.firstmove;
        firstmove.store(1, Ordering::Relaxed);
        let no_move = std::sync::atomic::AtomicI32::new(0);
        let after = AtomicU8::new(0);
        let running = std::sync::atomic::AtomicU8::new(0);
        let to_death = std::sync::atomic::AtomicU8::new(0);
        let passgo = AtomicU8::new(0);
        let runch = &dungeon.command_state.runch;
        let oldpos = dungeon.player.pos();
        let no_command = std::sync::atomic::AtomicI32::new(0);
        let has_hit = std::sync::atomic::AtomicU8::new(0);
        let kamikaze = std::sync::atomic::AtomicU8::new(0);
        let vf_hit = std::sync::atomic::AtomicI32::new(0);
        let fight_flush = AtomicU8::new(0);
        let terse = 0;
        for initial in [0, 2, 1, -1] {
            no_move.store(initial, Ordering::Relaxed);
            no_command.store(7, Ordering::Relaxed);
            firstmove.store(1, Ordering::Relaxed);
            after.store(1, Ordering::Relaxed);
            unsafe {
                let result = do_move(-100, -100, &dungeon, &mut random,
                    firstmove, &no_move, &after,
                    &running, &to_death, &passgo,
                    runch, &dungeon.lamp_history, &dungeon.command_state.count,
                    &no_command, &dungeon.group, &has_hit,
                    &{ dungeon.weap_info.read().unwrap().clone() }, &terse,
                    &dungeon.player.max_stats, &dungeon.player.quiet,
                    &kamikaze, &vf_hit, &fight_flush,
                    &dungeon.monster_info, &crate::game::globals::e_levels, dungeon.jump_atomic(), dungeon.see_floor_atomic(), &dungeon.command_state.door_stop);
                assert_eq!(result, None);
            }
            assert_eq!(after.load(Ordering::Relaxed), if initial == 0 { 0 } else { 1 });
            assert_eq!(no_move.load(Ordering::Relaxed), if initial == 0 { 0 } else { initial - 1 });
            assert_eq!(no_command.load(Ordering::Relaxed), 7);
            assert_eq!(firstmove.load(Ordering::Relaxed), 0);
            assert_eq!(dungeon.player.pos(), oldpos);
        }
    }

    #[test]
    fn bear_and_sleep_traps_add_to_supplied_counters_and_preserve_rng_sequence() {
        let dungeon = Dungeon::empty();
        let other = Dungeon::empty();
        let no_move = &other.command_state.no_move;
        let no_command = &other.command_state.no_command;
        no_move.store(10, Ordering::Relaxed);
        no_command.store(20, Ordering::Relaxed);
        let pos = IVec2::new(5, 5);
        let mut random = crate::dungeon::DUNGEON.random.lock().unwrap();
        let running = std::sync::atomic::AtomicU8::new(1);
        let has_hit = std::sync::atomic::AtomicU8::new(0);
        let to_death = AtomicU8::new(0);
        let terse = 0;
        for (trap, base) in [(TrapType::Bear, 3), (TrapType::Sleep, 5)] {
            dungeon.with_level_mut(|level| level.map.set(pos, crate::tile::Tile::Trap(trap)));
            dungeon.player.add_flag(MonsterFlags::RUN);
            dungeon.command_state.count.store(8, Ordering::Relaxed);
            random.set_seed(42);
            let expected = unsafe { spread(base, &mut random) };
            let expected_next = random.rnd(10000);
            random.set_seed(42);
            unsafe {
                assert_eq!(be_trapped(pos, &dungeon, &mut random, &running,
                    &dungeon.command_state.count, no_move, no_command, &dungeon.group,
                    &has_hit, &{ dungeon.weap_info.read().unwrap().clone() },
                    &to_death, &terse, &dungeon.player.max_stats,
                    dungeon.see_floor_atomic(), dungeon.jump_atomic(),
                    &dungeon.command_state.firstmove, &dungeon.command_state.door_stop,
                    &dungeon.command_state.runch, &dungeon.lamp_history), trap);
            }
            assert_eq!(random.rnd(10000), expected_next);
            assert_eq!(running.load(Ordering::Relaxed), 0);
            assert_eq!(dungeon.command_state.count.load(Ordering::Relaxed), 0);
            if trap == TrapType::Bear {
                assert_eq!(no_move.load(Ordering::Relaxed), 10 + expected);
                assert_eq!(no_command.load(Ordering::Relaxed), 20);
                assert!(dungeon.player.has_flag(MonsterFlags::RUN));
            } else {
                assert_eq!(no_command.load(Ordering::Relaxed), 20 + expected);
                assert!(!dungeon.player.has_flag(MonsterFlags::RUN));
            }
            assert_eq!(dungeon.command_state.no_move.load(Ordering::Relaxed), 0);
            assert_eq!(dungeon.command_state.no_command.load(Ordering::Relaxed), 0);
        }
    }

    #[test]
    fn attach_detach_pack_preserves_order() {
        let _guard = serial();
        let dungeon = crate::dungeon::Dungeon::empty();
        let owner = dungeon.monster_list.spawn_actor();
        let a = new_object_id(&dungeon.objects);
        let b = new_object_id(&dungeon.objects);

        attach_pack_id(owner, a, &dungeon);
        attach_pack_id(owner, b, &dungeon);
        assert_eq!(monster_pack(owner, &dungeon), vec![b, a]);

        detach_pack_id(owner, b, &dungeon);
        assert_eq!(monster_pack(owner, &dungeon), vec![a]);

        free_pack_id(owner, &dungeon);
        assert!(monster_pack(owner, &dungeon).is_empty());
        assert!(!dungeon.objects.contains(a));
        assert!(dungeon.objects.contains(b));
        let _ = dungeon.monster_list.remove(owner);
    }

    #[test]
    fn destinations_and_packs_are_dungeon_local() {
        let first = Dungeon::empty();
        let second = Dungeon::empty();
        let a = first.monster_list.spawn_actor();
        let b = second.monster_list.spawn_actor();
        let item = new_object_id(&first.objects);

        set_monster_dest_hero(a, &first);
        attach_pack_id(a, item, &first);
        assert!(is_monster_dest_hero(a, &first));
        assert_eq!(monster_dest(b, &second), DestRef::None);
        assert!(monster_pack(b, &second).is_empty());

        set_monster_dest(b, DestRef::RoomGold(2), &second);
        set_monster_pack(b, Vec::new(), &second);
        free_pack_id(a, &first);
        discard_monster(a, &first);
        assert_eq!(monster_dest(b, &second), DestRef::RoomGold(2));
        assert_eq!(monster_pack(b, &second), Vec::<ThingId>::new());
        assert!(first.monster_list.ids().is_empty());
        assert_eq!(second.monster_list.ids(), vec![b]);
    }

    #[test]
    fn running_and_strength_use_supplied_state() {
        let first = Dungeon::empty();
        let second = Dungeon::empty();
        first.player.with_stats_mut(|stats| stats.strength = 10);
        second.player.with_stats_mut(|stats| stats.strength = 19);
        let maximum = std::sync::RwLock::new(Stats::default());
        let running = std::sync::atomic::AtomicU8::new(0);
        let after = std::sync::atomic::AtomicU8::new(1);
        let direction = &first.command_state.runch;
        direction.set(crate::direction::Direction::West);
        unsafe {
            do_run(crate::direction::Direction::North, &running, &after, direction);
            chg_str(30, &first, &maximum);
        }
        assert_eq!(running.load(Ordering::Relaxed), 1);
        assert_eq!(after.load(Ordering::Relaxed), 0);
        assert_eq!(direction.get(), crate::direction::Direction::North);
        assert_eq!(first.player.stats().strength, 31);
        assert_eq!(maximum.read().unwrap().strength, 31);
        assert_eq!(second.player.stats().strength, 19);
        unsafe { chg_str(-50, &first, &maximum); }
        assert_eq!(first.player.stats().strength, 3);
        assert_eq!(maximum.read().unwrap().strength, 31);
    }

    #[test]
    fn strength_update_recovers_poisoned_maximum() {
        let dungeon = Dungeon::empty();
        dungeon.player.with_stats_mut(|stats| stats.strength = 10);
        let maximum = std::sync::RwLock::new(Stats::default());
        let result = std::panic::catch_unwind(|| {
            let mut stats = maximum.write().unwrap();
            stats.strength = 12;
            panic!("poison maximum stats for recovery test");
        });
        assert!(result.is_err());
        assert!(maximum.is_poisoned());

        unsafe { chg_str(5, &dungeon, &maximum); }
        assert_eq!(dungeon.player.stats().strength, 15);
        assert_eq!(maximum.read().unwrap_or_else(|poison| poison.into_inner()).strength, 15);

        unsafe { chg_str(-5, &dungeon, &maximum); }
        assert_eq!(dungeon.player.stats().strength, 10);
        assert_eq!(maximum.read().unwrap_or_else(|poison| poison.into_inner()).strength, 15);
    }

    #[test]
    fn zero_strength_change_does_not_lock_maximum() {
        let dungeon = Dungeon::empty();
        let maximum = std::sync::RwLock::new(Stats::default());
        let _guard = maximum.write().unwrap();
        unsafe { chg_str(0, &dungeon, &maximum); }
    }

    /// Allocating and discarding objects keeps the tracked count balanced.
    #[test]
    fn allocation_count_is_balanced() {
        let _guard = serial();
        let dungeon = crate::dungeon::Dungeon::empty();
        let before = allocated_count(&dungeon.objects);
        let a = new_item_id(&dungeon.objects);
        let b = new_item_id(&dungeon.objects);
        assert_eq!(allocated_count(&dungeon.objects), before + 2);
        let _ = dungeon.objects.remove(a);
        let _ = dungeon.objects.remove(b);
        assert_eq!(allocated_count(&dungeon.objects), before);
    }
}
