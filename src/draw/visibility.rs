//! Game-side updates that determine what the player sees.
use super::{
    cell_glyph_in, flat_at_in, monster_glyph_in, MapView, DOOR, FLOOR, F_PASS, F_PNUM, PASSAGE,
    SPACE, TRAP,
};
use crate::config::GameConfig;
use crate::dungeon::{Dungeon, LampHistory, DUNGEON};
use crate::entity::chase::{roomin, see_monst};
use crate::entity::monsters::wake_monster_in;
use crate::entity::player::{MonsterFlags, Thing};
use crate::rnd::Random;
use glam::IVec2;
use std::sync::atomic::{AtomicU8, Ordering};

pub(crate) fn update_level_visibility(dungeon: &Dungeon, random: &mut Random) -> Option<MapView> {
    let generation = dungeon.with_level(|level| level.generation());
    if dungeon
        .visibility_generation
        .swap(generation, Ordering::Relaxed)
        == generation
    {
        return None;
    }
    let hero = dungeon.player.pos();
    let mut view = MapView::default();
    enter_room_view(dungeon, hero, random, &mut view);
    if dungeon.player.has_flag(MonsterFlags::SEEMONST) {
        crate::item::potions::update_monster_detection(0, random, dungeon, &mut view);
    }
    view.write(hero, b'@');
    Some(view)
}

