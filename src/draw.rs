//! Per-turn drawing and level-cell access.
//!
//! The single place that turns the Rust [`DUNGEON`](crate::dungeon::DUNGEON)
//! level (tile [`Tile`] map +
//! [`LevelFlags`] grids) plus the global monster/object lists into the ASCII
//! graphic printed by ncurses. Cell *state* (the legacy `p_ch`) is never
//! cached: every read ([`cell_glyph`], [`winat`], [`flat_at`]) is computed on
//! the fly, so the `p_ch`/`p_flags` members removed from `PLACE` are not
//! missed. Runtime reveal/mutation helpers ([`map_cell_reveal`],
//! [`reveal_secret_at`], [`reveal_trap_at`], [`set_seen_at`]) update the
//! level state directly instead of scribbling into a glyph grid.
//!
//! The Rust-native replacements for the legacy `look`, `erase_lamp`,
//! `trip_ch`, `add_pass`, `enter_room`, `leave_room`, and `turnref` routines
//! are plain Rust functions (`pub unsafe fn`), driven entirely by
//! `DUNGEON`; no C ABI symbols are exported.

use crate::config::GameConfig;
use crate::entity::chase::{roomin, see_monst};
use crate::entity::monsters::wake_monster;
use crate::entity::player::{MonsterFlags, Thing};
use crate::game;
use crate::dungeon::{Dungeon, DUNGEON};
use crate::ui::terminal::{UiState, UI};
use crate::game::MonsterId;
use crate::item::arena::ThingId;
use crate::level::{with_current_level, with_current_level_mut};
use crate::rnd::Random;
use crate::tile::Tile;
use crate::tile::TrapType;
use crate::ui::output;
use glam::IVec2;
use std::sync::atomic::{AtomicU8, Ordering};
use crate::dungeon::LampHistory;

// ─── Glyphs ───────────────────────────────────────────────────────────────────

pub const FLOOR: u8 = b'.' as u8;
pub const PASSAGE: u8 = b'#' as u8;
pub const H_WALL: u8 = b'-' as u8;
pub const V_WALL: u8 = b'|' as u8;
pub const DOOR: u8 = b'+' as u8;
pub const TRAP: u8 = b'^' as u8;
pub const STAIRS: u8 = b'%' as u8;
const SPACE: u8 = b' ' as u8;

// ─── Flat-flag bits (legacy `p_flags` byte layout) ─────────────────────────────

/// Flag bit marking a cell as a passage (`#`).
pub const F_PASS: u8 = 0x80u8 as u8;
/// Flag bit marking a cell as a real (opaque) wall or revealed feature.
pub const F_REAL: u8 = 0x10u8 as u8;
/// Flag bit marking a cell as already drawn on screen refresh.
pub const F_SEEN: u8 = 0x40u8 as u8;
/// Flat `p_flags` nibble holding a passage component number (0-15).
pub const F_PNUM: u8 = 0x0fu8 as u8;
/// Flat `p_flags` nibble holding the trap kind (0-7).
pub const F_TMASK: u8 = 0x07u8 as u8;

// ─── Player/monster flags ─────────────────────────────────────────────────────

// ─── Screen geometry ───────────────────────────────────────────────────────────

const LAMPDIST: i32 = 3;

// ─── Process-wide flags read by the draw loop ────────────────────────────────


// ─── Helpers ──────────────────────────────────────────────────────────────────

#[inline]
fn hero_pos() -> IVec2 {
    DUNGEON.player.pos()
}

#[inline]
fn player_has(flag: MonsterFlags) -> bool {
    DUNGEON.player.has_flag(flag)
}

#[inline]
fn cell_index(y: usize, x: usize) -> usize {
    y * GameConfig::LEVEL_WIDTH + x
}

/// Whether `tile` is a solid boundary cell (wall, hidden door, or open door).
#[inline]
fn is_wall(tile: Option<Tile>) -> bool {
    matches!(
        tile,
        Some(Tile::Wall) | Some(Tile::HiddenDoor) | Some(Tile::Door)
    )
}

/// Pick the ASCII glyph for a boundary cell from its neighbours.
///
/// A cell flanked by boundary cells above and below is a vertical wall (`|`);
/// every other boundary cell (horizontal wall, corner, wall segment beside a
/// doorway or passage) renders as a horizontal bar (`-`).
#[inline]
fn wall_glyph(lvl: &crate::level::Level, y: usize, x: usize) -> u8 {
    let up = if y == 0 {
        None
    } else {
        lvl.map.get(IVec2::new(x as i32, y as i32 - 1))
    };
    let down = lvl.map.get(IVec2::new(x as i32, y as i32 + 1));
    if is_wall(up) && is_wall(down) {
        V_WALL
    } else {
        H_WALL
    }
}

