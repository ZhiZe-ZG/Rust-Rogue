//! Wizard (debug) mode commands.
//!
//! Ported from `src/c/wizard.c` to Rust.
use crate::rnd::Random;
use std::sync::atomic::Ordering;

use crate::config::GameConfig;
use crate::draw;
use crate::entity::chase::roomin;
use crate::entity::player::{MonsterFlags, ObjectFlags, Thing};
use crate::game::globals::{ObjInfo};
use crate::item::arena::{new_item_id, ThingId};
use crate::item::item_type::{ItemFilter, ItemType};
use crate::item::pack::{add_pack_id, floor_at, get_item_id};
use crate::item::sticks::fix_stick_id;
use crate::item::things::inv_name_id;
use crate::item::weapons::init_weapon;
use crate::dungeon::DUNGEON;
use crate::machdep::flush_type;
use crate::ui::input::readchar;
use crate::ui::output::{msg_str, show_win};
use glam::IVec2;

const FOOD: i32 = b':' as i32;
const GOLD: i32 = b'*' as i32;

const F_REAL: u8 = 0x10u8 as u8;

pub fn wizard_mode() -> i32 {
    DUNGEON.wizard_mode()
}

pub fn set_wizard_mode(value: i32) {
    DUNGEON.set_wizard_mode(value);
}

pub fn is_wizard() -> bool {
    wizard_mode() != 0
}

#[inline]
fn hero() -> IVec2 {
    DUNGEON.player.pos()
}

#[inline]
fn proom() -> Option<usize> {
    DUNGEON.player.room()
}

#[inline]
unsafe fn flat(y: i32, x: i32) -> u8 {
    draw::flat_at(y, x)
}

#[inline]
unsafe fn chat(y: i32, x: i32) -> i32 {
    draw::cell_glyph(y, x) as u8 as i32
}

#[inline]
unsafe fn get_num() -> i32 {
    let mut value = 0;
    let mut ch = readchar();
    while ch == (b' ' as i32) || ch == (b'\t' as i32) {
        ch = readchar();
    }
    while ch >= (b'0' as i32) && ch <= (b'9' as i32) {
        value = value * 10 + (ch - b'0' as i32);
        ch = readchar();
    }
    value
}

#[inline]
fn master_enabled() -> bool {
    crate::game::globals::master_mode_enabled != 0
}

use crate::game::globals::{
    a_class, terse,
};

