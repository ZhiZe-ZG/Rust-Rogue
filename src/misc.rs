//! Miscellaneous game routines.
//!
//! Ported from `src/c/misc.c` to Rust: gold, hunger, the floor map, and other
//! helpers shared across the game loop.
use crate::config::GameConfig;
use crate::daemon::{extinguish, fuse, Daemon};
use crate::entity::chase::runto;
use crate::game::globals::ObjInfo;
use crate::game::globals;
use crate::item::item_type::{ItemFilter, ItemType};
use crate::item::pack::{get_item_id, leave_pack_id, reset_last};
use crate::rnd::Random;
use crate::ui::input::read_command;
use crate::ui::output::{addmsg_str, msg_str};
use glam::IVec2;
use std::sync::atomic::Ordering;

use crate::command::Command;
use crate::entity::player::{MonsterFlags, Thing};
use crate::dungeon::DUNGEON;

const PASSAGE: u8 = b'#' as u8;
const DOOR: u8 = b'+' as u8;
const FLOOR: u8 = b'.' as u8;
const TRAP: u8 = b'^' as u8;
const STAIRS: u8 = b'%' as u8;
const GOLD: u8 = b'*' as u8;
const POTION: u8 = b'!' as u8;
const SCROLL: u8 = b'?' as u8;
const MAGIC: u8 = b'$' as u8;
const FOOD: u8 = b':' as u8;
const WEAPON: u8 = b')' as u8;
const ARMOR: u8 = b']' as u8;
const AMULET: u8 = b',' as u8;
const RING: u8 = b'=' as u8;
const STICK: u8 = b'/' as u8;

const F_PASS: u8 = 0x80u8 as u8;
const MAXSTR: usize = 1024;
const HUNGERTIME: i32 = 1300;
const STOMACHSIZE: i32 = 2000;
const AFTER: i32 = 2;
const NORM: i32 = 0;
const F_SEEN: u8 = 0x40;

use crate::game::globals::{
    e_levels, terse,
};

#[inline]
fn player_has(flag: MonsterFlags) -> bool {
    DUNGEON.player.has_flag(flag)
}

#[inline]
#[allow(dead_code)]
fn first_is_vowel(s: &str) -> bool {
    let bytes = s.as_bytes();
    if bytes.is_empty() {
        return false;
    }
    matches!(
        bytes[0],
        b'a' | b'A' | b'e' | b'E' | b'i' | b'I' | b'o' | b'O' | b'u' | b'U'
    )
}

/// show_floor:
/// Returns whether the floor of the player's room should be displayed.
pub unsafe fn show_floor(see_floor: bool) -> bool {
    let player_room = DUNGEON.player.room();
    if crate::game::room_dark(player_room)
        && !crate::game::room_gone(player_room)
        && !player_has(MonsterFlags::BLIND)
    {
        return see_floor;
    }
    true
}

/// The floor object at `(y, x)`, as an arena handle.
pub fn find_obj_id(y: i32, x: i32) -> Option<crate::item::arena::ThingId> {
    find_obj_id_in(&DUNGEON, y, x)
}

pub(crate) fn find_obj_id_in(dungeon: &crate::dungeon::Dungeon, y: i32, x: i32) -> Option<crate::item::arena::ThingId> {
    let items = dungeon.with_level(|level| level.items.clone());
    items.into_iter().find(|&id| {
        dungeon.objects.with_object(id, |data| data.o_pos.y == y && data.o_pos.x == x)
            .unwrap_or(false)
    })
}

