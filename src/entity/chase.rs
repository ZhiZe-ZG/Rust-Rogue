//! Port of `src/c/chase.c` — one creature chasing another.
//!
//! Monsters are addressed by [`MonsterId`] and reached through scoped
//! `Dungeon::monster_list` access, never raw pointers. Functions that need several
//! fields snapshot the monster into a small local value, compute with that,
//! and write the result back through the supplied dungeon's monster list.
//! Dependencies are individual parameters, never an aggregate context.
//!
//! # Safety
//! Raw state/table parameters must remain valid and initialized throughout the
//! call, including reentrant helpers. Access must be serialized, with no live
//! references conflicting with writes. Only short-lived table reads are made.
//! `count`, `purse`, and `quiet` are shared atomically; `last_pick` uses a
//! shared `CommandValue` cell. `max_stats` uses a shared lock; no guard is held
//! across gameplay helpers or callbacks.

use crate::config::GameConfig;
use std::sync::atomic::Ordering;
use crate::entity::fight::attack;
use crate::entity::monsters::MonsterType;
use crate::entity::player::{cell_glyph, DestRef, MonsterFlags, Stats, Thing};
use crate::entity::rndmove::rndmove;
use crate::game::globals::{MonsterInfo, ObjInfo};
use crate::dungeon::Dungeon;
use crate::game::MonsterId;
use crate::item::arena::ThingId;
use crate::item::item_type::ItemType;
use crate::item::scrolls::ScrollType;
use crate::item::sticks::fire_bolt;
use crate::misc::sign;
use crate::rnd::Random;
use crate::ui::output::{endmsg, msg_str};
use glam::IVec2;

const DRAGONSHOT: i32 = 5; // one chance in DRAGONSHOT that a dragon will flame

const F_PASS: u8 = 0x80u8 as u8;
const F_PNUM: u8 = 0x0fu8 as u8;

const DOOR: u8 = b'+' as u8;
const FLOOR: u8 = b'.' as u8;
const PASSAGE: u8 = b'#' as u8;
const BOLT_LENGTH: i32 = 6;
const LAMPDIST: i32 = 3;

/// `#ifdef MASTER` helper: replaced by a plain `const` so the preprocessor
/// conditional disappears.  The C build is compiled without `-DMASTER`, so the
/// debug-only `msg`/`abort` paths are disabled here too; flip to `true` to
/// enable the wizard/debug diagnostics.
const MASTER: bool = false;

/// A snapshot of the actor fields `chase.c` reads and writes.
#[derive(Clone)]
struct Mon {
    pos: IVec2,
    turn: bool,
    typ: Option<MonsterType>,
    oldch: u8,
    dest: DestRef,
    flags: MonsterFlags,
    room: Option<usize>,
}

impl Mon {
    /// Read the monster `id` into a snapshot (or `None` when it is gone).
    fn get(id: MonsterId, dungeon: &Dungeon) -> Option<Mon> {
        dungeon.monster_list
            .with(id, |t| match t {
                Thing::Monster { data } => Some(Mon {
                    pos: data.t_pos,
                    turn: data.t_turn,
                    typ: data.t_type,
                    oldch: data.t_oldch,
                    dest: data.t_dest,
                    flags: data.t_flags,
                    room: data.t_room,
                }),
                Thing::Object { .. } => None,
            })
            .flatten()
    }

    /// Whether `flag` is set.
    #[inline]
    fn has(&self, flag: MonsterFlags) -> bool {
        self.flags.contains(flag)
    }

    /// Write the snapshot's mutable fields back onto the monster `id`.
    fn set(&self, id: MonsterId, dungeon: &Dungeon) {
        dungeon.monster_list.with_mut(id, |t| {
            if let Thing::Monster { data } = t {
                data.t_pos = self.pos;
                data.t_turn = self.turn;
                data.t_oldch = self.oldch;
                data.t_dest = self.dest;
                data.t_flags = self.flags;
                data.t_room = self.room;
            }
        });
    }
}

#[inline]
fn hero_pos(dungeon: &Dungeon) -> IVec2 {
    dungeon.player.pos()
}

#[inline]
fn player_has(flag: MonsterFlags, dungeon: &Dungeon) -> bool {
    dungeon.player.has_flag(flag)
}

/// Read a visible monster's disguise from its owning dungeon.
fn monster_glyph(id: MonsterId, dungeon: &Dungeon) -> char {
    dungeon.monster_list.with(id, |thing| match thing {
        Thing::Monster { data } => data.t_disguise as char,
        Thing::Object { .. } => ' ',
    }).unwrap_or(' ')
}

/// Read a sensed monster's real identity from its owning dungeon.
fn monster_type_glyph(id: MonsterId, dungeon: &Dungeon) -> char {
    dungeon.monster_list.with(id, |thing| match thing {
        Thing::Monster { data } => data.t_type.map_or(' ', |kind| kind.glyph() as char),
        Thing::Object { .. } => ' ',
    }).unwrap_or(' ')
}

/// Resolve a stored [`DestRef`] to the live coordinate it names.
///
/// Every handle is looked up in its owning container; an unresolvable handle
/// (freed monster/item, out-of-range room) falls back to the hero's position.
#[inline]
fn resolve_dest(dest: DestRef, dungeon: &Dungeon) -> IVec2 {
    match dest {
        DestRef::None | DestRef::Hero => hero_pos(dungeon),
        DestRef::Monster(id) => dungeon.monster_list
            .with(id, |t| match t {
                Thing::Monster { data, .. } => data.t_pos,
                Thing::Object { .. } => hero_pos(dungeon),
            })
            .unwrap_or_else(|| hero_pos(dungeon)),
        DestRef::Object(id) => dungeon.objects
            .with(id, |t| match t {
                Thing::Object { data, .. } => data.o_pos,
                Thing::Monster { .. } => hero_pos(dungeon),
            })
            .unwrap_or_else(|| hero_pos(dungeon)),
        DestRef::RoomGold(room) => dungeon
            .with_level(|level| level.room_gold_pos(room))
            .unwrap_or_else(|| hero_pos(dungeon)),
    }
}