pub unsafe fn whatis(insist: u8, filter: ItemFilter) {
    let pack = DUNGEON.player.pack();
    if pack.is_empty() {
        msg_str("you don't have anything in your pack to identify");
        return;
    }

    let mut obj: Option<ThingId> = None;
    loop {
        let arm_names = DUNGEON.arm_info.read().unwrap().clone();
        let pot_names = DUNGEON.pot_info.read().unwrap().clone();
        let ring_names = DUNGEON.ring_info.read().unwrap().clone();
        let scr_names = DUNGEON.scr_info.read().unwrap().clone();
        let weap_names = DUNGEON.weap_info.read().unwrap().clone();
        let ws_names = DUNGEON.ws_info.read().unwrap().clone();
        let selection = get_item_id("identify", filter, &DUNGEON, &DUNGEON.command_state.after,
            DUNGEON.command_state.again.load(Ordering::Relaxed), DUNGEON.command_state.l_last_comm.get(), DUNGEON.command_state.l_last_dir.get(), DUNGEON.command_state.l_last_pick.get(), &DUNGEON.command_state.last_comm,
            &DUNGEON.command_state.last_dir, &DUNGEON.command_state.last_pick, &crate::ui::terminal::UI.mpos,
            &crate::ui::terminal::UI.msg_esc, terse, true,
            &arm_names, &pot_names, &ring_names, &scr_names, &weap_names, &ws_names);
        obj = selection.selected();
        if insist != 0 {
            if selection == crate::item::pack::ItemSelection::Empty {
                return;
            } else if obj.is_none() {
                msg_str("you must identify something");
            } else if !filter.matches(
                DUNGEON.objects
                    .with_object(obj.unwrap(), |o| o.o_type)
                    .unwrap_or(ItemType::None),
            ) {
                msg_str(&format!("you must identify a {}", type_name(filter)));
            } else {
                break;
            }
        } else {
            break;
        }
    }

    let Some(obj) = obj else {
        return;
    };

    let otype = DUNGEON.objects
        .with_object(obj, |o| o.o_type)
        .unwrap_or(ItemType::None);
    match otype {
        ItemType::Scroll(_) => set_know_id(obj, &mut DUNGEON.scr_info.write().unwrap()[..]),
        ItemType::Potion(_) => set_know_id(obj, &mut DUNGEON.pot_info.write().unwrap()[..]),
        ItemType::Stick(_) => set_know_id(obj, &mut DUNGEON.ws_info.write().unwrap()[..]),
        ItemType::Weapon(_) | ItemType::Armor(_) => {
            DUNGEON.objects.with_object_mut(obj, |o| o.o_flags.insert(ObjectFlags::KNOW));
        }
        ItemType::Ring(_) => set_know_id(obj, &mut DUNGEON.ring_info.write().unwrap()[..]),
        _ => {}
    }

    // Refresh snapshots after identification changes the live tables.
    let arm_names = DUNGEON.arm_info.read().unwrap().clone();
    let pot_names = DUNGEON.pot_info.read().unwrap().clone();
    let ring_names = DUNGEON.ring_info.read().unwrap().clone();
    let scr_names = DUNGEON.scr_info.read().unwrap().clone();
    let weap_names = DUNGEON.weap_info.read().unwrap().clone();
    let ws_names = DUNGEON.ws_info.read().unwrap().clone();
    msg_str(&inv_name_id(obj, false, &DUNGEON, true, &arm_names,
        &pot_names, &ring_names, &scr_names, &weap_names, &ws_names));
}

pub unsafe fn set_know_id(id: ThingId, info: &mut [ObjInfo]) {
    let idx = DUNGEON.objects.with_object(id, |o| o.o_which).unwrap_or(0) as usize;
    if let Some(item) = info.get_mut(idx) {
        item.oi_know = true;
        item.oi_guess = None;
    }
    DUNGEON.objects.with_object_mut(id, |o| o.o_flags.insert(ObjectFlags::KNOW));
}

pub fn type_name(filter: ItemFilter) -> &'static str {
    match filter {
        ItemFilter::Category(ItemType::Potion(_)) => "potion",
        ItemFilter::Category(ItemType::Scroll(_)) => "scroll",
        ItemFilter::Category(ItemType::Food) => "food",
        ItemFilter::RingOrStick => "ring, wand or staff",
        ItemFilter::Category(ItemType::Ring(_)) => "ring",
        ItemFilter::Category(ItemType::Stick(_)) => "wand or staff",
        ItemFilter::Category(ItemType::Weapon(_)) => "weapon",
        ItemFilter::Category(ItemType::Armor(_)) => "suit of armor",
        _ => "",
    }
}