pub unsafe fn eat() {
    // Selection may reenter UI/daemons; borrow only local metadata snapshots.
    let arm_info = DUNGEON.arm_info.read().unwrap().clone();
    let pot_info = DUNGEON.pot_info.read().unwrap().clone();
    let ring_info = DUNGEON.ring_info.read().unwrap().clone();
    let scr_info = DUNGEON.scr_info.read().unwrap().clone();
    let weap_info = DUNGEON.weap_info.read().unwrap().clone();
    let ws_info = DUNGEON.ws_info.read().unwrap().clone();
    let Some(obj) = get_item_id(
        "eat",
        ItemFilter::Category(ItemType::Food),
        &DUNGEON,
        &DUNGEON.command_state.after,
        DUNGEON.command_state.again.load(Ordering::Relaxed),
        DUNGEON.command_state.l_last_comm.get(),
        DUNGEON.command_state.l_last_dir.get(),
        DUNGEON.command_state.l_last_pick.get(),
        &DUNGEON.command_state.last_comm,
        &DUNGEON.command_state.last_dir,
        &DUNGEON.command_state.last_pick,
        &crate::ui::terminal::UI.mpos,
        &crate::ui::terminal::UI.msg_esc,
        globals::terse,
        true,
        &arm_info,
        &pot_info,
        &ring_info,
        &scr_info,
        &weap_info,
        &ws_info,
    ).selected() else {
        return;
    };
    if !matches!(DUNGEON.objects.with_object(obj, |o| o.o_type), Some(ItemType::Food)) {
        if terse == 0 {
            msg_str("ugh, you would get ill if you ate that");
        } else {
            msg_str("that's Inedible!");
        }
        return;
    }

    if DUNGEON.player.food_left.load(Ordering::Relaxed) < 0 {
        DUNGEON.player.food_left.store(0, Ordering::Relaxed);
    }
    let nutrition = HUNGERTIME - 200 + {
        let mut random = DUNGEON.random.lock().unwrap();
        random.rnd(400)
    };
    DUNGEON.player.food_left.fetch_add(nutrition, Ordering::Relaxed);
    if DUNGEON.player.food_left.load(Ordering::Relaxed) > STOMACHSIZE {
        DUNGEON.player.food_left.store(STOMACHSIZE, Ordering::Relaxed);
    }
    DUNGEON.player.hungry_state.store(0, Ordering::Relaxed);
    if DUNGEON.player.equipment().weapon_id() == Some(obj) {
        DUNGEON.player.set_weapon_id(None);
    }
    let which = DUNGEON.objects.with_object(obj, |o| o.o_which).unwrap_or(0);
    if which == 1 {
        msg_str(&format!(
            "my, that was a yummy {}",
            DUNGEON.fruit()
        ));
    } else if {
        let mut random = DUNGEON.random.lock().unwrap();
        random.rnd(100)
    } > 70
    {
        DUNGEON.player.with_stats_mut(|stats| stats.experience += 1);
        msg_str("bummer, this food tastes awful");
    } else {
        msg_str("yum, that tasted good");
    }
    leave_pack_id(
        obj,
        false,
        false,
        &DUNGEON,
        &DUNGEON.player.inpack,
        &DUNGEON.command_state.last_pick,
        &DUNGEON.player.pack_used,
    );
}

pub unsafe fn check_level(random: &mut Random) {
    let experience = DUNGEON.player.stats().experience;
    let mut i: i32 = 0;
    while e_levels[i as usize] != 0 {
        if e_levels[i as usize] > experience {
            break;
        }
        i += 1;
    }
    i += 1;
    let olevel = DUNGEON.player.level();
    DUNGEON.player.with_stats_mut(|stats| stats.level = i);
    if i > olevel {
        let add = random.roll(i - olevel, 10);
        DUNGEON.player.with_stats_mut(|stats| {
            stats.max_hit_points += add;
            stats.hit_points += add;
        });
        msg_str(&format!("welcome to level {}", i));
    }
}

pub unsafe fn chg_str(amt: i32) {
    if amt == 0 {
        return;
    }
    let mut new_strength = DUNGEON.player.stats().strength as i32 + amt;
    if new_strength < 3 {
        new_strength = 3;
    } else if new_strength > 31 {
        new_strength = 31;
    }
    DUNGEON.player.with_stats_mut(|stats| stats.strength = new_strength as u32);
    let mut comp = DUNGEON.player.stats().strength;

    // Subtract each worn ring's strength bonus (pointer-free read of `o_arm`).
    for hand in 0..2usize {
        if let Some(bonus) = DUNGEON.player.equipment().ring_arm(hand) {
            let reduced = comp as i32 - bonus;
            comp = if reduced < 3 { 3 } else { reduced as u32 };
        }
    }
    DUNGEON.player.with_max_stats_mut(|stats| {
        if comp > stats.strength {
            stats.strength = comp;
        }
    });
}

pub fn add_str(sp: &mut u32, amt: i32) {
    let newv = (*sp).wrapping_add(amt as u32);
    if newv < 3 {
        *sp = 3;
    } else if newv > 31 {
        *sp = 31;
    } else {
        *sp = newv;
    }
}