#[inline]
fn coord_eq(a: IVec2, b: IVec2) -> bool {
    a.x == b.x && a.y == b.y
}

#[inline]
unsafe fn flat_at(y: i32, x: i32, dungeon: &Dungeon) -> u8 {
    dungeon.with_level(|level| {
        let idx = y as usize * GameConfig::LEVEL_WIDTH + x as usize;
        let mut flags = level.flags.passnum[idx] & F_PNUM;
        if level.flags.passage[idx] {
            flags |= F_PASS;
        }
        if level.flags.seen[idx] {
            flags |= crate::draw::F_SEEN;
        }
        if level.flags.real[idx] {
            flags |= crate::draw::F_REAL;
        }
        flags | (level.tile_at(y as usize, x as usize).trap() as u8 & crate::draw::F_TMASK)
    })
}

#[inline]
fn tile_at(y: i32, x: i32, dungeon: &Dungeon) -> crate::tile::Tile {
    dungeon.with_level(|level| level.tile_at(y as usize, x as usize))
}

#[inline]
fn cell_is_walkable(y: i32, x: i32, dungeon: &Dungeon) -> bool {
    dungeon.monster_map.at(y as usize, x as usize).is_none()
        && tile_at(y, x, dungeon).is_walkable()
}

fn item_ids(dungeon: &Dungeon) -> Vec<ThingId> {
    let items = dungeon.with_level(|level| level.items.clone());
    items.into_iter().filter(|&id| dungeon.objects.contains(id)).collect()
}

/// runners:
/// Make all the running monsters move.
///
/// Uses globals: mlist, hero, to_death, has_hit.
pub unsafe fn runners(
    random: &mut Random,
    dungeon: &Dungeon,
    running: &std::sync::atomic::AtomicU8,
    count: &std::sync::atomic::AtomicI32,
    quiet: &std::sync::atomic::AtomicI32,
    to_death: &std::sync::atomic::AtomicU8,
    kamikaze: &std::sync::atomic::AtomicU8,
    has_hit: &std::sync::atomic::AtomicU8,
    max_hit: &std::sync::atomic::AtomicI32,
    no_command: &std::sync::atomic::AtomicI32,
    vf_hit: &std::sync::atomic::AtomicI32,
    purse: &std::sync::atomic::AtomicI32,
    fight_flush: &std::sync::atomic::AtomicU8,
    e_levels: *const [i32; 21],
    monsters: &std::sync::RwLock<[MonsterInfo; 26]>,
    inpack: &std::sync::atomic::AtomicI32,
    last_pick: &crate::command_dispatch::CommandValue<Option<ThingId>>,
    pack_used: &std::sync::Mutex<[u8; 26]>,
    inv_describe: bool,
    arm_info: *const [ObjInfo; 8],
    pot_info: *const [ObjInfo; 14],
    ring_info: *const [ObjInfo; 14],
    scr_info: *const [ObjInfo; 18],
    weap_info: *const [ObjInfo; 10],
    ws_info: *const [ObjInfo; 14],
    see_floor: &std::sync::atomic::AtomicU8,
    max_stats: &std::sync::RwLock<Stats>,
) {
    for id in dungeon.monster_list.ids() {
        let Some(m) = Mon::get(id, dungeon) else {
            continue;
        };
        if !m.has(MonsterFlags::HELD) && m.has(MonsterFlags::RUN) {
            let orig_pos = m.pos;
            let wastarget = m.has(MonsterFlags::TARGET);
            if move_monst(id, random, dungeon, running, count, quiet,
                to_death, kamikaze, has_hit, max_hit, no_command, vf_hit, purse,
                fight_flush, e_levels, monsters, inpack, last_pick, pack_used,
                inv_describe, arm_info, pot_info, ring_info, scr_info, weap_info,
                ws_info, see_floor, max_stats) == -1 {
                continue;
            }
            let m = Mon::get(id, dungeon).unwrap_or(m);
            let hero = hero_pos(dungeon);
            if m.has(MonsterFlags::FLY) && dist(hero.y, hero.x, m.pos.y, m.pos.x) >= 3 {
                move_monst(id, random, dungeon, running, count, quiet,
                    to_death, kamikaze, has_hit, max_hit, no_command, vf_hit, purse,
                    fight_flush, e_levels, monsters, inpack, last_pick, pack_used,
                    inv_describe, arm_info, pot_info, ring_info, scr_info, weap_info,
                    ws_info, see_floor, max_stats);
            }
            let m = Mon::get(id, dungeon).unwrap_or(m);
            if wastarget && !coord_eq(orig_pos, m.pos) {
                dungeon.monster_list.with_mut(id, |t| {
                    if let Thing::Monster { data } = t {
                        data.t_flags.remove(MonsterFlags::TARGET);
                    }
                });
                to_death.store(false as u8, Ordering::Relaxed);
            }
        }
    }
    if has_hit.load(Ordering::Relaxed) != 0 {
        endmsg();
        has_hit.store(false as u8, Ordering::Relaxed);
    }
}

