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

use crate::ui::output::{addmsg_str, msg_str};

use crate::daemon::{extinguish, fuse, kill_daemon, start_daemon, Daemon};
use crate::draw::enter_room;
use crate::entity::chase::{cansee, see_monst};
use crate::entity::monsters::{wanderer, MonsterType};
use crate::entity::player::{MonsterFlags, Thing};
use crate::dungeon::DUNGEON;
use crate::item::rings::{ring_eat, RingType};
use crate::misc::{choose_str, rnd_thing, spread};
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
fn monster_view(id: crate::game::MonsterId) -> Option<(IVec2, u8, u8, MonsterFlags)> {
    DUNGEON.monster_list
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
    let equipment = DUNGEON.player.equipment();
    for hand in 0..2usize {
        match equipment.ring_type(hand) {
            Some(RingType::Searching) => crate::command_dispatch::search(random),
            Some(RingType::Teleport) => {
                if random.rnd(50) == 0
                {
                    crate::wizard::teleport(random, DUNGEON.see_floor_atomic(), DUNGEON.jump_atomic(), &DUNGEON.command_state.firstmove, &DUNGEON.command_state.door_stop, &DUNGEON.command_state.runch, &DUNGEON.lamp_history, no_move);
                }
            }
            _ => {}
        }
    }
}

/// doctor:
/// A healing daemon that restores hit points after rest.
pub unsafe fn doctor(random: &mut Random) {
    let lv = DUNGEON.player.level();
    let ohp = DUNGEON.player.stats().hit_points;
    let quiet = DUNGEON.player.quiet.fetch_add(1, Ordering::Relaxed) + 1;
    if lv < 8 {
        if quiet + (lv << 1) > 20 {
            DUNGEON.player.with_stats_mut(|stats| stats.hit_points += 1);
        }
    } else if quiet >= 3 {
        DUNGEON.player.with_stats_mut(|stats| {
            stats.hit_points += random.rnd(lv - 7) + 1
        });
    }
    // A ring of regeneration adds an extra point on each hand it is worn.
    let regenerations = [0usize, 1]
        .into_iter()
        .filter(|&hand| DUNGEON.player.equipment().ring_type(hand) == Some(RingType::Regeneration))
        .count() as i32;
    if regenerations != 0 {
        DUNGEON.player.with_stats_mut(|stats| stats.hit_points += regenerations);
    }
    if ohp != DUNGEON.player.stats().hit_points {
        let max = DUNGEON.player.stats().max_hit_points;
        if DUNGEON.player.stats().hit_points > max {
            DUNGEON.player.with_stats_mut(|stats| stats.hit_points = max);
        }
        DUNGEON.player.quiet.store(0, Ordering::Relaxed);
    }
}

/// swander:
/// Called when it is time to start rolling for wandering monsters.
pub unsafe fn swander() {
    start_daemon(Daemon::Rollwand, 0, BEFORE);
}

/// rollwand:
/// Called to roll to see if a wandering monster starts up.
pub unsafe fn rollwand(random: &mut Random) {
    let between = DUNGEON.scheduler.advance_between() + 1;
    if between >= 4 {
        if random.roll(1, 6) == 4
        {
            wanderer(
                random,
                &DUNGEON,
                &DUNGEON.monster_info,
                crate::wizard::is_wizard(),
            );
            kill_daemon(Daemon::Rollwand);
            fuse(Daemon::Swander, 0, spread(70, random), BEFORE);
        }
        DUNGEON.scheduler.set_between(0);
    }
}

/// unconfuse:
/// Release the poor player from his confusion.
pub unsafe fn unconfuse() {
    DUNGEON.player.remove_flag(MonsterFlags::HUH);
    msg_str(&format!(
        "you feel less {} now",
        choose_str("trippy", "confused")
    ));
}

/// unsee:
/// Turn off the ability to see invisible.
pub unsafe fn unsee() {
    for id in DUNGEON.monster_list.ids() {
        if let Some((pos, _disguise, oldch, flags)) = monster_view(id) {
            if flags.contains(MonsterFlags::INVIS) && see_monst(id, &DUNGEON) != 0 {
                crate::draw::write_cell_glyph(IVec2::new(pos.x, pos.y), oldch as char);
            }
        }
    }
    DUNGEON.player.remove_flag(MonsterFlags::CANSEE);
}

/// sight:
/// He gets his sight back.
pub unsafe fn sight(random: &mut Random) {
    if DUNGEON.player.has_flag(MonsterFlags::BLIND) {
        extinguish(Daemon::Sight);
        DUNGEON.player.remove_flag(MonsterFlags::BLIND);
        let proom = DUNGEON.player.room();
        if !crate::game::room_gone(proom) {
            let pos = DUNGEON.player.pos();
            enter_room(pos, random);
        }
        msg_str(choose_str(
            "far out!  Everything is all cosmic again",
            "the veil of darkness lifts",
        ));
    }
}

/// nohaste:
/// End the hasting.
pub unsafe fn nohaste() {
    DUNGEON.player.remove_flag(MonsterFlags::HASTE);
    msg_str("you feel yourself slowing down");
}