pub unsafe fn add_haste(potion: bool, random: &mut Random, no_command: &std::sync::atomic::AtomicI32) -> bool {
    if player_has(MonsterFlags::HASTE) {
        crate::command_dispatch::add_disabled_turns(no_command, random.rnd(8));
        DUNGEON.player.remove_flag(MonsterFlags::RUN | MonsterFlags::HASTE);
        extinguish(Daemon::Nohaste);
        msg_str("you faint from exhaustion");
        return false;
    }

    DUNGEON.player.add_flag(MonsterFlags::HASTE);
    if potion {
        fuse(
            Daemon::Nohaste,
            0,
            random.rnd(4) + 4,
            AFTER,
        );
    }
    true
}

pub unsafe fn aggravate(random: &mut Random) {
    for id in DUNGEON.monster_list.ids() {
        if let Some(pos) = DUNGEON.monster_list
            .with(id, |t| match t {
                Thing::Monster { data } => Some(data.t_pos),
                Thing::Object { .. } => None,
            })
            .flatten()
        {
            runto(pos, random, &DUNGEON, &DUNGEON.monster_info);
        }
    }
}

/// Whether the object `id` is currently equipped (worn/wielded), announcing so
/// when it is.
pub fn is_current_id(id: crate::item::arena::ThingId) -> bool {
    let eq = DUNGEON.player.equipment();
    if eq.armor_id() == Some(id)
        || eq.weapon_id() == Some(id)
        || eq.left_ring_id() == Some(id)
        || eq.right_ring_id() == Some(id)
    {
        unsafe {
            if terse == 0 {
                addmsg_str("That's already ");
            }
            msg_str("in use");
        }
        return true;
    }
    false
}

pub unsafe fn get_dir(command_state: &crate::command_dispatch::CommandState) -> Option<crate::direction::DirectionChoice> {
    let direction = if let Some(direction) = command_state.repeated_direction() {
        direction
    } else {
        if terse == 0 {
            msg_str("which direction? ");
        }
        let direction = loop {
            match read_command() {
                Command::Move(direction)
                | Command::Run(direction)
                | Command::RunPrefix(direction) => {
                    break direction;
                }
                Command::Escape => {
                    command_state.last_dir.set(crate::direction::Direction::None);
                    reset_last(
                        command_state.l_last_comm.get(),
                        command_state.l_last_dir.get(),
                        command_state.l_last_pick.get(),
                        &command_state.last_comm,
                        &command_state.last_dir,
                        &command_state.last_pick,
                    );
                    return None;
                }
                _ => {
                    crate::ui::terminal::UI.set_mpos(0);
                    msg_str("which direction? ");
                }
            }
        };
        command_state.last_dir.set(direction);
        direction
    };

    // Acquire RNG only after all prompts have finished.
    let mut choice = crate::direction::DirectionChoice::new(direction);
    if player_has(MonsterFlags::HUH) {
        let mut random = DUNGEON.random.lock().unwrap();
        confuse_direction(&mut choice, &mut random);
    }
    crate::ui::terminal::UI.set_mpos(0);
    Some(choice)
}

fn confuse_direction(choice: &mut crate::direction::DirectionChoice, random: &mut Random) {
    if random.rnd(5) == 0 {
        loop {
            choice.delta.y = random.rnd(3) - 1;
            choice.delta.x = random.rnd(3) - 1;
            if choice.delta != IVec2::ZERO {
                break;
            }
        }
    }
}

#[cfg(test)]
mod direction_choice_tests {
    use super::*;