/// move_monst:
/// Execute a single turn of running for a monster
pub unsafe fn move_monst(
    id: MonsterId,
    random: &mut Random,
    dungeon: &Dungeon,
    running: &std::sync::atomic::AtomicU8,
    count: &std::sync::atomic::AtomicI32,
    quiet: &std::sync::atomic::AtomicI32,
    to_death: &std::sync::atomic::AtomicU8,
    kamikaze: &std::sync::atomic::AtomicU8,
    has_hit: &std::sync::atomic::AtomicU8,
    max_hit: &std::sync::atomic::AtomicI32,
    no_command: &std::sync::atomic::AtomicI32,
    vf_hit: &std::sync::atomic::AtomicI32,
    purse: &std::sync::atomic::AtomicI32,
    fight_flush: &std::sync::atomic::AtomicU8,
    e_levels: *const [i32; 21],
    monsters: &std::sync::RwLock<[MonsterInfo; 26]>,
    inpack: &std::sync::atomic::AtomicI32,
    last_pick: &crate::command_dispatch::CommandValue<Option<ThingId>>,
    pack_used: &std::sync::Mutex<[u8; 26]>,
    inv_describe: bool,
    arm_info: *const [ObjInfo; 8],
    pot_info: *const [ObjInfo; 14],
    ring_info: *const [ObjInfo; 14],
    scr_info: *const [ObjInfo; 18],
    weap_info: *const [ObjInfo; 10],
    ws_info: *const [ObjInfo; 14],
    see_floor: &std::sync::atomic::AtomicU8,
    max_stats: &std::sync::RwLock<Stats>,
) -> i32 {
    let Some(m) = Mon::get(id, dungeon) else {
        return 0;
    };
    if !m.has(MonsterFlags::SLOW) || m.turn {
        if do_chase(id, random, dungeon, running, count, quiet,
            to_death, kamikaze, has_hit, max_hit, no_command, vf_hit, purse,
            fight_flush, e_levels, monsters, inpack, last_pick, pack_used,
            inv_describe, arm_info, pot_info, ring_info, scr_info, weap_info,
            ws_info, see_floor, max_stats) == -1 {
            return -1;
        }
    }
    let Some(m) = Mon::get(id, dungeon) else {
        return 0;
    };
    if m.has(MonsterFlags::HASTE) {
        if do_chase(id, random, dungeon, running, count, quiet,
            to_death, kamikaze, has_hit, max_hit, no_command, vf_hit, purse,
            fight_flush, e_levels, monsters, inpack, last_pick, pack_used,
            inv_describe, arm_info, pot_info, ring_info, scr_info, weap_info,
            ws_info, see_floor, max_stats) == -1 {
            return -1;
        }
    }
    dungeon.monster_list.with_mut(id, |t| {
        if let Thing::Monster { data } = t {
            data.t_turn = !data.t_turn;
        }
    });
    0
}

/// relocate:
/// Make the monster's new location be the specified one, updating
/// all the relevant state.
///
/// Uses globals: places (via moat), player, see_monst (function).
pub unsafe fn relocate(
    id: MonsterId,
    new_loc: IVec2,
    random: &mut Random,
    dungeon: &Dungeon,
    see_floor: &std::sync::atomic::AtomicU8,
    monsters: &std::sync::RwLock<[MonsterInfo; 26]>,
) {
    let Some(mut m) = Mon::get(id, dungeon) else {
        return;
    };
    if !coord_eq(new_loc, m.pos) {
        crate::draw::write_cell_glyph(m.pos, m.oldch as char);
        m.room = roomin(new_loc, dungeon);
        set_oldch(id, new_loc, dungeon, see_floor);
        m.oldch = Mon::get(id, dungeon).map(|x| x.oldch).unwrap_or(m.oldch);
        let oroom = m.room;
        dungeon.monster_map.set(m.pos.y as usize, m.pos.x as usize, None);

        if oroom != m.room {
            update_dest(id, random, dungeon, monsters);
            m.dest = Mon::get(id, dungeon).map(|x| x.dest).unwrap_or(m.dest);
        }
        m.pos = new_loc;
        m.set(id, dungeon);
        dungeon.monster_map.set(new_loc.y as usize, new_loc.x as usize, Some(id));
    }
    if see_monst(id, dungeon) != false as u8 {
        crate::draw::write_cell_glyph(new_loc, monster_glyph(id, dungeon));
    } else if player_has(MonsterFlags::SEEMONST, dungeon) {
        crate::draw::write_reverse_video_cell_glyph(new_loc, monster_type_glyph(id, dungeon));
    }
}