pub unsafe fn create_obj() {
    if !master_enabled() {
        return;
    }

    let obj = new_item_id(&DUNGEON.objects);
    let mut ch: i32;

    msg_str("type of item: ");
    let type_ch = readchar();
    crate::ui::terminal::UI.set_mpos(0);
    msg_str(&format!(
        "which {} do you want? (0-f)",
        (type_ch as u8) as char
    ));
    ch = readchar();
    let which = if (ch as u8).is_ascii_digit() {
        ch - b'0' as i32
    } else {
        ch - b'a' as i32 + 10
    };
    DUNGEON.objects.with_object_mut(obj, |o| {
        o.o_which = which;
        o.o_type = ItemType::from_raw(type_ch, which);
        o.o_group = 0;
        o.o_count = 1;
    });
    crate::ui::terminal::UI.set_mpos(0);

    let otype = DUNGEON.objects
        .with_object(obj, |o| o.o_type)
        .unwrap_or(ItemType::None);
    match otype {
        ItemType::Weapon(_) | ItemType::Armor(_) => {
            msg_str("blessing? (+,-,n)");
            let bless = readchar() as u8;
            crate::ui::terminal::UI.set_mpos(0);
            if bless == ('-' as u8) {
                DUNGEON.objects.with_object_mut(obj, |o| o.o_flags.insert(ObjectFlags::CURSED));
            }
            if matches!(otype, ItemType::Weapon(_)) {
                let w = DUNGEON.objects.with_object(obj, |o| o.o_which).unwrap_or(0);
                init_weapon(obj, w, &mut DUNGEON.random.lock().unwrap(), &DUNGEON, &DUNGEON.group);
                if bless == ('-' as u8) {
                    DUNGEON.objects.with_object_mut(obj, |o| {
                        o.o_hplus -= {
                            let mut random = DUNGEON.random.lock().unwrap();
                            random.rnd(3)
                        } + 1
                    });
                }
                if bless == ('+' as u8) {
                    DUNGEON.objects.with_object_mut(obj, |o| {
                        o.o_hplus += {
                            let mut random = DUNGEON.random.lock().unwrap();
                            random.rnd(3)
                        } + 1
                    });
                }
            } else {
                let w = DUNGEON.objects.with_object(obj, |o| o.o_which).unwrap_or(0);
                DUNGEON.objects.with_object_mut(obj, |o| o.o_arm = a_class[w as usize]);
                if bless == ('-' as u8) {
                    DUNGEON.objects.with_object_mut(obj, |o| {
                        o.o_arm += {
                            let mut random = DUNGEON.random.lock().unwrap();
                            random.rnd(3)
                        } + 1
                    });
                }
                if bless == ('+' as u8) {
                    DUNGEON.objects.with_object_mut(obj, |o| {
                        o.o_arm -= {
                            let mut random = DUNGEON.random.lock().unwrap();
                            random.rnd(3)
                        } + 1
                    });
                }
            }
        }
        ItemType::Ring(_) => {
            let which = DUNGEON.objects.with_object(obj, |o| o.o_which).unwrap_or(0);
            match which {
                0 | 1 | 2 | 3 | 6 | 7 => {
                    msg_str("blessing? (+,-,n)");
                    let bless = readchar() as u8;
                    crate::ui::terminal::UI.set_mpos(0);
                    if bless == ('-' as u8) {
                        DUNGEON.objects.with_object_mut(obj, |o| o.o_flags.insert(ObjectFlags::CURSED));
                    }
                    let arm = if bless == ('-' as u8) {
                        -1
                    } else {
                        ({
                            let mut random = DUNGEON.random.lock().unwrap();
                            random.rnd(2)
                        } + 1)
                    };
                    DUNGEON.objects.with_object_mut(obj, |o| o.o_arm = arm);
                }
                _ => {
                    DUNGEON.objects.with_object_mut(obj, |o| o.o_flags.insert(ObjectFlags::CURSED));
                }
            }
        }
        ItemType::Stick(_) => {
            fix_stick_id(obj, &mut DUNGEON.random.lock().unwrap(), &DUNGEON);
        }
        ItemType::Gold => {
            msg_str("how much?");
            let _amount = get_num();
        }
        _ => {}
    }

    let arm_names = DUNGEON.arm_info.read().unwrap().clone();
    let pot_names = DUNGEON.pot_info.read().unwrap().clone();
    let ring_names = DUNGEON.ring_info.read().unwrap().clone();
    let scr_names = DUNGEON.scr_info.read().unwrap().clone();
    let weap_names = DUNGEON.weap_info.read().unwrap().clone();
    let ws_names = DUNGEON.ws_info.read().unwrap().clone();
    add_pack_id(Some(obj), false, &DUNGEON, &DUNGEON.player.inpack, &DUNGEON.player.pack_used,
        terse, true, &arm_names, &pot_names, &ring_names, &scr_names,
        &weap_names, &ws_names);
}

pub unsafe fn teleport(random: &mut Random, see_floor: &std::sync::atomic::AtomicU8, jump: &std::sync::atomic::AtomicU8, firstmove: &std::sync::atomic::AtomicU8, door_stop: &std::sync::atomic::AtomicU8, runch: &crate::command_dispatch::CommandValue<crate::direction::Direction>, history: &crate::dungeon::LampHistory, no_move: &std::sync::atomic::AtomicI32) {
    teleport_in(&DUNGEON, &crate::ui::terminal::UI, random, see_floor, jump, firstmove,
        door_stop, runch, history, no_move);
}