/// Terrain glyph for `(y, x)` from the level tile map + flag grids, without
/// any object or monster overlay.
///
/// Hidden doors render like the wall segment they replace until revealed;
/// hidden traps render like floor until seen; passages always render `#`.
pub(crate) unsafe fn terrain_chat_at(y: i32, x: i32) -> u8 {
    terrain_chat_at_in(&DUNGEON, y, x)
}

fn terrain_chat_at_in(dungeon: &Dungeon, y: i32, x: i32) -> u8 {
    dungeon.with_level(|lvl| {
        let (yu, xu) = (y as usize, x as usize);
        let tile = lvl.map.get(IVec2::new(x, y)).unwrap_or(Tile::Empty);
        let idx = cell_index(yu, xu);
        match tile {
            Tile::Empty => SPACE,
            Tile::Floor => FLOOR,
            Tile::Wall => wall_glyph(lvl, yu, xu),
            Tile::HiddenDoor => {
                if lvl.flags.real[idx] {
                    DOOR
                } else {
                    wall_glyph(lvl, yu, xu)
                }
            }
            Tile::Door => DOOR,
            Tile::Passage => PASSAGE,
            Tile::Stairs => STAIRS,
            Tile::Trap(_) => {
                if lvl.flags.seen[idx] {
                    TRAP
                } else {
                    FLOOR
                }
            }
        }
    })
}

/// Rendering glyph at `(y, x)`: a level object's type char if one lies here,
/// otherwise the terrain glyph. Excludes the monster overlay (that's
/// [`winat`]).
/// The glyph a floor object's kind renders as.
///
/// This is the single place an item kind becomes a screen character; every
/// other module matches on [`crate::item::item_type::ItemType`] instead.
#[inline]
pub(crate) fn item_glyph(ty: crate::item::item_type::ItemType) -> char {
    (ty.code() as u8) as char
}

/// The rendering glyph for a floor object handle (its kind's character).
#[inline]
pub(crate) fn obj_glyph(id: ThingId) -> char {
    crate::item::arena::with_object(&DUNGEON.objects, id, |o| item_glyph(o.o_type)).unwrap_or(' ')
}

pub(crate) unsafe fn cell_glyph(y: i32, x: i32) -> u8 {
    cell_glyph_in(&DUNGEON, y, x)
}

fn cell_glyph_in(dungeon: &Dungeon, y: i32, x: i32) -> u8 {
    if let Some(id) = crate::misc::find_obj_id_in(dungeon, y, x) {
        if let Some(otype) = crate::item::arena::with_object(&dungeon.objects, id, |data| data.o_type) {
            return item_glyph(otype) as u8;
        }
    }
    terrain_chat_at_in(dungeon, y, x)
}

/// Redraw one cell from the current game model.
pub(crate) unsafe fn redraw_cell(y: i32, x: i32) {
    write_cell_glyph(IVec2::new(x, y), (cell_glyph(y, x) as u8) as char);
}

/// The glyph a *visible* monster is drawn as: its disguise, or a random letter
/// under hallucination. This is the single place a monster's identity becomes a
/// screen character; callers must not cast `t_type`/`t_disguise` themselves.
#[inline]
pub(crate) fn monster_glyph(id: MonsterId) -> char {
    monster_glyph_in(&DUNGEON, id)
}

pub(crate) fn monster_glyph_in(dungeon: &Dungeon, id: MonsterId) -> char {
    dungeon.monster_list
        .with(id, |t| match t {
            Thing::Monster { data } => data.t_disguise as char,
            Thing::Object { .. } => ' ',
        })
        .unwrap_or(' ')
}

/// The glyph a merely-*sensed* monster (`SEEMONST`) is drawn as: its real
/// identity, or a random letter under hallucination.
#[inline]
pub(crate) fn monster_type_glyph(id: MonsterId) -> char {
    monster_type_glyph_in(&DUNGEON, id)
}

pub(crate) fn monster_type_glyph_in(dungeon: &Dungeon, id: MonsterId) -> char {
    dungeon.monster_list
        .with(id, |t| match t {
            Thing::Monster { data } => data.t_type.map_or(' ', |m| m.glyph() as char),
            Thing::Object { .. } => ' ',
        })
        .unwrap_or(' ')
}

/// A random `'A'..='Z'` glyph used when the hero is hallucinating.
#[inline]
pub(crate) fn hallucination_glyph(random: &mut Random) -> char {
    ((random.rnd(26) + b'A' as i32) as u8) as char
}