/// do_chase:
/// Make one thing chase another.
///
/// Uses globals: hero, proom, passages, places (via flat/chat/moat),
/// delta, running, count, quiet, to_death, kamikaze, lvl_obj.
pub unsafe fn do_chase(
    id: MonsterId,
    random: &mut Random,
    dungeon: &Dungeon,
    running: &std::sync::atomic::AtomicU8,
    count: &std::sync::atomic::AtomicI32,
    quiet: &std::sync::atomic::AtomicI32,
    to_death: &std::sync::atomic::AtomicU8,
    kamikaze: &std::sync::atomic::AtomicU8,
    has_hit: &std::sync::atomic::AtomicU8,
    max_hit: &std::sync::atomic::AtomicI32,
    no_command: &std::sync::atomic::AtomicI32,
    vf_hit: &std::sync::atomic::AtomicI32,
    purse: &std::sync::atomic::AtomicI32,
    fight_flush: &std::sync::atomic::AtomicU8,
    e_levels: *const [i32; 21],
    monsters: &std::sync::RwLock<[MonsterInfo; 26]>,
    inpack: &std::sync::atomic::AtomicI32,
    last_pick: &crate::command_dispatch::CommandValue<Option<ThingId>>,
    pack_used: &std::sync::Mutex<[u8; 26]>,
    inv_describe: bool,
    arm_info: *const [ObjInfo; 8],
    pot_info: *const [ObjInfo; 14],
    ring_info: *const [ObjInfo; 14],
    scr_info: *const [ObjInfo; 18],
    weap_info: *const [ObjInfo; 10],
    ws_info: *const [ObjInfo; 14],
    see_floor: &std::sync::atomic::AtomicU8,
    max_stats: &std::sync::RwLock<Stats>,
) -> i32 {
    let Some(mut m) = Mon::get(id, dungeon) else {
        return 0;
    };
    let mut mindist: i32 = 32767;
    let mut curdist: i32;
    let mut stoprun = false; // true means we are there
    let door: bool;

    let rer = m.room; // Find room of chaser
    if m.has(MonsterFlags::GREED) && dungeon.with_level(|level| level.room_goldval(rer)) == 0 {
        m.dest = DestRef::Hero; // If gold has been taken, run after hero
        m.set(id, dungeon);
    }
    let ree = if m.dest == DestRef::Hero {
        // Find room of chasee
        dungeon.player.room()
    } else {
        roomin(resolve_dest(m.dest, dungeon), dungeon)
    };
    // We don't count doors as inside rooms for this routine
    door = dungeon.with_level(|level| level.is_door_at(m.pos.y as usize, m.pos.x as usize));
    // If the object of our desire is in a different room,
    // and we are not in a corridor, run to the door nearest to
    // our goal.
    let mut loop_rer = rer;
    let mut loop_door = door;
    let loop_ree = ree;
    // The chosen destination for the chaser this turn (C's `static coord this`).
    let mut this = IVec2::ZERO;
    loop {
        if loop_rer != loop_ree {
            let dest = resolve_dest(m.dest, dungeon);
            let exits = dungeon.with_level(|level| level.room_exits(loop_rer));
            for cp in exits.iter() {
                curdist = dist(dest.y, dest.x, cp.y, cp.x);
                if curdist < mindist {
                    this = *cp;
                    mindist = curdist;
                }
            }
            if loop_door {
                let pnum = (flat_at(m.pos.y, m.pos.x, dungeon) & F_PNUM) as usize;
                let passage_exits = dungeon.with_level(|level| level.passage_exits(Some(pnum)));
                for cp in passage_exits.iter() {
                    curdist = dist(dest.y, dest.x, cp.y, cp.x);
                    if curdist < mindist {
                        this = *cp;
                        mindist = curdist;
                    }
                }
                loop_rer = loop_ree;
                loop_door = false;
                continue;
            }
        } else {
            this = resolve_dest(m.dest, dungeon);
            // For dragons check and see if (a) the hero is on a straight
            // line from it, and (b) that it is within shooting distance,
            // but outside of striking range.
            let hero = hero_pos(dungeon);
            if m.typ == Some(MonsterType::Dragon)
                && (m.pos.y == hero.y
                    || m.pos.x == hero.x
                    || (m.pos.y - hero.y).abs() == (m.pos.x - hero.x).abs())
                && dist(m.pos.y, m.pos.x, hero.y, hero.x) <= BOLT_LENGTH * BOLT_LENGTH
                && !m.has(MonsterFlags::CANCELLED)
                && random.rnd(DRAGONSHOT) == 0
            {
                let dy = hero.y - m.pos.y;
                let dx = hero.x - m.pos.x;
                let delta = IVec2::new(sign(dx), sign(dy));
                if has_hit.load(Ordering::Relaxed) != 0 {
                    endmsg();
                }
                fire_bolt(m.pos, delta, "flame", random, dungeon, count, quiet,
                    has_hit, to_death, kamikaze, vf_hit, fight_flush, monsters,
                    weap_info, e_levels);
                running.store(false as u8, Ordering::Relaxed);
                count.store(0, Ordering::Relaxed);
                quiet.store(0, Ordering::Relaxed);
                if to_death.load(Ordering::Relaxed) != 0 && !m.has(MonsterFlags::TARGET) {
                    to_death.store(false as u8, Ordering::Relaxed);
                    kamikaze.store(false as u8, Ordering::Relaxed);
                }
                return 0;
            }
        }
        break;
    }

    // This now contains what we want to run to this time
    // so we run to it.  If we hit it we either want to fight it
    // or stop running.
    let (keep_chasing, ch_ret) = chase(id, this, random, dungeon);
    if keep_chasing == false as u8 {
        if coord_eq(this, hero_pos(dungeon)) {
            return attack(id, random, dungeon, running, count, quiet, to_death,
                kamikaze, has_hit, max_hit, no_command, vf_hit, purse, fight_flush,
                e_levels, monsters, inpack, last_pick, pack_used, inv_describe,
                arm_info, pot_info, ring_info, scr_info, weap_info, ws_info, max_stats);
        } else if coord_eq(this, resolve_dest(m.dest, dungeon)) {
            for obj_id in item_ids(dungeon) {
                if m.dest == DestRef::Object(obj_id) {
                    dungeon.with_level_mut(|level| level.remove_item(obj_id));
                    crate::entity::player::attach_pack_id(id, obj_id, dungeon);
                    // Objects render from the level item list; the floor glyph
                    // under a picked-up object is then the terrain char.
                    update_dest(id, random, dungeon, monsters);
                    m.dest = Mon::get(id, dungeon).map(|x| x.dest).unwrap_or(m.dest);
                    break;
                }
            }
            if m.typ != Some(MonsterType::VenusFlytrap) {
                stoprun = true;
            }
        }
    } else if m.typ == Some(MonsterType::VenusFlytrap) {
        return 0;
    }
    relocate(id, ch_ret, random, dungeon, see_floor, monsters);
    // And stop running if need be
    let m = Mon::get(id, dungeon).unwrap_or(m);
    if stoprun && coord_eq(m.pos, resolve_dest(m.dest, dungeon)) {
        dungeon.monster_list.with_mut(id, |t| {
            if let Thing::Monster { data } = t {
                data.t_flags.remove(MonsterFlags::RUN);
            }
        });
    }
    0
}

