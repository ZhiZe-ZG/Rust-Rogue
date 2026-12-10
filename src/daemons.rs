//! All the daemon and fuse callback functions.
//!
//! Ported from `src/c/daemons.c` to Rust.
//!
//! Rogue: Exploring the Dungeons of Doom
//! Copyright (C) 1980-1983, 1985, 1999 Michael Toy, Ken Arnold and Glenn Wichman
//! All rights reserved.
//!
//! See the file LICENSE.TXT for full copyright and licensing information.

use crate::rnd::Random;
use glam::IVec2;
use std::sync::atomic::Ordering;


use crate::daemon::Daemon;
use crate::entity::chase::{cansee, see_monst};
use crate::entity::monsters::{wanderer, MonsterType};
use crate::entity::player::{MonsterFlags, Thing};
use crate::dungeon::{Dungeon, DUNGEON};
use crate::item::rings::{ring_eat, RingType};
use crate::misc::{rnd_thing, spread};

fn choose_str_in(dungeon: &Dungeon, hallucinating: &'static str, normal: &'static str) -> &'static str {
    if dungeon.player.has_flag(MonsterFlags::HALU) { hallucinating } else { normal }
}
use crate::rip::death;

// ─── Constants ───────────────────────────────────────────────────────────────

// d_type flags (BEFORE/AFTER)
const BEFORE: i32 = 1; // spread(1) == 1 always
const AFTER: i32 = 2; // spread(2) == 2 always

const LEFT: usize = 0;
const RIGHT: usize = 1;

// Food constants
const MORETIME: i32 = 150;
const STARVETIME: i32 = 850;

// ─── Extern C globals ────────────────────────────────────────────────────────

use crate::game::globals::{
    terse,
};

// ─── Module-local helpers ─────────────────────────────────────────────────────

/// The `(position, disguise, oldch, flags)` of a monster `id`, if it exists.
#[inline]
fn monster_view(dungeon: &Dungeon, id: crate::game::MonsterId) -> Option<(IVec2, u8, u8, MonsterFlags)> {
    dungeon.monster_list
        .with(id, |t| match t {
            Thing::Monster { data } => {
                Some((data.t_pos, data.t_disguise, data.t_oldch, data.t_flags))
            }
            Thing::Object { .. } => None,
        })
        .flatten()
}

// ─── Daemon / fuse callbacks ──────────────────────────────────────────────────

/// Apply the effects of searching and teleportation rings.
pub unsafe fn ring_effects(random: &mut Random, no_move: &std::sync::atomic::AtomicI32) {
    ring_effects_in(&DUNGEON, &crate::ui::terminal::UI, random, no_move);
}

pub(crate) unsafe fn ring_effects_in(dungeon: &Dungeon, ui: &crate::ui::terminal::UiState, random: &mut Random, no_move: &std::sync::atomic::AtomicI32) {
    let equipment = dungeon.player.equipment();
    for hand in 0..2usize {
        match equipment.ring_type(hand) {
            Some(RingType::Searching) => crate::command_dispatch::search_in(dungeon, ui, random),
            Some(RingType::Teleport) => {
                if random.rnd(50) == 0
                {
                    crate::wizard::teleport_in(dungeon, ui, random, dungeon.see_floor_atomic(), dungeon.jump_atomic(), &dungeon.command_state.firstmove, &dungeon.command_state.door_stop, &dungeon.command_state.runch, &dungeon.lamp_history, no_move);
                }
            }
            _ => {}
        }
    }
}

/// doctor:
/// A healing daemon that restores hit points after rest.
pub unsafe fn doctor(random: &mut Random) {
    doctor_in(&DUNGEON, random);
}