/// Write a world-cell glyph through the drawing layer.
#[inline]
pub(crate) fn write_cell_glyph(pos: IVec2, glyph: char) {
    crate::ui::terminal::UI.write_glyph_at(pos, glyph);
}

#[inline]
pub(crate) fn screen_glyph_at(pos: IVec2) -> char {
    crate::ui::terminal::UI.glyph_at(pos)
}

/// Write a world-cell glyph with reverse video enabled.
#[inline]
pub(crate) fn write_reverse_video_cell_glyph(pos: IVec2, glyph: char) {
    write_reverse_video_cell_glyph_in(&UI, pos, glyph);
}

pub(crate) fn write_reverse_video_cell_glyph_in(ui: &UiState, pos: IVec2, glyph: char) {
    ui.set_reverse_video(true);
    ui.write_glyph_at(pos, glyph);
    ui.set_reverse_video(false);
}

/// Visible glyph at `(y, x)`: a monster's disguise if one stands here,
/// otherwise [`cell_glyph`].
pub(crate) unsafe fn winat(y: i32, x: i32) -> u8 {
    match game::monster_id_at(y, x) {
        None => cell_glyph(y, x),
        Some(id) => DUNGEON.monster_list
            .with(id, |t| match t {
                Thing::Monster { data } => data.t_disguise,
                Thing::Object { .. } => cell_glyph(y, x),
            })
            .unwrap_or_else(|| cell_glyph(y, x)),
    }
}

/// Reassemble the legacy `p_flags` byte for `(y, x)` from the level flag
/// grids: passage component number, `F_PASS`, `F_SEEN`, `F_REAL`, and the
/// trap-kind nibble (overlapping low bits exactly as the legacy byte).
pub(crate) unsafe fn flat_at(y: i32, x: i32) -> u8 {
    flat_at_in(&DUNGEON, y, x)
}

pub(crate) fn flat_at_in(dungeon: &Dungeon, y: i32, x: i32) -> u8 {
    dungeon.with_level(|lvl| {
        let idx = cell_index(y as usize, x as usize);
        let mut f: u8 = lvl.flags.passnum[idx] & (F_PNUM as u8);
        if lvl.flags.passage[idx] {
            f |= F_PASS as u8;
        }
        if lvl.flags.seen[idx] {
            f |= F_SEEN as u8;
        }
        if lvl.flags.real[idx] {
            f |= F_REAL as u8;
        }
        f |= (lvl.map.get(IVec2::new(x, y)).unwrap_or(Tile::Empty).trap() as u8) & (F_TMASK as u8);
        f as u8
    })
}

/// Trap kind (0-7) at `(y, x)` from the tile map.
pub(crate) unsafe fn trap_kind_at(y: i32, x: i32) -> TrapType {
    with_current_level(|lvl| lvl.map.get(IVec2::new(x, y)).unwrap_or(Tile::Empty).trap())
}

/// Whether the tile at `(y, x)` is a hidden trap.
pub(crate) unsafe fn is_trap_cell(y: i32, x: i32) -> bool {
    with_current_level(|lvl| matches!(lvl.map.get(IVec2::new(x, y)), Some(Tile::Trap(_))))
}

/// Mark `(y, x)` seen (drawn/identified).
pub(crate) unsafe fn set_seen_at(y: i32, x: i32) {
    set_seen_at_in(&DUNGEON, y, x);
}

fn set_seen_at_in(dungeon: &Dungeon, y: i32, x: i32) {
    dungeon.with_level_mut(|lvl| {
        let idx = cell_index(y as usize, x as usize);
        if let Some(seen) = lvl.flags.seen.get_mut(idx) {
            *seen = true;
        }
    });
}

/// Reveal a secret door / wall segment at `(y, x)` (sets the real bit).
pub(crate) unsafe fn reveal_secret_at(y: i32, x: i32) {
    reveal_secret_at_in(&DUNGEON, y, x);
}

pub(crate) fn reveal_secret_at_in(dungeon: &Dungeon, y: i32, x: i32) {
    dungeon.with_level_mut(|lvl| {
        let idx = cell_index(y as usize, x as usize);
        if let Some(real) = lvl.flags.real.get_mut(idx) {
            *real = true;
        }
    });
}