/// set_oldch:
/// Set the oldch character for the monster
///
/// Receives live floor visibility separately from the dungeon model.
pub unsafe fn set_oldch(id: MonsterId, cp: IVec2, dungeon: &Dungeon, see_floor: &std::sync::atomic::AtomicU8) {
    let Some(m) = Mon::get(id, dungeon) else {
        return;
    };
    if coord_eq(m.pos, cp) {
        return;
    }

    let sch = m.oldch;
    let mut newch = crate::draw::screen_glyph_at(cp) as u8 & 0x7f;
    if !player_has(MonsterFlags::BLIND, dungeon) {
        if (sch == FLOOR as u8 || newch == FLOOR as u8) && dungeon.with_level(|level| level.room_dark(m.room)) {
            newch = b' ';
        } else if dist(cp.y, cp.x, hero_pos(dungeon).y, hero_pos(dungeon).x) <= LAMPDIST && see_floor.load(Ordering::Relaxed) != 0 {
            newch = cell_glyph(cp.y, cp.x, dungeon);
        }
    }
    dungeon.monster_list.with_mut(id, |t| {
        if let Thing::Monster { data } = t {
            data.t_oldch = newch;
        }
    });
}

/// see_monst:
/// Return true as u8 if the hero can see the monster
///
/// Uses globals: player, hero, proom, places (via chat).
pub unsafe fn see_monst(id: MonsterId, dungeon: &Dungeon) -> u8 {
    let Some(m) = Mon::get(id, dungeon) else {
        return false as u8;
    };
    if player_has(MonsterFlags::BLIND, dungeon) {
        return false as u8;
    }
    if m.has(MonsterFlags::INVIS) && !player_has(MonsterFlags::CANSEE, dungeon) {
        return false as u8;
    }
    let y = m.pos.y;
    let x = m.pos.x;
    if dist(y, x, hero_pos(dungeon).y, hero_pos(dungeon).x) < LAMPDIST {
        if y != hero_pos(dungeon).y
            && x != hero_pos(dungeon).x
            && !tile_at(y, hero_pos(dungeon).x, dungeon).is_walkable()
            && !tile_at(hero_pos(dungeon).y, x, dungeon).is_walkable()
        {
            return false as u8;
        }
        return true as u8;
    }
    if m.room != dungeon.player.room() {
        return false as u8;
    }
    if dungeon.with_level(|level| level.room_dark(m.room)) {
        false as u8
    } else {
        true as u8
    }
}

/// runto:
/// Set a monster running after the hero.
///
/// Uses globals: places (via moat).
pub unsafe fn runto(
    runner: IVec2,
    random: &mut Random,
    dungeon: &Dungeon,
    monsters: &std::sync::RwLock<[MonsterInfo; 26]>,
) {
    // If we couldn't find him, something is funny.
    // (C guarded this with `#ifdef MASTER`; always report in the Rust port.)
    let Some(id) = dungeon.monster_map.at(runner.y as usize, runner.x as usize) else {
        if MASTER {
            msg_str(&format!(
                "couldn't find monster in runto at ({},{})",
                runner.y, runner.x
            ));
        }
        return;
    };
    // Start the beastie running
    dungeon.monster_list.with_mut(id, |t| {
        if let Thing::Monster { data } = t {
            data.t_flags.insert(MonsterFlags::RUN);
            data.t_flags.remove(MonsterFlags::HELD);
        }
    });
    update_dest(id, random, dungeon, monsters);
}