pub(crate) unsafe fn doctor_in(dungeon: &Dungeon, random: &mut Random) {
    let lv = dungeon.player.level();
    let ohp = dungeon.player.stats().hit_points;
    let quiet = dungeon.player.quiet.fetch_add(1, Ordering::Relaxed) + 1;
    if lv < 8 {
        if quiet + (lv << 1) > 20 {
            dungeon.player.with_stats_mut(|stats| stats.hit_points += 1);
        }
    } else if quiet >= 3 {
        dungeon.player.with_stats_mut(|stats| {
            stats.hit_points += random.rnd(lv - 7) + 1
        });
    }
    // A ring of regeneration adds an extra point on each hand it is worn.
    let regenerations = [0usize, 1]
        .into_iter()
        .filter(|&hand| dungeon.player.equipment().ring_type(hand) == Some(RingType::Regeneration))
        .count() as i32;
    if regenerations != 0 {
        dungeon.player.with_stats_mut(|stats| stats.hit_points += regenerations);
    }
    if ohp != dungeon.player.stats().hit_points {
        let max = dungeon.player.stats().max_hit_points;
        if dungeon.player.stats().hit_points > max {
            dungeon.player.with_stats_mut(|stats| stats.hit_points = max);
        }
        dungeon.player.quiet.store(0, Ordering::Relaxed);
    }
}

/// swander:
/// Called when it is time to start rolling for wandering monsters.
pub unsafe fn swander() {
    swander_in(&DUNGEON);
}

pub(crate) unsafe fn swander_in(dungeon: &Dungeon) {
    dungeon.scheduler.start_daemon(Daemon::Rollwand, 0, BEFORE);
}

/// rollwand:
/// Called to roll to see if a wandering monster starts up.
pub unsafe fn rollwand(random: &mut Random) {
    rollwand_in(&DUNGEON, random);
}

pub(crate) unsafe fn rollwand_in(dungeon: &Dungeon, random: &mut Random) {
    let between = dungeon.scheduler.advance_between() + 1;
    if between >= 4 {
        if random.roll(1, 6) == 4
        {
            wanderer(
                random,
                dungeon,
                &dungeon.monster_info,
                dungeon.wizard_mode() != 0,
            );
            dungeon.scheduler.kill_daemon(Daemon::Rollwand);
            dungeon.scheduler.fuse(Daemon::Swander, 0, spread(70, random), BEFORE);
        }
        dungeon.scheduler.set_between(0);
    }
}

/// unconfuse:
/// Release the poor player from his confusion.
pub unsafe fn unconfuse() {
    unconfuse_in(&DUNGEON, &crate::ui::terminal::UI);
}

pub(crate) unsafe fn unconfuse_in(dungeon: &Dungeon, ui: &crate::ui::terminal::UiState) {
    dungeon.player.remove_flag(MonsterFlags::HUH);
    crate::ui::output::msg_str_in(ui, &format!(
        "you feel less {} now",
        choose_str_in(dungeon, "trippy", "confused")
    ));
}

/// unsee:
/// Turn off the ability to see invisible.
pub unsafe fn unsee() {
    unsee_in(&DUNGEON, &crate::ui::terminal::UI);
}

pub(crate) unsafe fn unsee_in(dungeon: &Dungeon, ui: &crate::ui::terminal::UiState) {
    for id in dungeon.monster_list.ids() {
        if let Some((pos, _disguise, oldch, flags)) = monster_view(dungeon, id) {
            if flags.contains(MonsterFlags::INVIS) && see_monst(id, &DUNGEON) != 0 {
                ui.write_glyph_at(IVec2::new(pos.x, pos.y), oldch as char);
            }
        }
    }
    dungeon.player.remove_flag(MonsterFlags::CANSEE);
}

/// sight:
/// He gets his sight back.
pub unsafe fn sight(random: &mut Random) {
    sight_in(&DUNGEON, &crate::ui::terminal::UI, random);
}

pub(crate) unsafe fn sight_in(dungeon: &Dungeon, ui: &crate::ui::terminal::UiState, random: &mut Random) {
    if dungeon.player.has_flag(MonsterFlags::BLIND) {
        dungeon.scheduler.extinguish(Daemon::Sight);
        dungeon.player.remove_flag(MonsterFlags::BLIND);
        let proom = dungeon.player.room();
        if !dungeon.with_level(|level| level.room_gone(proom)) {
            let pos = dungeon.player.pos();
            crate::draw::enter_room_in(dungeon, ui, pos, random);
        }
        crate::ui::output::msg_str_in(ui, choose_str_in(dungeon,
            "far out!  Everything is all cosmic again",
            "the veil of darkness lifts",
        ));
    }
}