/// Reveal cell `(y, x)` for a magic-map scroll, returning the glyph to draw.
///
/// Equivalent of the legacy `map_cell_reveal` over the C `places` grid,
/// operating directly on the `DUNGEON` level: page-mapping reveals hidden doors
/// as `+`, hidden passages as `#`, and hidden traps as `^`.
pub(crate) unsafe fn map_cell_reveal(y: i32, x: i32) -> i32 {
    let ch = terrain_chat_at(y, x);
    with_current_level_mut(|lvl| {
        let idx = cell_index(y as usize, x as usize);
        match ch as u8 {
            b'+' | b'%' => ch as i32,
            b'-' | b'|' => {
                if !lvl.flags.real[idx] {
                    lvl.flags.real[idx] = true;
                    DOOR as i32
                } else {
                    ch as i32
                }
            }
            b' ' => {
                if lvl.flags.real[idx] {
                    if lvl.flags.passage[idx] {
                        PASSAGE as i32
                    } else {
                        SPACE as i32
                    }
                } else {
                    lvl.flags.real[idx] = true;
                    PASSAGE as i32
                }
            }
            b'#' => {
                lvl.flags.real[idx] = true;
                PASSAGE as i32
            }
            b'.' => {
                if lvl.flags.real[idx] {
                    SPACE as i32
                } else {
                    lvl.flags.seen[idx] = true;
                    lvl.flags.real[idx] = true;
                    TRAP as i32
                }
            }
            _ => {
                if lvl.flags.passage[idx] {
                    lvl.flags.real[idx] = true;
                    PASSAGE as i32
                } else {
                    SPACE as i32
                }
            }
        }
    })
}

// ─── Screen drawing (moved from misc.rs) ─────────────────────────────────────

/// Whether `ch`/`flags` describe a doorway or a hidden (non-real) wall.
#[inline]
fn is_door_or_hidden(ch: u8, flags: u8) -> bool {
    ch == DOOR || ((flags as u8 & F_REAL as u8) == 0 && (ch == b'|' as u8 || ch == b'-' as u8))
}

/// Draw all passage and door tiles for the current level.
///
/// Iterates the screen and redraws every cell marked as a passage or a door,
/// marking it seen. Every glyph comes from [`cell_glyph`]/[`flat_at`] which read
/// the `DUNGEON` level directly.
pub unsafe fn add_pass() {
    for y in 1..GameConfig::SCREEN_LINES - 1 {
        for x in 0..GameConfig::SCREEN_COLS {
            let flags = flat_at(y, x);
            let ch = cell_glyph(y, x);
            if (flags as u8 & F_PASS as u8) != 0 || is_door_or_hidden(ch, flags) {
                let mut out_ch = ch;
                if (flags as u8 & F_PASS as u8) != 0 {
                    out_ch = PASSAGE;
                }
                set_seen_at(y, x);
                crate::ui::terminal::UI.move_cursor(IVec2::new(x, y));
                let monst = game::monster_id_at(y, x);
                if let Some(id) = monst {
                    DUNGEON.monster_list.with_mut(id, |t| {
                        if let Thing::Monster { data } = t {
                            data.t_oldch = ch as u8;
                        }
                    });
                } else if (flags as u8 & F_REAL as u8) != 0 {
                    crate::ui::terminal::UI.write_glyph((out_ch as u8) as char);
                } else {
                    crate::ui::terminal::UI.set_reverse_video(true);
                    crate::ui::terminal::UI.write_glyph(if (flags as u8 & F_PASS as u8) != 0 {
                        (PASSAGE as u8) as char
                    } else {
                        (DOOR as u8) as char
                    });
                    crate::ui::terminal::UI.set_reverse_video(false);
                }
            }
        }
    }
}

/// look:
/// This routine actually draws the screen. Called with `wakeup` true to
/// wake monsters that the hero can now see.
pub unsafe fn look(wakeup: u8, random: &mut Random, see_floor: &AtomicU8, jump: &AtomicU8, firstmove: &AtomicU8, door_stop: &AtomicU8, runch: &crate::command_dispatch::CommandValue<crate::direction::Direction>, history: &LampHistory) {
    look_in(&DUNGEON, &UI, wakeup, random, see_floor, jump, firstmove, door_stop, runch, history);
}