/// chase:
/// Find the spot for the chaser(er) to move closer to the
/// chasee(ee).  Returns `(keep_chasing, new_position)` where the first value is
/// true if we want to keep on chasing later and false if we reach the goal, and
/// the second is the coordinate the chaser should relocate to (C's `ch_ret`).
///
/// Uses globals: hero, lvl_obj, places (via moat/chat/winat).
pub unsafe fn chase(id: MonsterId, ee: IVec2, random: &mut Random, dungeon: &Dungeon) -> (u8, IVec2) {
    let Some(m) = Mon::get(id, dungeon) else {
        return (false as u8, IVec2::ZERO);
    };
    let mut curdist: i32;
    let mut thisdist: i32;
    let mut er = m.pos;
    let mut plcnt = 1;
    // The new coordinate for the chaser (C's `static coord ch_ret`).
    let mut ch_ret = IVec2::ZERO;
    // The trial position being tested (C's `static coord tryp`).
    let mut tryp = IVec2::ZERO;

    // If the thing is confused, let it move randomly. Invisible
    // Stalkers are slightly confused all of the time, and bats are
    // quite confused all the time.
    if (m.has(MonsterFlags::HUH)
        && random.rnd(5) != 0)
        || (m.typ == Some(MonsterType::Phantom)
            && random.rnd(5) == 0)
        || (m.typ == Some(MonsterType::Bat)
            && random.rnd(2) == 0)
    {
        // get a valid random move
        ch_ret = rndmove(m.pos, random, dungeon);
        curdist = dist_cp(ch_ret, ee);
        // Small chance that it will become un-confused
        if random.rnd(20) == 0
        {
            dungeon.monster_list.with_mut(id, |t| {
                if let Thing::Monster { data } = t {
                    data.t_flags.remove(MonsterFlags::HUH);
                }
            });
        }
    }
    // Otherwise, find the empty spot next to the chaser that is
    // closest to the chasee.
    else {
        // This will eventually hold where we move to get closer.
        // If we can't find an empty spot, we stay where we are.
        curdist = dist_cp(er, ee);
        ch_ret = er;

        let mut ey = er.y + 1;
        if ey >= GameConfig::SCREEN_LINES - 1 {
            ey = GameConfig::SCREEN_LINES - 2;
        }
        let mut ex = er.x + 1;
        if ex >= GameConfig::SCREEN_COLS {
            ex = GameConfig::SCREEN_COLS - 1;
        }

        let mut x = er.x - 1;
        while x <= ex {
            if x >= 0 {
                tryp.x = x;
                let mut y = er.y - 1;
                while y <= ey {
                    tryp.y = y;
                    if diag_ok(er, tryp, dungeon) == false as u8 {
                        y += 1;
                        continue;
                    }
                    if cell_is_walkable(y, x, dungeon) {
                        // If it is a scroll, it might be a scare monster scroll
                        // so we need to look it up to see what type it is.
                        let mut found_scare = false;
                        for obj_id in item_ids(dungeon) {
                            let at_pos = crate::item::arena::with_object(&dungeon.objects, obj_id, |data| {
                                if data.o_pos.y == y && data.o_pos.x == x {
                                    Some(data.o_type)
                                } else {
                                    None
                                }
                            })
                            .flatten();
                            if let Some(otype) = at_pos {
                                found_scare = matches!(otype, ItemType::Scroll(ScrollType::Scare));
                                break;
                            }
                        }
                        if found_scare {
                            y += 1;
                            continue;
                        }
                        // It can also be a Xeroc, which we shouldn't step on.
                        let xeroc = dungeon.monster_map.at(y as usize, x as usize).is_some_and(|mid| {
                            dungeon.monster_list
                                .with(mid, |t| match t {
                                    Thing::Monster { data } => {
                                        data.t_type == Some(MonsterType::Xeroc)
                                    }
                                    Thing::Object { .. } => false,
                                })
                                .unwrap_or(false)
                        });
                        if xeroc {
                            y += 1;
                            continue;
                        }
                        // If we didn't find any scrolls at this place or it
                        // wasn't a scare scroll, then this place counts.
                        thisdist = dist(y, x, ee.y, ee.x);
                        if thisdist < curdist {
                            plcnt = 1;
                            ch_ret = tryp;
                            curdist = thisdist;
                        } else if thisdist == curdist
                            && random.rnd(plcnt + 1) == 0
                        {
                            // C's rnd(++plcnt) bumps plcnt then draws in [0, plcnt).
                            plcnt += 1;
                            ch_ret = tryp;
                            curdist = thisdist;
                        }
                    }
                    y += 1;
                }
            }
            x += 1;
        }
    }
    if curdist != 0 && !coord_eq(ch_ret, hero_pos(dungeon)) {
        (true as u8, ch_ret)
    } else {
        (false as u8, ch_ret)
    }
}

/// roomin:
/// Find what room some coordinates are in. Passages outside rooms return
/// `None` without reporting an invalid location.
///
/// Uses globals: places (via flat), passages, rooms, msg.
pub unsafe fn roomin(cp: IVec2, dungeon: &Dungeon) -> Option<usize> {
    let (room, is_passage) = dungeon.with_level(|level| {
        (
            level.room_at(cp.y, cp.x),
            level.tile_at(cp.y as usize, cp.x as usize) == crate::tile::Tile::Passage,
        )
    });
    if room.is_some() || is_passage {
        return room;
    }

    msg_str(&format!("in some bizarre place ({}, {})", cp.y, cp.x));
    if MASTER {
        std::process::abort();
    }
    None
}

/// diag_ok:
/// Check to see if the move is legal if it is diagonal
///
/// Uses globals: places (via chat).
pub unsafe fn diag_ok(sp: IVec2, ep: IVec2, dungeon: &Dungeon) -> u8 {
    if ep.x < 0
        || ep.x >= GameConfig::SCREEN_COLS
        || ep.y <= 0
        || ep.y >= GameConfig::SCREEN_LINES - 1
    {
        return false as u8;
    }
    if ep.x == sp.x || ep.y == sp.y {
        return true as u8;
    }
    if tile_at(ep.y, sp.x, dungeon).is_walkable()
        && tile_at(sp.y, ep.x, dungeon).is_walkable()
    {
        true as u8
    } else {
        false as u8
    }
}

/// cansee:
/// Returns true if the hero can see a certain coordinate.
///
/// Uses globals: player, hero, proom, places (via flat/chat).
pub unsafe fn cansee(y: i32, x: i32, dungeon: &Dungeon) -> u8 {
    if player_has(MonsterFlags::BLIND, dungeon) {
        return false as u8;
    }
    if dist(y, x, hero_pos(dungeon).y, hero_pos(dungeon).x) < LAMPDIST {
        if (flat_at(y, x, dungeon) & F_PASS) != 0 {
            if y != hero_pos(dungeon).y
                && x != hero_pos(dungeon).x
                && !tile_at(y, hero_pos(dungeon).x, dungeon).is_walkable()
                && !tile_at(hero_pos(dungeon).y, x, dungeon).is_walkable()
            {
                return false as u8;
            }
        }
        return true as u8;
    }
    // We can only see if the hero in the same room as
    // the coordinate and the room is lit or if it is close.
    let tp = IVec2 { x, y };
    let rer = roomin(tp, dungeon);
    if rer == dungeon.player.room() && !dungeon.with_level(|level| level.room_dark(rer)) {
        true as u8
    } else {
        false as u8
    }
}