/// nohaste:
/// End the hasting.
pub unsafe fn nohaste() {
    nohaste_in(&DUNGEON, &crate::ui::terminal::UI);
}

pub(crate) unsafe fn nohaste_in(dungeon: &Dungeon, ui: &crate::ui::terminal::UiState) {
    dungeon.player.remove_flag(MonsterFlags::HASTE);
    crate::ui::output::msg_str_in(ui, "you feel yourself slowing down");
}

/// stomach:
/// Digest the hero's food.
pub unsafe fn stomach(random: &mut Random, no_command: &std::sync::atomic::AtomicI32) {
    stomach_in(&DUNGEON, &crate::ui::terminal::UI, random, no_command, || {
        death(b's');
        crate::startup::exit_requested()
    });
}

pub(crate) unsafe fn stomach_in(dungeon: &Dungeon, ui: &crate::ui::terminal::UiState, random: &mut Random, no_command: &std::sync::atomic::AtomicI32, on_starvation: impl FnOnce() -> bool) {
    let orig_hungry = dungeon.player.hungry_state.load(Ordering::Relaxed);

    if dungeon.player.food_left.load(Ordering::Relaxed) <= 0 {
        // Post-decrement comparison: check old value, then decrement.
        let old_food = dungeon.player.food_left.fetch_sub(1, Ordering::Relaxed);
        if old_food < -STARVETIME {
            if on_starvation() {
                return;
            }
        }
        // The hero is fainting.
        if no_command.load(Ordering::Relaxed) != 0
            || random.rnd(5) != 0
        {
            return;
        }
        crate::command_dispatch::add_disabled_turns(no_command, random.rnd(8) + 4);
        dungeon.player.hungry_state.store(3, Ordering::Relaxed);
        if terse == 0 {
            crate::ui::output::addmsg_str_in(ui, choose_str_in(dungeon,
                "the munchies overpower your motor capabilities.  ",
                "you feel too weak from lack of food.  ",
            ));
        }
        crate::ui::output::msg_str_in(ui, choose_str_in(dungeon, "You freak out", "You faint"));
    } else {
        let oldfood = dungeon.player.food_left.load(Ordering::Relaxed);
        let consumption = ring_eat(LEFT as i32, random, dungeon)
            + ring_eat(RIGHT as i32, random, dungeon)
            + 1 - dungeon.has_amulet() as i32;
        dungeon.player.food_left.fetch_sub(consumption, Ordering::Relaxed);
        let food_left = dungeon.player.food_left.load(Ordering::Relaxed);

        if food_left < MORETIME && oldfood >= MORETIME {
            dungeon.player.hungry_state.store(2, Ordering::Relaxed);
            crate::ui::output::msg_str_in(ui, choose_str_in(dungeon,
                "the munchies are interfering with your motor capabilites",
                "you are starting to feel weak",
            ));
        } else if food_left < 2 * MORETIME && oldfood >= 2 * MORETIME {
            dungeon.player.hungry_state.store(1, Ordering::Relaxed);
            if terse != 0 {
                crate::ui::output::msg_str_in(ui, choose_str_in(dungeon, "getting the munchies", "getting hungry"));
            } else {
                crate::ui::output::msg_str_in(ui, choose_str_in(dungeon,
                    "you are getting the munchies",
                    "you are starting to get hungry",
                ));
            }
        }
    }

    if dungeon.player.hungry_state.load(Ordering::Relaxed) != orig_hungry {
        dungeon.player.remove_flag(MonsterFlags::RUN);
        dungeon.command_state.running.store(false as u8, Ordering::Relaxed);
        dungeon.command_state.to_death.store(false as u8, Ordering::Relaxed);
        dungeon.command_state.count.store(0, Ordering::Relaxed);
    }
}

/// come_down:
/// Take the hero down off her acid trip.
pub unsafe fn come_down() {
    come_down_in(&DUNGEON, &crate::ui::terminal::UI);
}