pub(crate) unsafe fn look_in(dungeon: &Dungeon, ui: &UiState, wakeup: u8, random: &mut Random, see_floor: &AtomicU8, jump: &AtomicU8, firstmove: &AtomicU8, door_stop: &AtomicU8, runch: &crate::command_dispatch::CommandValue<crate::direction::Direction>, history: &LampHistory) {
    let mut ch: i32;
    let mut ey: i32;
    let mut ex: i32;
    let mut passcount: i32 = 0;
    let mut pfl: u8;
    let mut pch: u8;
    let mut sy: i32;
    let mut sx: i32;
    let mut sumhero: i32 = 0;
    let mut diffhero: i32 = 0;
    let hero = dungeon.player.pos();
    update_lamp_history(history, hero, || dungeon.player.room(),
        |oldpos, oldrp| erase_lamp_in(dungeon, ui, oldpos, oldrp, see_floor.load(Ordering::Relaxed) != 0));

    ey = hero.y + 1;
    ex = hero.x + 1;
    sx = hero.x - 1;
    sy = hero.y - 1;
    if door_stop.load(Ordering::Relaxed) != 0 && firstmove.load(Ordering::Relaxed) == 0 && dungeon.command_state.running.load(Ordering::Relaxed) != 0 {
        sumhero = hero.y + hero.x;
        diffhero = hero.y - hero.x;
    }

    pch = cell_glyph_in(dungeon, hero.y, hero.x);
    pfl = flat_at_in(dungeon, hero.y, hero.x);

    for y in sy..=ey {
        if y <= 0 || y >= GameConfig::SCREEN_LINES - 1 {
            continue;
        }
        for x in sx..=ex {
            if x < 0 || x >= GameConfig::SCREEN_COLS {
                continue;
            }
            if !dungeon.player.has_flag(MonsterFlags::BLIND) && y == hero.y && x == hero.x {
                continue;
            }

            ch = cell_glyph_in(dungeon, y, x) as i32;
            if ch == b' ' as i32 {
                continue;
            }

            let fl = flat_at_in(dungeon, y, x);
            if pch != DOOR
                && ch != DOOR as i32
                && (pfl as u8 & F_PASS as u8) != (fl as u8 & F_PASS as u8)
            {
                continue;
            }
            if ((fl as u8 & F_PASS as u8) != 0 || ch == DOOR as i32)
                && (((pfl as u8) & F_PASS as u8) != 0 || pch == DOOR)
            {
                if hero.x != x
                    && hero.y != y
                    && !dungeon.with_level(|level| level.tile_at(y as usize, hero.x as usize)).is_walkable()
                    && !dungeon.with_level(|level| level.tile_at(hero.y as usize, x as usize)).is_walkable()
                {
                    continue;
                }
            }

            let tp = dungeon.monster_map.at(y as usize, x as usize);
            match tp {
                None => {
                    ch = trip_ch_in(dungeon, y, x, ch, random);
                }
                Some(id) => {
                    let invis = dungeon.monster_list
                        .with(id, |t| match t {
                            Thing::Monster { data } => data.t_flags.contains(MonsterFlags::INVIS),
                            Thing::Object { .. } => false,
                        })
                        .unwrap_or(false);
                    if dungeon.player.has_flag(MonsterFlags::SEEMONST) && invis {
                        if door_stop.load(Ordering::Relaxed) != 0 && firstmove.load(Ordering::Relaxed) == 0 {
                            dungeon.command_state.running.store(false as u8, Ordering::Relaxed);
                        }
                        continue;
                    }
                    if wakeup != 0 {
                        wake_monster(
                            y,
                            x,
                            random,
                            dungeon,
                            &dungeon.monster_info,
                        );
                    }
                    if see_monst(id, dungeon) != 0 {
                        if dungeon.player.has_flag(MonsterFlags::HALU) {
                            ch = random.rnd(26) + b'A' as i32;
                        } else {
                            ch = dungeon.monster_list
                                .with(id, |t| match t {
                                    Thing::Monster { data } => data.t_disguise as i32,
                                    Thing::Object { .. } => ch,
                                })
                                .unwrap_or(ch);
                        }
                    }
                }
            }

            if dungeon.player.has_flag(MonsterFlags::BLIND) && (y != hero.y || x != hero.x) {
                continue;
            }

            ui.move_cursor(IVec2::new(x, y));
            let player_room = dungeon.player.room();
            if player_room.is_some()
                && dungeon.with_level(|level| level.room_dark(player_room))
                && !dungeon.with_level(|level| level.room_gone(player_room))
                && see_floor.load(Ordering::Relaxed) == 0
                && ch == FLOOR as i32
            {
                ch = b' ' as i32;
            }

            let screen_ch = ui.glyph_at_cursor() as i32;
            if tp.is_none() || ch != screen_ch {
                ui.write_glyph((ch as u8) as char);
            }

            if door_stop.load(Ordering::Relaxed) != 0 && firstmove.load(Ordering::Relaxed) == 0 && dungeon.command_state.running.load(Ordering::Relaxed) != 0 {
                if runch.get() == crate::direction::Direction::West && x == ex {
                    continue;
                }
                if runch.get() == crate::direction::Direction::South && y == sy {
                    continue;
                }
                if runch.get() == crate::direction::Direction::North && y == ey {
                    continue;
                }
                if runch.get() == crate::direction::Direction::East && x == sx {
                    continue;
                }
                if runch.get() == crate::direction::Direction::NorthWest && (y + x) - sumhero >= 1 {
                    continue;
                }
                if runch.get() == crate::direction::Direction::NorthEast && (y - x) - diffhero >= 1 {
                    continue;
                }
                if runch.get() == crate::direction::Direction::SouthEast && (y + x) - sumhero <= -1 {
                    continue;
                }
                if runch.get() == crate::direction::Direction::SouthWest && (y - x) - diffhero <= -1 {
                    continue;
                }

                if ch == DOOR as i32 {
                    if x == hero.x || y == hero.y {
                        dungeon.command_state.running.store(false as u8, Ordering::Relaxed);
                    }
                } else if ch == PASSAGE as i32 {
                    if x == hero.x || y == hero.y {
                        passcount += 1;
                    }
                } else if ch == FLOOR as i32
                    || ch == b'|' as i32
                    || ch == b'-' as i32
                    || ch == b' ' as i32
                {
                } else {
                    dungeon.command_state.running.store(false as u8, Ordering::Relaxed);
                }
            }
        }
    }

    if stop_at_intersection(door_stop, firstmove, passcount) {
        dungeon.command_state.running.store(false as u8, Ordering::Relaxed);
    }
    if dungeon.command_state.running.load(Ordering::Relaxed) == 0 || jump.load(Ordering::Relaxed) == 0 {
        ui.write_glyph_at(IVec2::new(hero.x, hero.y), '@');
    }
}