    #[test]
    fn haste_exhaustion_adds_to_supplied_counter_including_zero_draw() {
        use std::sync::atomic::{AtomicI32, Ordering};
        let mut random = DUNGEON.random.lock().unwrap();
        let original_flags = DUNGEON.player.flags();
        let original_actions = DUNGEON.scheduler.snapshot();
        let original_between = DUNGEON.scheduler.between();
        let original_disabled = DUNGEON.command_state.no_command.load(Ordering::Relaxed);
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| unsafe {
            let supplied = AtomicI32::new(-3);
            DUNGEON.scheduler.restore(&[]);
            DUNGEON.command_state.no_command.store(27, Ordering::Relaxed);
            for zero in [true, false] {
                let seed = (0..100).find(|&seed| {
                    random.set_seed(seed);
                    (random.rnd(8) == 0) == zero
                }).expect("seed exercising exhaustion duration");
                random.set_seed(seed);
                let expected = random.rnd(8);
                let expected_next = random.rnd(10000);
                random.set_seed(seed);
                supplied.store(-3, Ordering::Relaxed);
                DUNGEON.player.add_flag(MonsterFlags::RUN | MonsterFlags::HASTE);
                fuse(Daemon::Nohaste, 0, 10, AFTER);
                assert!(!add_haste(true, &mut random, &supplied));
                assert_eq!(supplied.load(Ordering::Relaxed), -3 + expected);
                assert_eq!(random.rnd(10000), expected_next);
                assert!(!DUNGEON.player.has_flag(MonsterFlags::RUN));
                assert!(!DUNGEON.player.has_flag(MonsterFlags::HASTE));
                assert!(!DUNGEON.scheduler.snapshot().iter()
                    .any(|slot| slot.d_type != 0 && slot.d_func == Some(Daemon::Nohaste)));
                assert_eq!(DUNGEON.command_state.no_command.load(Ordering::Relaxed), 27);
            }
        }));
        DUNGEON.player.with_monster_mut(|hero| hero.t_flags = original_flags);
        DUNGEON.scheduler.restore(&original_actions);
        DUNGEON.scheduler.set_between(original_between);
        DUNGEON.command_state.no_command.store(original_disabled, Ordering::Relaxed);
        drop(random);
        if let Err(error) = result {
            std::panic::resume_unwind(error);
        }
    }

    #[test]
    fn confusion_changes_only_the_effective_vector() {
        let mut random = DUNGEON.random.lock().unwrap();
        random.set_seed(42);
        let mut changed = false;
        for _ in 0..100 {
            let mut choice = crate::direction::DirectionChoice::new(crate::direction::Direction::East);
            confuse_direction(&mut choice, &mut random);
            assert_eq!(choice.direction, crate::direction::Direction::East);
            assert_ne!(choice.delta, IVec2::ZERO);
            assert!(choice.delta.x.abs() <= 1 && choice.delta.y.abs() <= 1);
            changed |= choice.delta != choice.direction.delta();
        }
        assert!(changed, "fixed seed exercises confusion-adjusted direction");
    }
}

pub unsafe fn sign(nm: i32) -> i32 {
    if nm < 0 {
        -1
    } else if nm > 0 {
        1
    } else {
        0
    }
}

pub unsafe fn spread(nm: i32, random: &mut Random) -> i32 {
    nm - nm / 20 + random.rnd(nm / 10)
}

pub unsafe fn call_it(info: &mut ObjInfo) {
    if info.oi_know {
        info.oi_guess = None;
    } else if info.oi_guess.is_none() {
        if terse != 0 {
            msg_str("call it: ");
        } else {
            msg_str("what do you want to call it? ");
        }
        if let Some(text) = crate::options::read_line("") {
            info.oi_guess = Some(text);
        }
    }
}

pub unsafe fn rnd_thing(random: &mut Random) -> u8 {
    let thing_list = [
        POTION, SCROLL, RING, STICK, FOOD, WEAPON, ARMOR, STAIRS, GOLD, AMULET,
    ];
    let idx = if crate::game::current_depth() >= GameConfig::AMULET_LEVEL {
        {
            random.rnd(thing_list.len() as i32)
        }
    } else {
        {
            random.rnd((thing_list.len() - 1) as i32)
        }
    };
    thing_list[idx as usize]
}

/// Return `ts` when the player is hallucinating, otherwise `ns`.
pub fn choose_str(ts: &'static str, ns: &'static str) -> &'static str {
    if player_has(MonsterFlags::HALU) {
        ts
    } else {
        ns
    }
}

/// Returns a newline string borrowed for the given argument.
#[allow(dead_code)]
fn vowelstr(s: &str) -> &'static str {
    if matches!(
        s.as_bytes().first(),
        Some(b'a' | b'A' | b'e' | b'E' | b'i' | b'I' | b'o' | b'O' | b'u' | b'U')
    ) {
        "n"
    } else {
        ""
    }
}