pub(crate) unsafe fn come_down_in(dungeon: &Dungeon, ui: &crate::ui::terminal::UiState) {
    if !dungeon.player.has_flag(MonsterFlags::HALU) {
        return;
    }

    dungeon.scheduler.kill_daemon(Daemon::Visuals);
    dungeon.player.remove_flag(MonsterFlags::HALU);

    if dungeon.player.has_flag(MonsterFlags::BLIND) {
        return;
    }

    // Undo the things (objects on the level).
    for id in dungeon.with_level(|level| level.items.clone()) {
        if let Some((pos, otype)) = dungeon.objects.with_object(id, |o| (o.o_pos, o.o_type)) {
            if cansee(pos.y, pos.x, &DUNGEON) != 0 {
                ui.write_glyph_at(
                    IVec2::new(pos.x, pos.y),
                    crate::draw::item_glyph(otype),
                );
            }
        }
    }

    // Undo the monsters.
    let seemonst = dungeon.player.has_flag(MonsterFlags::SEEMONST);
    let cansee_invis = dungeon.player.has_flag(MonsterFlags::CANSEE);
    for id in dungeon.monster_list.ids() {
        if let Some((pos, _disguise, _oldch, flags)) = monster_view(dungeon, id) {
            if cansee(pos.y, pos.x, &DUNGEON) != 0 {
                if !flags.contains(MonsterFlags::INVIS) || cansee_invis {
                    ui.write_glyph_at(pos, crate::draw::monster_glyph_in(dungeon, id));
                }
            } else if seemonst {
                crate::draw::write_reverse_video_cell_glyph_in(ui, pos, crate::draw::monster_type_glyph_in(dungeon, id));
            }
        }
    }
    crate::ui::output::msg_str_in(ui, "Everything looks SO boring now.");
}

/// visuals:
/// Change the displayed characters for the hallucinating player.
pub unsafe fn visuals(random: &mut Random, jump: &std::sync::atomic::AtomicU8) {
    visuals_in(&DUNGEON, &crate::ui::terminal::UI, random, jump);
}

pub(crate) unsafe fn visuals_in(dungeon: &Dungeon, ui: &crate::ui::terminal::UiState, random: &mut Random, jump: &std::sync::atomic::AtomicU8) {
    if dungeon.command_state.after.load(Ordering::Relaxed) == 0 || (dungeon.command_state.running.load(Ordering::Relaxed) != 0 && jump.load(Ordering::Relaxed) != 0) {
        return;
    }

    // Change the things (objects).
    for id in dungeon.with_level(|level| level.items.clone()) {
        if let Some(pos) = dungeon.objects.with_object(id, |o| o.o_pos) {
            if cansee(pos.y, pos.x, &DUNGEON) != 0 {
                ui.write_glyph_at(IVec2::new(pos.x, pos.y), rnd_thing(random) as char);
            }
        }
    }

    // Change the stairs.
    let stairs = dungeon.stairs();
    if !dungeon.seen_stairs() && cansee(stairs.y, stairs.x, &DUNGEON) != 0 {
        ui.write_glyph_at(stairs, rnd_thing(random) as char);
    }

    // Change the monsters.
    let seemonst = dungeon.player.has_flag(MonsterFlags::SEEMONST);
    for id in dungeon.monster_list.ids() {
        if let Some((pos, disguise, _oldch, _flags)) = monster_view(dungeon, id) {
            let typ = dungeon.monster_list
                .with(id, |t| match t {
                    Thing::Monster { data } => data.t_type,
                    Thing::Object { .. } => None,
                })
                .flatten();
            if see_monst(id, &DUNGEON) != 0 {
                if typ == Some(MonsterType::Xeroc) && disguise != b'X' {
                    ui.write_glyph_at(pos, rnd_thing(random) as char);
                } else {
                    ui.write_glyph_at(pos, crate::draw::hallucination_glyph(random));
                }
            } else if seemonst {
                crate::draw::write_reverse_video_cell_glyph_in(ui, pos, crate::draw::hallucination_glyph(random));
            }
        }
    }
}