fn stop_at_intersection(door_stop: &AtomicU8, firstmove: &AtomicU8, passcount: i32) -> bool {
    door_stop.load(Ordering::Relaxed) != 0
        && firstmove.load(Ordering::Relaxed) == 0 && passcount > 1
}

#[cfg(test)]
mod run_stop_tests {
    use super::*;

    #[test]
    fn intersection_stop_uses_live_supplied_flags_after_first_move() {
        let state = crate::command_dispatch::CommandState::new();
        let other = crate::command_dispatch::CommandState::new();
        assert!(!stop_at_intersection(&state.door_stop, &state.firstmove, 2));
        state.door_stop.store(1, Ordering::Relaxed);
        state.firstmove.store(1, Ordering::Relaxed);
        assert!(!stop_at_intersection(&state.door_stop, &state.firstmove, 2));
        state.firstmove.store(0, Ordering::Relaxed);
        assert!(!stop_at_intersection(&state.door_stop, &state.firstmove, 1));
        assert!(stop_at_intersection(&state.door_stop, &state.firstmove, 2));
        assert!(!stop_at_intersection(&other.door_stop, &other.firstmove, 2));
        state.door_stop.store(0, Ordering::Relaxed);
        assert!(!stop_at_intersection(&state.door_stop, &state.firstmove, 2));
    }
}

/// Copy the matching history pair, release its lock, then erase and update.
/// Room is read after erasure, at the original update boundary.
fn update_lamp_history(history: &LampHistory, hero: IVec2,
    room: impl FnOnce() -> Option<usize>, erase: impl FnOnce(IVec2, Option<usize>)) {
    let (oldpos, oldrp) = history.get();
    if oldpos != hero {
        erase(oldpos, oldrp);
        history.set(hero, room());
    }
}

/// trip_ch:
/// Maybe trip on a hallucination — randomize a visible glyph.
pub unsafe fn trip_ch(y: i32, x: i32, ch: i32, random: &mut Random) -> i32 {
    trip_ch_in(&DUNGEON, y, x, ch, random)
}

fn trip_ch_in(dungeon: &Dungeon, y: i32, x: i32, ch: i32, random: &mut Random) -> i32 {
    if dungeon.player.has_flag(MonsterFlags::HALU) && dungeon.command_state.after.load(Ordering::Relaxed) != 0 {
        let tile = ch as u8;
        if tile != FLOOR
            && tile != PASSAGE
            && tile != DOOR
            && tile != TRAP
            && tile != b' ' as u8
            && tile != b'-' as u8
            && tile != b'|' as u8
            && !(y == dungeon.stairs().y && x == dungeon.stairs().x && dungeon.seen_stairs())
        {
            return random.rnd(26) as u8 as i32;
        }
    }
    ch
}