/// stomach:
/// Digest the hero's food.
pub unsafe fn stomach(random: &mut Random, no_command: &std::sync::atomic::AtomicI32) {
    let orig_hungry = DUNGEON.player.hungry_state.load(Ordering::Relaxed);

    if DUNGEON.player.food_left.load(Ordering::Relaxed) <= 0 {
        // Post-decrement comparison: check old value, then decrement.
        let old_food = DUNGEON.player.food_left.fetch_sub(1, Ordering::Relaxed);
        if old_food < -STARVETIME {
            death(b's' as u8);
            if crate::startup::exit_requested() {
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
        DUNGEON.player.hungry_state.store(3, Ordering::Relaxed);
        if terse == 0 {
            addmsg_str(choose_str(
                "the munchies overpower your motor capabilities.  ",
                "you feel too weak from lack of food.  ",
            ));
        }
        msg_str(choose_str("You freak out", "You faint"));
    } else {
        let oldfood = DUNGEON.player.food_left.load(Ordering::Relaxed);
        let consumption = ring_eat(LEFT as i32, random, &DUNGEON)
            + ring_eat(RIGHT as i32, random, &DUNGEON)
            + 1 - DUNGEON.has_amulet() as i32;
        DUNGEON.player.food_left.fetch_sub(consumption, Ordering::Relaxed);
        let food_left = DUNGEON.player.food_left.load(Ordering::Relaxed);

        if food_left < MORETIME && oldfood >= MORETIME {
            DUNGEON.player.hungry_state.store(2, Ordering::Relaxed);
            msg_str(choose_str(
                "the munchies are interfering with your motor capabilites",
                "you are starting to feel weak",
            ));
        } else if food_left < 2 * MORETIME && oldfood >= 2 * MORETIME {
            DUNGEON.player.hungry_state.store(1, Ordering::Relaxed);
            if terse != 0 {
                msg_str(choose_str("getting the munchies", "getting hungry"));
            } else {
                msg_str(choose_str(
                    "you are getting the munchies",
                    "you are starting to get hungry",
                ));
            }
        }
    }

    if DUNGEON.player.hungry_state.load(Ordering::Relaxed) != orig_hungry {
        DUNGEON.player.remove_flag(MonsterFlags::RUN);
        DUNGEON.command_state.running.store(false as u8, Ordering::Relaxed);
        DUNGEON.command_state.to_death.store(false as u8, Ordering::Relaxed);
        DUNGEON.command_state.count.store(0, Ordering::Relaxed);
    }
}

/// come_down:
/// Take the hero down off her acid trip.
pub unsafe fn come_down() {
    if !DUNGEON.player.has_flag(MonsterFlags::HALU) {
        return;
    }

    kill_daemon(Daemon::Visuals);
    DUNGEON.player.remove_flag(MonsterFlags::HALU);

    if DUNGEON.player.has_flag(MonsterFlags::BLIND) {
        return;
    }

    // Undo the things (objects on the level).
    for id in crate::game::item_ids() {
        if let Some((pos, otype)) = DUNGEON.objects.with_object(id, |o| (o.o_pos, o.o_type)) {
            if cansee(pos.y, pos.x, &DUNGEON) != 0 {
                crate::draw::write_cell_glyph(
                    IVec2::new(pos.x, pos.y),
                    crate::draw::item_glyph(otype),
                );
            }
        }
    }

    // Undo the monsters.
    let seemonst = DUNGEON.player.has_flag(MonsterFlags::SEEMONST);
    let cansee_invis = DUNGEON.player.has_flag(MonsterFlags::CANSEE);
    for id in DUNGEON.monster_list.ids() {
        if let Some((pos, _disguise, _oldch, flags)) = monster_view(id) {
            if cansee(pos.y, pos.x, &DUNGEON) != 0 {
                if !flags.contains(MonsterFlags::INVIS) || cansee_invis {
                    crate::draw::write_cell_glyph(pos, crate::draw::monster_glyph(id));
                }
            } else if seemonst {
                crate::draw::write_reverse_video_cell_glyph(pos, crate::draw::monster_type_glyph(id));
            }
        }
    }
    msg_str("Everything looks SO boring now.");
}

/// visuals:
/// Change the displayed characters for the hallucinating player.
pub unsafe fn visuals(random: &mut Random, jump: &std::sync::atomic::AtomicU8) {
    if DUNGEON.command_state.after.load(Ordering::Relaxed) == 0 || (DUNGEON.command_state.running.load(Ordering::Relaxed) != 0 && jump.load(Ordering::Relaxed) != 0) {
        return;
    }

    // Change the things (objects).
    for id in crate::game::item_ids() {
        if let Some(pos) = DUNGEON.objects.with_object(id, |o| o.o_pos) {
            if cansee(pos.y, pos.x, &DUNGEON) != 0 {
                crate::draw::write_cell_glyph(IVec2::new(pos.x, pos.y), rnd_thing(random) as char);
            }
        }
    }

    // Change the stairs.
    let stairs = crate::game::stairs();
    if !DUNGEON.seen_stairs() && cansee(stairs.y, stairs.x, &DUNGEON) != 0 {
        crate::draw::write_cell_glyph(stairs, rnd_thing(random) as char);
    }

    // Change the monsters.
    let seemonst = DUNGEON.player.has_flag(MonsterFlags::SEEMONST);
    for id in DUNGEON.monster_list.ids() {
        if let Some((pos, disguise, _oldch, _flags)) = monster_view(id) {
            let typ = DUNGEON.monster_list
                .with(id, |t| match t {
                    Thing::Monster { data } => data.t_type,
                    Thing::Object { .. } => None,
                })
                .flatten();
            if see_monst(id, &DUNGEON) != 0 {
                if typ == Some(MonsterType::Xeroc) && disguise != b'X' {
                    crate::draw::write_cell_glyph(pos, rnd_thing(random) as char);
                } else {
                    crate::draw::write_cell_glyph(pos, crate::draw::hallucination_glyph(random));
                }
            } else if seemonst {
                crate::draw::write_reverse_video_cell_glyph(pos, crate::draw::hallucination_glyph(random));
            }
        }
    }
}

/// land:
/// Land from a levitation potion.
pub unsafe fn land() {
    DUNGEON.player.remove_flag(MonsterFlags::LEVIT);
    msg_str(choose_str(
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