/// land:
/// Land from a levitation potion.
pub unsafe fn land() {
    land_in(&DUNGEON, &crate::ui::terminal::UI);
}

pub(crate) unsafe fn land_in(dungeon: &Dungeon, ui: &crate::ui::terminal::UiState) {
    dungeon.player.remove_flag(MonsterFlags::LEVIT);
    crate::ui::output::msg_str_in(ui, choose_str_in(dungeon,
        "bummer!  You've hit the ground",
        "you float gently to the ground",
    ));
}

#[cfg(test)]
mod action_disable_tests {
    use super::*;
    use std::sync::atomic::AtomicI32;

    #[test]
    fn stomach_uses_supplied_counter_and_short_circuits_rng_while_disabled() {
        let mut random = DUNGEON.random.lock().unwrap();
        let original_food = DUNGEON.player.food_left.load(Ordering::Relaxed);
        let original_hunger = DUNGEON.player.hungry_state.load(Ordering::Relaxed);
        let original_flags = DUNGEON.player.flags();
        let original_count = DUNGEON.command_state.count.load(Ordering::Relaxed);
        let original_disabled = DUNGEON.command_state.no_command.load(Ordering::Relaxed);
        unsafe {
            let original_running = DUNGEON.command_state.running.load(Ordering::Relaxed);
            let original_to_death = DUNGEON.command_state.to_death.load(Ordering::Relaxed);
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                DUNGEON.command_state.no_command.store(27, Ordering::Relaxed);
                let supplied = AtomicI32::new(3);
                for disabled in [3, -1] {
                    supplied.store(disabled, Ordering::Relaxed);
                    DUNGEON.player.food_left.store(0, Ordering::Relaxed);
                    random.set_seed(42);
                    let expected_next = random.rnd(10000);
                    random.set_seed(42);
                    stomach(&mut random, &supplied);
                    assert_eq!(DUNGEON.player.food_left.load(Ordering::Relaxed), -1);
                    assert_eq!(supplied.load(Ordering::Relaxed), disabled);
                    assert_eq!(random.rnd(10000), expected_next);
                }
                let seed = (0..100).find(|&seed| {
                    random.set_seed(seed);
                    random.rnd(5) == 0
                }).expect("a seed that faints");
                random.set_seed(seed);
                assert_eq!(random.rnd(5), 0);
                let expected = random.rnd(8) + 4;
                let expected_next = random.rnd(10000);
                random.set_seed(seed);
                supplied.store(0, Ordering::Relaxed);
                DUNGEON.player.food_left.store(0, Ordering::Relaxed);
                DUNGEON.player.hungry_state.store(0, Ordering::Relaxed);
                DUNGEON.player.add_flag(MonsterFlags::RUN);
                DUNGEON.command_state.count.store(9, Ordering::Relaxed);
                stomach(&mut random, &supplied);
                assert_eq!(supplied.load(Ordering::Relaxed), expected);
                assert_eq!(random.rnd(10000), expected_next);
                assert_eq!(DUNGEON.player.food_left.load(Ordering::Relaxed), -1);
                assert_eq!(DUNGEON.player.hungry_state.load(Ordering::Relaxed), 3);
                assert!(!DUNGEON.player.has_flag(MonsterFlags::RUN));
                assert_eq!(DUNGEON.command_state.count.load(Ordering::Relaxed), 0);
                assert_eq!(DUNGEON.command_state.no_command.load(Ordering::Relaxed), 27);
            }));
            DUNGEON.player.food_left.store(original_food, Ordering::Relaxed);
            DUNGEON.player.hungry_state.store(original_hunger, Ordering::Relaxed);
            DUNGEON.player.with_monster_mut(|hero| hero.t_flags = original_flags);
            DUNGEON.command_state.count.store(original_count, Ordering::Relaxed);
            DUNGEON.command_state.no_command.store(original_disabled, Ordering::Relaxed);
            DUNGEON.command_state.running.store(original_running, Ordering::Relaxed);
            DUNGEON.command_state.to_death.store(original_to_death, Ordering::Relaxed);
            drop(random);
            if let Err(error) = result {
                std::panic::resume_unwind(error);
            }
        }
    }
}