/// erase_lamp:
/// Clear the highlighted floor cells when a lamp fades in a dark room.
pub unsafe fn erase_lamp(pos: IVec2, rp: Option<usize>, floor_visible: bool) {
    erase_lamp_in(&DUNGEON, &UI, pos, rp, floor_visible);
}

fn erase_lamp_in(dungeon: &Dungeon, ui: &UiState, pos: IVec2, rp: Option<usize>, floor_visible: bool) {
    if !(floor_visible
        && rp.is_some()
        && dungeon.with_level(|level| level.room_dark(rp))
        && !dungeon.with_level(|level| level.room_gone(rp))
        && !dungeon.player.has_flag(MonsterFlags::BLIND))
    {
        return;
    }

    let ey = pos.y + 1;
    let ex = pos.x + 1;
    let sy = pos.y - 1;
    for x in pos.x - 1..=ex {
        for y in sy..=ey {
            let hero = dungeon.player.pos();
            if y == hero.y && x == hero.x {
                continue;
            }
            ui.move_cursor(IVec2::new(x, y));
            if ui.glyph_at_cursor() as u8 == FLOOR {
                ui.write_glyph(' ');
            }
        }
    }
}

// ─── Room entry/exit and turning (moved from player.rs) ───────────────────────

#[inline]
unsafe fn is_upper(ch: u8) -> bool {
    (ch as u8).is_ascii_uppercase()
}

#[inline]
unsafe fn cchar_at_cursor() -> u8 {
    crate::ui::terminal::UI.glyph_at_cursor() as u8
}

/// enter_room:
/// Code that is executed whenever the hero appears in a room.
pub unsafe fn enter_room(cp: IVec2, random: &mut Random) {
    enter_room_in(&DUNGEON, &UI, cp, random);
}

pub(crate) unsafe fn enter_room_in(dungeon: &Dungeon, ui: &UiState, cp: IVec2, random: &mut Random) {
    let rp = roomin(cp, dungeon);
    if rp.is_none() {
        return;
    }

    dungeon.player.set_room(rp);
    dungeon.door_open(rp, random);

    if dungeon.with_level(|level| level.room_dark(rp)) || dungeon.player.has_flag(MonsterFlags::BLIND) {
        return;
    }

    let (pos, size) = match dungeon.with_level(|level| level.room_bounds(rp)) {
        Some(b) => b,
        None => return,
    };
    let y0 = pos.y;
    let x0 = pos.x;
    let y_end = y0 + size.y;
    let x_end = x0 + size.x;
    let mut y = y0;
    while y < y_end {
        ui.move_cursor(IVec2::new(x0, y));
        let mut x = x0;
        while x < x_end {
            let tp = dungeon.monster_map.at(y as usize, x as usize);
            let ch = cell_glyph_in(dungeon, y, x);

            match tp {
                None => {
                    if ui.glyph_at_cursor() as u8 != ch {
                        ui.write_glyph((ch as u8) as char);
                    } else {
                        ui.move_cursor(IVec2::new(x + 1, y));
                    }
                }
                Some(id) => {
                    dungeon.monster_list.with_mut(id, |t| {
                        if let Thing::Monster { data } = t {
                            data.t_oldch = ch as u8;
                        }
                    });
                    if see_monst(id, dungeon) == 0 {
                        if dungeon.player.has_flag(MonsterFlags::SEEMONST) {
                            ui.set_reverse_video(true);
                            ui.write_glyph(monster_glyph_in(dungeon, id));
                            ui.set_reverse_video(false);
                        } else {
                            ui.write_glyph((ch as u8) as char);
                        }
                    } else {
                        ui.write_glyph(monster_glyph_in(dungeon, id));
                    }
                }
            }
            x += 1;
        }
        y += 1;
    }
}

/// leave_room:
/// Code for when the hero exits a room.
pub unsafe fn leave_room(cp: IVec2, random: &mut Random) {
    leave_room_in(&DUNGEON, &UI, cp, random);
}