/// update_dest:
/// Set the proper destination for the monster.
///
/// Chases the hero (recorded symbolically, never as a raw pointer) when the
/// monster carries nothing, is in the hero's room, or can see the hero;
/// otherwise it may target a nearby floor object it wants to pick up.
///
/// Uses globals: monsters, hero, proom, lvl_obj, mlist.
pub unsafe fn update_dest(
    id: MonsterId,
    random: &mut Random,
    dungeon: &Dungeon,
    monsters: &std::sync::RwLock<[MonsterInfo; 26]>,
) {
    let Some(m) = Mon::get(id, dungeon) else {
        return;
    };
    let prob = monsters.read().unwrap()[m.typ.map_or(0, |k| k.index())].m_carry;
    if prob <= 0 || m.room == dungeon.player.room() || see_monst(id, dungeon) != false as u8 {
        crate::entity::player::set_monster_dest(id, DestRef::Hero, dungeon);
        return;
    }
    for obj_id in item_ids(dungeon) {
        let info = crate::item::arena::with_object(&dungeon.objects, obj_id, |data| (data.o_type, data.o_pos));
        let Some((otype, opos)) = info else {
            continue;
        };
        if matches!(otype, ItemType::Scroll(ScrollType::Scare)) {
            continue;
        }
        if roomin(opos, dungeon) == m.room
            && random.rnd(100) < prob
        {
            let obj_dest = DestRef::Object(obj_id);
            let mut taken = false;
            for mid in dungeon.monster_list.ids() {
                if crate::entity::player::monster_dest(mid, dungeon) == obj_dest {
                    taken = true;
                    break;
                }
            }
            if !taken {
                crate::entity::player::set_monster_dest(id, obj_dest, dungeon);
                return;
            }
        }
    }
    crate::entity::player::set_monster_dest(id, DestRef::Hero, dungeon);
}

/// dist:
/// Calculate the "distance" between to points.  Actually,
/// this calculates d^2, not d, but that's good enough for
/// our purposes, since it's only used comparitively.
pub unsafe fn dist(y1: i32, x1: i32, y2: i32, x2: i32) -> i32 {
    (x2 - x1) * (x2 - x1) + (y2 - y1) * (y2 - y1)
}

/// dist_cp:
/// Call dist() with appropriate arguments for coord pointers
pub unsafe fn dist_cp(c1: IVec2, c2: IVec2) -> i32 {
    dist(c1.y, c1.x, c2.y, c2.x)
}

#[cfg(test)]
mod tests {
    #[test]
    fn monster_rendering_observes_live_supplied_floor_visibility() {
        use super::*;
        let dungeon = Dungeon::empty();
        let flag = std::sync::atomic::AtomicU8::new(0);
        let position = IVec2::new(5, 5);
        dungeon.player.set_pos(position);
        dungeon.with_level_mut(|level| level.map.set(position, crate::tile::Tile::Door));
        let id = dungeon.monster_list.spawn_actor();
        crate::draw::write_cell_glyph(position, ' ');
        unsafe { set_oldch(id, position, &dungeon, &flag); }
        assert_eq!(Mon::get(id, &dungeon).unwrap().oldch, b' ');
        let callback = || flag.store(1, Ordering::Relaxed);
        callback();
        unsafe { set_oldch(id, position, &dungeon, &flag); }
        assert_eq!(Mon::get(id, &dungeon).unwrap().oldch, b'+');
        // Changing the actual dungeon flag must not replace the supplied dependency.
        dungeon.set_see_floor(true);
        flag.store(0, Ordering::Relaxed);
        unsafe { set_oldch(id, position, &dungeon, &flag); }
        assert_eq!(Mon::get(id, &dungeon).unwrap().oldch, b' ');
        crate::ui::terminal::UI.clear();
    }
    use super::*;

    #[test]
    fn monster_glyphs_use_the_supplied_dungeon() {
        let first = Dungeon::empty();
        let second = Dungeon::empty();
        let id = first.monster_list.spawn_actor();
        let other_id = second.monster_list.spawn_actor();
        assert_eq!(id, other_id);
        first.monster_list.with_mut(id, |thing| {
            if let Thing::Monster { data } = thing {
                data.t_type = Some(MonsterType::Xeroc);
                data.t_disguise = b'?';
            }
        });
        second.monster_list.with_mut(other_id, |thing| {
            if let Thing::Monster { data } = thing {
                data.t_type = Some(MonsterType::Dragon);
                data.t_disguise = b'D';
            }
        });
        assert_eq!(monster_glyph(id, &first), '?');
        assert_eq!(monster_type_glyph(id, &first), 'X');
        assert_eq!(monster_glyph(id, &second), 'D');
        assert_eq!(monster_type_glyph(id, &second), 'D');
        first.monster_list.remove(id);
        assert_eq!(monster_glyph(id, &first), ' ');
        assert_eq!(monster_type_glyph(id, &first), ' ');
    }