pub(crate) fn update_visibility(
    dungeon: &Dungeon,
    wakeup: u8,
    random: &mut Random,
    see_floor: &AtomicU8,
    jump: &AtomicU8,
    firstmove: &AtomicU8,
    door_stop: &AtomicU8,
    runch: &crate::command_dispatch::CommandValue<crate::direction::Direction>,
    history: &LampHistory,
) -> MapView {
    let mut view = MapView::default();
    let mut passcount: i32 = 0;
    let mut sumhero: i32 = 0;
    let mut diffhero: i32 = 0;
    let hero = dungeon.player.pos();
    update_lamp_history(
        history,
        hero,
        || dungeon.player.room(),
        |oldpos, oldrp| {
            lamp_erase(
                dungeon,
                &mut view,
                oldpos,
                oldrp,
                see_floor.load(Ordering::Relaxed) != 0,
            )
        },
    );

    let ey = hero.y + 1;
    let ex = hero.x + 1;
    let sx = hero.x - 1;
    let sy = hero.y - 1;
    if door_stop.load(Ordering::Relaxed) != 0
        && firstmove.load(Ordering::Relaxed) == 0
        && dungeon.command_state.running.load(Ordering::Relaxed) != 0
    {
        sumhero = hero.y + hero.x;
        diffhero = hero.y - hero.x;
    }

    let pch = cell_glyph_in(dungeon, hero.y, hero.x);
    let pfl = flat_at_in(dungeon, hero.y, hero.x);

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

            let mut ch = cell_glyph_in(dungeon, y, x) as i32;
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
                    && !dungeon
                        .with_level(|level| level.tile_at(y as usize, hero.x as usize))
                        .is_walkable()
                    && !dungeon
                        .with_level(|level| level.tile_at(hero.y as usize, x as usize))
                        .is_walkable()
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
                    let invis = dungeon
                        .monster_list
                        .with(id, |t| match t {
                            Thing::Monster { data } => data.t_flags.contains(MonsterFlags::INVIS),
                            Thing::Object { .. } => false,
                        })
                        .unwrap_or(false);
                    if dungeon.player.has_flag(MonsterFlags::SEEMONST) && invis {
                        if door_stop.load(Ordering::Relaxed) != 0
                            && firstmove.load(Ordering::Relaxed) == 0
                        {
                            dungeon
                                .command_state
                                .running
                                .store(false as u8, Ordering::Relaxed);
                        }
                        continue;
                    }
                    if wakeup != 0 {
                        wake_monster_in(y, x, random, dungeon, &dungeon.monster_info, |message| {
                            view.message(message)
                        });
                    }
                    if see_monst(id, dungeon) != 0 {
                        if dungeon.player.has_flag(MonsterFlags::HALU) {
                            ch = random.rnd(26) + b'A' as i32;
                        } else {
                            ch = dungeon
                                .monster_list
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

            let player_room = dungeon.player.room();
            if player_room.is_some()
                && dungeon.with_level(|level| level.room_dark(player_room))
                && !dungeon.with_level(|level| level.room_gone(player_room))
                && see_floor.load(Ordering::Relaxed) == 0
                && ch == FLOOR as i32
            {
                ch = b' ' as i32;
            }

            view.observe(IVec2::new(x, y), ch as u8, tp.is_some());

            if door_stop.load(Ordering::Relaxed) != 0
                && firstmove.load(Ordering::Relaxed) == 0
                && dungeon.command_state.running.load(Ordering::Relaxed) != 0
            {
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
                if runch.get() == crate::direction::Direction::NorthEast && (y - x) - diffhero >= 1
                {
                    continue;
                }
                if runch.get() == crate::direction::Direction::SouthEast && (y + x) - sumhero <= -1
                {
                    continue;
                }
                if runch.get() == crate::direction::Direction::SouthWest && (y - x) - diffhero <= -1
                {
                    continue;
                }

                if ch == DOOR as i32 {
                    if x == hero.x || y == hero.y {
                        dungeon
                            .command_state
                            .running
                            .store(false as u8, Ordering::Relaxed);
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
                    dungeon
                        .command_state
                        .running
                        .store(false as u8, Ordering::Relaxed);
                }
            }
        }
    }

    if stop_at_intersection(door_stop, firstmove, passcount) {
        dungeon
            .command_state
            .running
            .store(false as u8, Ordering::Relaxed);
    }
    if dungeon.command_state.running.load(Ordering::Relaxed) == 0
        || jump.load(Ordering::Relaxed) == 0
    {
        view.write(hero, b'@');
    }
    view
}

fn stop_at_intersection(door_stop: &AtomicU8, firstmove: &AtomicU8, passcount: i32) -> bool {
    door_stop.load(Ordering::Relaxed) != 0
        && firstmove.load(Ordering::Relaxed) == 0
        && passcount > 1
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
pub(super) fn update_lamp_history(
    history: &LampHistory,
    hero: IVec2,
    room: impl FnOnce() -> Option<usize>,
    erase: impl FnOnce(IVec2, Option<usize>),
) {
    let (oldpos, oldrp) = history.get();
    if oldpos != hero {
        erase(oldpos, oldrp);
        history.set(hero, room());
    }
}

/// trip_ch:
/// Maybe trip on a hallucination — randomize a visible glyph.
pub fn trip_ch(y: i32, x: i32, ch: i32, random: &mut Random) -> i32 {
    trip_ch_in(&DUNGEON, y, x, ch, random)
}

fn trip_ch_in(dungeon: &Dungeon, y: i32, x: i32, ch: i32, random: &mut Random) -> i32 {
    if dungeon.player.has_flag(MonsterFlags::HALU)
        && dungeon.command_state.after.load(Ordering::Relaxed) != 0
    {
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
pub(super) fn lamp_erase(
    dungeon: &Dungeon,
    view: &mut MapView,
    pos: IVec2,
    rp: Option<usize>,
    floor_visible: bool,
) {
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
            view.erase_floor(IVec2::new(x, y));
        }
    }
}

pub(super) fn enter_room_view(
    dungeon: &Dungeon,
    cp: IVec2,
    random: &mut Random,
    view: &mut MapView,
) {
    let rp = roomin(cp, dungeon);
    if rp.is_none() {
        return;
    }

    dungeon.player.set_room(rp);
    dungeon.wake_room(rp, random, |message| view.message(message));

    if dungeon.with_level(|level| level.room_dark(rp))
        || dungeon.player.has_flag(MonsterFlags::BLIND)
    {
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
        let mut x = x0;
        while x < x_end {
            let tp = dungeon.monster_map.at(y as usize, x as usize);
            let ch = cell_glyph_in(dungeon, y, x);

            match tp {
                None => {
                    view.room_cell(IVec2::new(x, y), ch);
                }
                Some(id) => {
                    dungeon.monster_list.with_mut(id, |t| {
                        if let Thing::Monster { data } = t {
                            data.t_oldch = ch as u8;
                        }
                    });
                    if see_monst(id, dungeon) == 0 {
                        if dungeon.player.has_flag(MonsterFlags::SEEMONST) {
                            view.reverse(IVec2::new(x, y), monster_glyph_in(dungeon, id) as u8);
                        } else {
                            view.write(IVec2::new(x, y), ch);
                        }
                    } else {
                        view.write(IVec2::new(x, y), monster_glyph_in(dungeon, id) as u8);
                    }
                }
            }
            x += 1;
        }
        y += 1;
    }
}

pub(super) fn leave_room_view(
    dungeon: &Dungeon,
    cp: IVec2,
    random: &mut Random,
    view: &mut MapView,
) {
    let rp = dungeon.player.room();
    if rp.is_none() {
        return;
    }

    if dungeon.with_level(|level| level.room_maze(rp)) {
        return;
    }

    let floor = if dungeon.with_level(|level| level.room_gone(rp)) {
        PASSAGE
    } else if !dungeon.with_level(|level| level.room_dark(rp))
        || dungeon.player.has_flag(MonsterFlags::BLIND)
    {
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
            let is_door = dungeon.with_level(|level| level.is_door_at(y as usize, x as usize));
            view.leave_cell(
                IVec2::new(x, y),
                floor,
                is_door,
                dungeon.player.has_flag(MonsterFlags::SEEMONST),
            );
            x += 1;
        }
        y += 1;
    }

    dungeon.wake_room(rp, random, |message| view.message(message));
}