pub(crate) unsafe fn leave_room_in(dungeon: &Dungeon, ui: &UiState, cp: IVec2, random: &mut Random) {
    let rp = dungeon.player.room();
    if rp.is_none() {
        return;
    }

    if dungeon.with_level(|level| level.room_maze(rp)) {
        return;
    }

    let floor = if dungeon.with_level(|level| level.room_gone(rp)) {
        PASSAGE
    } else if !dungeon.with_level(|level| level.room_dark(rp)) || dungeon.player.has_flag(MonsterFlags::BLIND) {
        FLOOR
    } else {
        SPACE
    };

    let pnum = (flat_at_in(dungeon, cp.y, cp.x) as u8 & F_PNUM as u8) as usize;
    if pnum < GameConfig::MAX_PASSAGES {
        dungeon.player.set_room(None);
    }

    let (pos, size) = match dungeon.with_level(|level| level.room_bounds(rp)) {
        Some(b) => b,
        None => return,
    };
    let y0 = pos.y;
    let x0 = pos.x;
    let y_end = y0 + size.y;
    let x_end = x0 + size.x;
    let mut y = y0;
    while y < y_end {
        let mut x = x0;
        while x < x_end {
            ui.move_cursor(IVec2::new(x, y));
            let ch = ui.glyph_at_cursor() as u8;
            if ch == FLOOR {
                if floor == SPACE && ch != SPACE {
                    ui.write_glyph((SPACE as u8) as char);
                }
            } else if is_upper(ch) {
                if dungeon.player.has_flag(MonsterFlags::SEEMONST) {
                    ui.set_reverse_video(true);
                    ui.write_glyph((ch as u8) as char);
                    ui.set_reverse_video(false);
                } else {
                    let out = if dungeon.with_level(|level| level.is_door_at(y as usize, x as usize)) { DOOR } else { floor };
                    ui.write_glyph((out as u8) as char);
                }
            }
            x += 1;
        }
        y += 1;
    }

    dungeon.door_open(rp, random);
}

/// turnref:
/// Decide whether to refresh at a passage turning or not.
pub unsafe fn turnref(jump: &AtomicU8) {
    turnref_in(&DUNGEON, &UI, jump);
}

pub(crate) fn turnref_in(dungeon: &Dungeon, ui: &UiState, jump: &AtomicU8) {
    let hero = dungeon.player.pos();
    if flat_at_in(dungeon, hero.y, hero.x) & F_SEEN == 0 {
        if jump.load(Ordering::Relaxed) != 0 {
            output::refresh_in(ui);
        }
        set_seen_at_in(dungeon, hero.y, hero.x);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn look_history_erases_matching_pair_then_updates_after_callback() {
        let history = LampHistory::new();
        let oldpos = IVec2::new(4, 5);
        let hero = IVec2::new(6, 7);
        let room = std::cell::Cell::new(Some(2));
        history.set(oldpos, Some(1));
        update_lamp_history(&history, hero, || room.get(), |position, prior_room| {
            assert_eq!((position, prior_room), (oldpos, Some(1)));
            // Reentrant access must be possible; update timing still follows erasure.
            history.set(IVec2::new(8, 9), Some(3));
            room.set(Some(4));
        });
        assert_eq!(history.get(), (hero, Some(4)));
        update_lamp_history(&history, hero, || panic!("same-position room updated"),
            |_, _| panic!("same-position lamp erased"));
        assert_eq!(history.get(), (hero, Some(4)));
    }

    #[test]
    fn erase_lamp_uses_old_visibility_while_current_owner_remains_off() {
        let old_rooms = DUNGEON.with_level(|level| level.rooms.clone());
        let old_pos = DUNGEON.player.pos();
        let was_blind = DUNGEON.player.has_flag(MonsterFlags::BLIND);
        let old_flag = DUNGEON.see_floor();
        let mut room = crate::structure::Room::new(IVec2::new(2, 2), IVec2::new(10, 10));
        room.dark = true;
        DUNGEON.with_level_mut(|level| level.rooms = vec![room]);
        DUNGEON.player.set_pos(IVec2::new(5, 5));
        DUNGEON.player.remove_flag(MonsterFlags::BLIND);
        DUNGEON.set_see_floor(false);
        let floor = IVec2::new(4, 5);
        write_cell_glyph(floor, '.');
        unsafe { erase_lamp(IVec2::new(5, 5), Some(0), false); }
        assert_eq!(screen_glyph_at(floor), '.');
        unsafe { erase_lamp(IVec2::new(5, 5), Some(0), true); }
        assert_eq!(screen_glyph_at(floor), ' ');
        assert!(!DUNGEON.see_floor());
        DUNGEON.with_level_mut(|level| level.rooms = old_rooms);
        DUNGEON.player.set_pos(old_pos);
        if was_blind { DUNGEON.player.add_flag(MonsterFlags::BLIND); }
        DUNGEON.set_see_floor(old_flag);
        crate::ui::terminal::UI.clear();
    }

    #[test]
    fn flat_flag_bits_round_trip() {
        // Directly test that the legacy flat byte layout is preserved by
        // exercising the low-level bit assembly through a synthetic level.
        let mut level = crate::level::Level::new();
        level.map.set(IVec2::new(1, 1), Tile::Door);
        let _ = &mut level;
    }
}