    #[test]
    fn snapshots_read_and_write_only_the_supplied_dungeon() {
        let dungeon = Dungeon::empty();
        let other = Dungeon::empty();
        let id = dungeon.monster_list.spawn_actor();
        let other_id = other.monster_list.spawn_actor();
        assert_eq!(id, other_id);

        let mut snapshot = Mon::get(id, &dungeon).unwrap();
        snapshot.pos = IVec2::new(8, 6);
        snapshot.turn = !snapshot.turn;
        snapshot.oldch = b'#';
        snapshot.dest = DestRef::Hero;
        snapshot.flags.insert(MonsterFlags::RUN);
        snapshot.room = Some(2);
        snapshot.set(id, &dungeon);

        let saved = Mon::get(id, &dungeon).unwrap();
        assert_eq!(saved.pos, snapshot.pos);
        assert_eq!(saved.turn, snapshot.turn);
        assert_eq!(saved.oldch, snapshot.oldch);
        assert_eq!(saved.dest, snapshot.dest);
        assert!(saved.has(MonsterFlags::RUN));
        assert_eq!(saved.room, snapshot.room);
        assert_ne!(Mon::get(other_id, &other).unwrap().pos, snapshot.pos);
        dungeon.monster_list.remove(id);
        assert!(Mon::get(id, &dungeon).is_none());
        assert!(Mon::get(other_id, &other).is_some());
    }

    #[test]
    fn destinations_use_supplied_owners_and_live_room_gold() {
        let dungeon = Dungeon::empty();
        let other = Dungeon::empty();
        dungeon.player.set_pos(IVec2::new(3, 4));
        other.player.set_pos(IVec2::new(30, 14));
        let id = dungeon.monster_list.spawn_actor();
        let mut snapshot = Mon::get(id, &dungeon).unwrap();
        snapshot.pos = IVec2::new(9, 7);
        snapshot.set(id, &dungeon);
        let obj = dungeon.objects.new_item_id();
        dungeon.objects.with_object_mut(obj, |o| o.o_pos = IVec2::new(12, 8));
        dungeon.with_level_mut(|level| level.rooms[1].gold = IVec2::new(15, 9));
        other.with_level_mut(|level| level.rooms[1].gold = IVec2::new(21, 12));

        assert_eq!(resolve_dest(DestRef::Hero, &dungeon), dungeon.player.pos());
        assert_eq!(resolve_dest(DestRef::Hero, &other), other.player.pos());
        assert_eq!(resolve_dest(DestRef::Monster(id), &dungeon), snapshot.pos);
        assert_eq!(resolve_dest(DestRef::Object(obj), &dungeon), IVec2::new(12, 8));
        assert_eq!(resolve_dest(DestRef::RoomGold(1), &dungeon), IVec2::new(15, 9));
        assert_eq!(resolve_dest(DestRef::RoomGold(1), &other), IVec2::new(21, 12));
        dungeon.with_level_mut(|level| level.rooms[1].gold = IVec2::new(16, 10));
        assert_eq!(resolve_dest(DestRef::RoomGold(1), &dungeon), IVec2::new(16, 10));
        assert_eq!(resolve_dest(DestRef::RoomGold(GameConfig::MAX_ROOMS), &dungeon), dungeon.player.pos());
        dungeon.monster_list.remove(id);
        dungeon.objects.remove(obj);
        assert_eq!(resolve_dest(DestRef::Monster(id), &dungeon), dungeon.player.pos());
        assert_eq!(resolve_dest(DestRef::Object(obj), &dungeon), dungeon.player.pos());
    }

    #[test]
    fn movement_and_visibility_read_supplied_level_and_player() {
        let dungeon = Dungeon::empty();
        let other = Dungeon::empty();
        let start = IVec2::new(4, 4);
        let end = IVec2::new(5, 5);
        dungeon.with_level_mut(|level| {
            level.map.set(IVec2::new(4, 5), crate::tile::Tile::Floor);
            level.map.set(IVec2::new(5, 4), crate::tile::Tile::Floor);
            level.map.set(end, crate::tile::Tile::Floor);
        });
        other.with_level_mut(|level| {
            level.map.set(IVec2::new(4, 5), crate::tile::Tile::Wall);
        });
        dungeon.player.set_pos(start);
        dungeon.player.remove_flag(MonsterFlags::BLIND);
        other.player.set_pos(start);
        other.player.add_flag(MonsterFlags::BLIND);

        unsafe {
            assert_eq!(diag_ok(start, end, &dungeon), 1);
            assert_eq!(diag_ok(start, end, &other), 0);
            assert_eq!(cansee(start.y, start.x, &dungeon), 1);
            assert_eq!(cansee(start.y, start.x, &other), 0);
        }
        assert!(cell_is_walkable(end.y, end.x, &dungeon));
        let id = dungeon.monster_list.spawn_actor();
        dungeon.monster_map.set(end.y as usize, end.x as usize, Some(id));
        assert!(!cell_is_walkable(end.y, end.x, &dungeon));
    }

    #[test]
    fn floor_items_and_flat_flags_use_supplied_dungeon() {
        let dungeon = Dungeon::empty();
        let other = Dungeon::empty();
        let obj = dungeon.objects.new_item_id();
        let cp = IVec2::new(7, 6);
        dungeon.with_level_mut(|level| {
            level.items.push(obj);
            let idx = cp.y as usize * GameConfig::LEVEL_WIDTH + cp.x as usize;
            level.flags.passnum[idx] = 3;
            level.flags.passage[idx] = true;
            level.flags.real[idx] = true;
            level.flags.seen[idx] = true;
        });
        assert_eq!(item_ids(&dungeon), vec![obj]);
        assert!(item_ids(&other).is_empty());
        unsafe {
            assert_eq!(flat_at(cp.y, cp.x, &dungeon), 3 | F_PASS | crate::draw::F_REAL | crate::draw::F_SEEN);
        }
        dungeon.objects.remove(obj);
        assert!(item_ids(&dungeon).is_empty());
    }
}