pub(crate) unsafe fn teleport_in(dungeon: &crate::dungeon::Dungeon, ui: &crate::ui::terminal::UiState, random: &mut Random, see_floor: &std::sync::atomic::AtomicU8, jump: &std::sync::atomic::AtomicU8, firstmove: &std::sync::atomic::AtomicU8, door_stop: &std::sync::atomic::AtomicU8, runch: &crate::command_dispatch::CommandValue<crate::direction::Direction>, history: &crate::dungeon::LampHistory, no_move: &std::sync::atomic::AtomicI32) {
    let mut c = dungeon.find_floor(None, 0, true, random).unwrap_or(IVec2::ZERO);
    let mut hero = dungeon.player.pos();

    ui.write_glyph_at(hero, floor_at(dungeon) as char);
    if roomin(c, dungeon) != dungeon.player.room() {
        crate::draw::leave_room_in(dungeon, ui, hero, random);
        hero = c;
        crate::draw::enter_room_in(dungeon, ui, hero, random);
    } else {
        hero = c;
        crate::draw::look_in(dungeon, ui, true as u8, random, see_floor, jump, firstmove, door_stop, runch, history);
    }
    dungeon.player.set_pos(hero);
    ui.write_glyph_at(hero, '@');

    if dungeon.player.has_flag(MonsterFlags::HELD) {
        dungeon.player.remove_flag(MonsterFlags::HELD);
        dungeon.command_state.vf_hit.store(0, Ordering::Relaxed);
        let dmg = b"000x0\0";
        let mut table = dungeon.monster_info.write().unwrap();
        let damage = &mut table[(b'F' - b'A') as usize].m_stats.damage;
        damage[..dmg.len()].copy_from_slice(dmg);
    }
    no_move.store(0, Ordering::Relaxed);
    dungeon.command_state.count.store(0, Ordering::Relaxed);
    dungeon.command_state.running.store(false as u8, Ordering::Relaxed);
    if std::ptr::eq(ui, &crate::ui::terminal::UI) {
        flush_type();
    }
}

pub unsafe fn show_map() {
    if !master_enabled() {
        return;
    }

    crate::ui::terminal::UI.clear();
    for y in 1..(GameConfig::SCREEN_LINES - 1) {
        for x in 0..GameConfig::SCREEN_COLS {
            let real = flat(y, x);
            let glyph = (chat(y, x) as u8) as char;
            if ((real as u8) & (F_REAL as u8)) == 0 {
                crate::draw::write_reverse_video_cell_glyph(IVec2::new(x, y), glyph);
            } else {
                crate::draw::write_cell_glyph(IVec2::new(x, y), glyph);
            }
        }
    }
    show_win("---More (level map)---");
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn type_name_matches_expected_strings() {
        assert_eq!(type_name(ItemFilter::Category(ItemType::POTION)), "potion");
        assert_eq!(type_name(ItemFilter::Category(ItemType::SCROLL)), "scroll");
        assert_eq!(
            type_name(ItemFilter::Category(ItemType::ARMOR)),
            "suit of armor"
        );
    }

    #[test]
    fn set_know_marks_object_known() {
        unsafe {
            let id = crate::item::arena::new_item_id(&DUNGEON.objects);
            DUNGEON.objects.with_object_mut(id, |o| {
                o.o_type = ItemType::SCROLL;
                o.o_which = 0;
                o.o_count = 1;
            });

            let mut info = [ObjInfo {
                oi_name: "",
                oi_prob: 0,
                oi_worth: 0,
                oi_guess: None,
                oi_know: false,
            }];

            set_know_id(id, &mut info[..]);
            assert_eq!(info[0].oi_know, true);
            assert!(crate::item::arena::with_object(&DUNGEON.objects, id, |o| {
                o.o_flags.contains(ObjectFlags::KNOW)
            })
            .unwrap());
            let _ = DUNGEON.objects.remove(id);
        }
    }
}
