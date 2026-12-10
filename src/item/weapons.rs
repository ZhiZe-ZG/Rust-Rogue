//! Weapons: wielding, throwing, and weapon initialization.
//!
//! Ported from `src/c/weapons.c` to Rust.
//!
//! Item access is pointer-free: weapons (and the transient bolts/flames fired
//! by wands) are addressed through the item arena's [`ThingId`] handles and
//! mutated through scoped `with_object`/`with_object_mut` access rather than
//! raw `*mut Thing` dereferences. Repeat state uses shared `CommandValue` cells
//! and relaxed atomic counts. Weapon metadata is borrowed from snapshots.
use crate::command::Command;
use crate::direction::Direction;
use crate::dungeon::Dungeon;
use crate::entity::chase::cansee;
use crate::entity::fight::fight;
use crate::item::item_type::{ItemFilter, ItemType};
use crate::item::pack::{get_item_id, leave_pack_id};
use crate::misc::{is_current_id, is_current_id_in, show_floor};
use crate::rnd::Random;
use crate::ui::{output, terminal::{UiState, UI}};
use crate::ui::output::{addmsg_str, msg_str};
use glam::IVec2;
use std::sync::atomic::Ordering;

use crate::entity::player::{cell_glyph, ObjectFlags, Stats};
use crate::game::globals::{MonsterInfo, ObjInfo};
use crate::item::arena::{ThingArena, ThingId};
use crate::item::things::{dropcheck_id, inv_name_id};

const NO_WEAPON: i32 = -1;

const FLOOR: i32 = '.' as i32;
const PASSAGE: i32 = '#' as i32;
const WEAPON: u8 = ')' as u8;

const BOW: i32 = 2;
const DAGGER: i32 = 4;
const MAXWEAPONS: usize = 9;

/// A weapon's initialisation template entry.
#[derive(Copy, Clone)]
struct InitWeap {
    iw_dam: &'static [u8],
    iw_hrl: &'static [u8],
    iw_launch: i32,
    /// The object flags applied to a freshly initialised weapon of this kind.
    iw_flags: ObjectFlags,
}

const INIT_DAM: [InitWeap; MAXWEAPONS] = [
    InitWeap {
        iw_dam: b"2x4\0",
        iw_hrl: b"1x3\0",
        iw_launch: NO_WEAPON,
        iw_flags: ObjectFlags::NONE,
    },
    InitWeap {
        iw_dam: b"3x4\0",
        iw_hrl: b"1x2\0",
        iw_launch: NO_WEAPON,
        iw_flags: ObjectFlags::NONE,
    },
    InitWeap {
        iw_dam: b"1x1\0",
        iw_hrl: b"1x1\0",
        iw_launch: NO_WEAPON,
        iw_flags: ObjectFlags::NONE,
    },
    InitWeap {
        iw_dam: b"1x1\0",
        iw_hrl: b"2x3\0",
        iw_launch: BOW,
        iw_flags: ObjectFlags::MANY.union(ObjectFlags::MISL),
    },
    InitWeap {
        iw_dam: b"1x6\0",
        iw_hrl: b"1x4\0",
        iw_launch: NO_WEAPON,
        iw_flags: ObjectFlags::MISL,
    },
    InitWeap {
        iw_dam: b"4x4\0",
        iw_hrl: b"1x2\0",
        iw_launch: NO_WEAPON,
        iw_flags: ObjectFlags::NONE,
    },
    InitWeap {
        iw_dam: b"1x1\0",
        iw_hrl: b"1x3\0",
        iw_launch: NO_WEAPON,
        iw_flags: ObjectFlags::MANY.union(ObjectFlags::MISL),
    },
    InitWeap {
        iw_dam: b"1x2\0",
        iw_hrl: b"2x4\0",
        iw_launch: NO_WEAPON,
        iw_flags: ObjectFlags::MANY.union(ObjectFlags::MISL),
    },
    InitWeap {
        iw_dam: b"2x3\0",
        iw_hrl: b"1x6\0",
        iw_launch: NO_WEAPON,
        iw_flags: ObjectFlags::MISL,
    },
];

#[inline]
fn hero(dungeon: &Dungeon) -> IVec2 {
    dungeon.player.pos()
}

#[inline]
fn chat(y: i32, x: i32, dungeon: &Dungeon) -> i32 {
    cell_glyph(y, x, dungeon) as i32
}

/// Copy a legacy NUL-terminated damage spec into a fixed buffer, zero-filling.
#[inline]
fn set_damage(dst: &mut [u8; 8], src: &[u8]) {
    dst.fill(0);
    let n = src.len().min(dst.len());
    dst[..n].copy_from_slice(&src[..n]);
}

/// Resolve a throw after both its direction and its pack item are known.
pub(crate) fn throw_item(dungeon: &Dungeon, ui: &UiState, id: ThingId, delta: IVec2) {
    let state = &dungeon.command_state;
    let mut random = dungeon.random.lock().unwrap();
    if !crate::item::things::dropcheck_id_in(id, &mut random, dungeon, ui, &dungeon.player.max_stats)
        || is_current_id_in(id, dungeon, ui)
    {
        return;
    }

    let Some(obj) = leave_pack_id(
        id, true, false, dungeon, &dungeon.player.inpack, &state.last_pick,
        &dungeon.player.pack_used,
    ) else {
        return;
    };
    let pos = do_motion_in(obj, delta.y, delta.x, dungeon, ui, crate::game::globals::terse);
    let weap_info = dungeon.weap_info.read().unwrap().clone();
    let hit = dungeon.monster_map.at(pos.y as usize, pos.x as usize).is_some()
        && hit_monster(pos.y, pos.x, obj, &mut random, dungeon, &state.count,
            &dungeon.player.quiet, &state.has_hit, &state.to_death, &state.kamikaze,
            &state.vf_hit, dungeon.fight_flush_atomic(), &dungeon.monster_info,
            &weap_info, &crate::game::globals::e_levels) != 0;
    if !hit {
        fall_in(obj, true, &state.has_hit, &mut random, dungeon, ui, &weap_info);
    }
}

/// Animates projectile movement until it hits blocking terrain or a door.
pub fn do_motion(id: ThingId, ydelta: i32, xdelta: i32, dungeon: &Dungeon, terse: u8) -> IVec2 {
    do_motion_in(id, ydelta, xdelta, dungeon, &UI, terse)
}

fn do_motion_in(
    id: ThingId, ydelta: i32, xdelta: i32, dungeon: &Dungeon, ui: &UiState, terse: u8,
) -> IVec2 {
    let mut pos = hero(dungeon);
    let o_type = dungeon.objects
        .with_object(id, |o| o.o_type)
        .unwrap_or(ItemType::None);

    loop {
        let h = hero(dungeon);
        if (pos.x != h.x || pos.y != h.y) && cansee(pos.y, pos.x, dungeon) != 0 && terse == 0 {
            let mut ch = chat(pos.y, pos.x, dungeon);
            if ch == FLOOR && !show_floor(dungeon.see_floor()) {
                ch = ' ' as i32;
            }
            ui.write_glyph_at(pos, ch as u8 as char);
        }

        pos.y += ydelta;
        pos.x += xdelta;

        let walkable = dungeon.monster_map.at(pos.y as usize, pos.x as usize).is_none()
            && dungeon.with_level(|level| {
                level.tile_at(pos.y as usize, pos.x as usize).is_walkable()
                    && !level.is_door_at(pos.y as usize, pos.x as usize)
            });
        if walkable {
            if cansee(pos.y, pos.x, dungeon) != 0 && terse == 0 {
                ui.write_glyph_at(pos, crate::draw::item_glyph(o_type));
                output::refresh_in(ui);
            }
            continue;
        }
        break;
    }

    dungeon.objects.with_object_mut(id, |o| o.o_pos = pos);
    pos
}

/// Drops an item near its current position or discards it if no floor slot is available.
pub fn fall(
    id: ThingId,
    pr: bool,
    has_hit: &std::sync::atomic::AtomicU8,
    random: &mut Random,
    dungeon: &Dungeon,
    weap_info: &[ObjInfo],
) {
    fall_in(id, pr, has_hit, random, dungeon, &UI, weap_info);
}

fn fall_in(
    id: ThingId, pr: bool, has_hit: &std::sync::atomic::AtomicU8,
    random: &mut Random, dungeon: &Dungeon, ui: &UiState, weap_info: &[ObjInfo],
) {
    let Some(pos) = dungeon.objects.with_object(id, |o| o.o_pos) else {
        return;
    };

    if let Some(newpos) = fallpos(pos, random, dungeon) {
        // Objects render from the `lvl_obj` list; no glyph write needed.
        dungeon.objects.with_object_mut(id, |o| o.o_pos = newpos);

        if cansee(newpos.y, newpos.x, dungeon) != 0 {
            let glyph = dungeon.objects
                .with_object(id, |o| crate::draw::item_glyph(o.o_type))
                .unwrap_or(')');
            if let Some(mid) = dungeon.monster_map.at(newpos.y as usize, newpos.x as usize) {
                dungeon.monster_list.with_mut(mid, |t| {
                    if let crate::entity::player::Thing::Monster { data } = t {
                        data.t_oldch = glyph as u8;
                    }
                });
            } else {
                ui.write_glyph_at(newpos, glyph);
            }
        }

        dungeon.with_level_mut(|level| level.add_item(id));
        return;
    }

    if pr {
        if has_hit.load(Ordering::Relaxed) != 0 {
            output::endmsg_in(ui);
            has_hit.store(0, Ordering::Relaxed);
        }
        let name = dungeon.objects.with_object(id, |o| {
            if matches!(o.o_type, ItemType::Weapon(_)) {
                weap_info.get(o.o_which as usize).map_or("weapon", |info| info.oi_name)
            } else {
                "item"
            }
        }).unwrap_or("item");
        output::msg_str_in(ui, &format!("the {name} vanishes as it hits the ground"));
    }

    let _ = dungeon.objects.remove(id);
}

/// Initializes a weapon object with baseline damage, flags, and stack counts.
/// Stack-group IDs are allocated atomically from the supplied counter.
pub fn init_weapon(
    id: ThingId,
    which: i32,
    random: &mut Random,
    dungeon: &Dungeon,
    group: &std::sync::atomic::AtomicI32,
) {
    init_weapon_in(&dungeon.objects, id, which, random, group);
}

/// Initialize a weapon in the supplied arena using the shared template.
/// Stack-group IDs are allocated atomically from the supplied counter.
pub(crate) fn init_weapon_in(
    objects: &ThingArena,
    id: ThingId,
    which: i32,
    random: &mut Random,
    group: &std::sync::atomic::AtomicI32,
) {
    let Some(iwp) = INIT_DAM.get(which as usize).copied() else {
        return;
    };

    let many = iwp.iw_flags.contains(ObjectFlags::MANY);
    let (count, grp) = if which == DAGGER {
        (random.rnd(4) + 2, group.fetch_add(1, std::sync::atomic::Ordering::Relaxed))
    } else if many {
        (random.rnd(8) + 8, group.fetch_add(1, std::sync::atomic::Ordering::Relaxed))
    } else {
        (1, 0)
    };

    objects.with_object_mut(id, |o| {
        o.o_type = ItemType::Weapon(which);
        o.o_which = which;
        set_damage(&mut o.o_damage, iwp.iw_dam);
        set_damage(&mut o.o_hurldmg, iwp.iw_hrl);
        o.o_launch = iwp.iw_launch;
        o.o_flags = iwp.iw_flags;
        o.o_hplus = 0;
        o.o_dplus = 0;
        o.o_count = count;
        o.o_group = grp;
    });
}

/// Resolves thrown-weapon combat against the target tile.
///
/// `quiet` is shared atomically and may be updated by reentrant helpers.
pub fn hit_monster(
    y: i32,
    x: i32,
    id: ThingId,
    random: &mut Random,
    dungeon: &Dungeon,
    count: &std::sync::atomic::AtomicI32,
    quiet: &std::sync::atomic::AtomicI32,
    has_hit: &std::sync::atomic::AtomicU8,
    to_death: &std::sync::atomic::AtomicU8,
    kamikaze: &std::sync::atomic::AtomicU8,
    vf_hit: &std::sync::atomic::AtomicI32,
    fight_flush: &std::sync::atomic::AtomicU8,
    monsters: &std::sync::RwLock<[MonsterInfo; 26]>,
    weap_info: &[ObjInfo; 10],
    e_levels: &[i32; 21],
) -> i32 {
    let mp = IVec2 { x, y };
    fight(mp, Some(id), true as u8, random, dungeon, count, quiet, has_hit,
        to_death, kamikaze, vf_hit, fight_flush, monsters, weap_info, e_levels)
}

/// Formats signed enchantment numbers for armor and weapons.
pub fn num(n1: i32, n2: i32, obj_type: u8) -> String {
    if obj_type == WEAPON {
        format!("{:+},{:+}", n1, n2)
    } else {
        format!("{:+}", n1)
    }
}

/// Equips a selected weapon after validating curses and item type constraints.
///
/// Updates the supplied turn flag if selection fails.
pub fn wield(
    random: &mut Random,
    dungeon: &Dungeon,
    terse: u8,
    after: &std::sync::atomic::AtomicU8,
    again: u8,
    l_last_comm: Command,
    l_last_dir: Direction,
    l_last_pick: Option<ThingId>,
    last_comm: &crate::command_dispatch::CommandValue<Command>,
    last_dir: &crate::command_dispatch::CommandValue<Direction>,
    last_pick: &crate::command_dispatch::CommandValue<Option<ThingId>>,
    mpos: &std::sync::atomic::AtomicI32,
    msg_esc: &std::sync::atomic::AtomicU8,
    inv_describe: bool,
    arm_info: &[ObjInfo],
    pot_info: &[ObjInfo],
    ring_info: &[ObjInfo],
    scr_info: &[ObjInfo],
    weap_info: &[ObjInfo],
    ws_info: &[ObjInfo],
    max_stats: &std::sync::RwLock<Stats>,
) {
    // Track the previously wielded weapon by arena handle (pointer-free).
    let oweapon = dungeon.player.equipment().weapon_id();
    if let Some(id) = oweapon {
        if !dropcheck_id(id, random, dungeon, max_stats) {
            dungeon.player.set_weapon_id(oweapon);
            return;
        }
    }
    dungeon.player.set_weapon_id(oweapon);

    let Some(obj) = get_item_id("wield", ItemFilter::Category(ItemType::WEAPON), dungeon, after, again, l_last_comm, l_last_dir, l_last_pick, last_comm, last_dir, last_pick, mpos, msg_esc, terse, inv_describe, arm_info, pot_info, ring_info, scr_info, weap_info, ws_info).selected() else {
        after.store(0, std::sync::atomic::Ordering::Relaxed);
        return;
    };

    let is_armor = dungeon.objects
        .with_object(obj, |o| matches!(o.o_type, ItemType::Armor(_)))
        .unwrap_or(false);
    if is_armor {
        msg_str("you can't wield armor");
        after.store(0, std::sync::atomic::Ordering::Relaxed);
        return;
    }
    if is_current_id(obj) {
        after.store(0, std::sync::atomic::Ordering::Relaxed);
        return;
    }

    let sp = inv_name_id(obj, true, dungeon, inv_describe, arm_info, pot_info, ring_info, scr_info, weap_info, ws_info);
    dungeon.player.set_weapon_id(Some(obj));
    if terse == 0 {
        addmsg_str("you are now ");
    }
    let packch = dungeon.objects.with_object(obj, |o| o.o_packch).unwrap_or(0);
    msg_str(&format!("wielding {} ({})", sp, packch as char));
}

/// Chooses a nearby floor/passage cell to drop an item into, returning it (or
/// `None` when every neighbour is occupied or blocked).
pub fn fallpos(pos: IVec2, random: &mut Random, dungeon: &Dungeon) -> Option<IVec2> {
    let mut cnt = 0;
    let mut newpos = None;
    for y in (pos.y - 1)..=(pos.y + 1) {
        for x in (pos.x - 1)..=(pos.x + 1) {
            let h = hero(dungeon);
            if y == h.y && x == h.x {
                continue;
            }
            let ch = chat(y, x, dungeon);
            if ch == FLOOR || ch == PASSAGE {
                cnt += 1;
                if random.rnd(cnt) == 0 {
                    newpos = Some(IVec2 { x, y });
                }
            }
        }
    }
    newpos
}

#[cfg(test)]
mod tests {
    use super::{chat, hero, hit_monster, init_weapon_in, num, set_damage, MonsterInfo, ObjInfo, ThingId, BOW, DAGGER, WEAPON};
    use crate::dungeon::Dungeon;
    use crate::entity::player::{Thing, ThingObject};
    use crate::item::arena::ThingArena;
    use crate::item::item_type::ItemType;
    use crate::rnd::Random;
    use glam::IVec2;
    use std::sync::atomic::{AtomicI32, Ordering};

    #[test]
    fn weapon_stack_groups_use_independent_atomic_counters() {
        let objects = ThingArena::new();
        let group = AtomicI32::new(2);
        let other_group = AtomicI32::new(2);
        let mut random = crate::dungeon::DUNGEON.random.lock().unwrap();

        for counter in [&group, &other_group] {
            assert_eq!(counter.load(Ordering::Relaxed), 2);
            for (which, expected_group, counts) in [
                (BOW, 0, 1..=1),
                (DAGGER, 2, 2..=5),
                (BOW, 0, 1..=1),
                (3, 3, 8..=15),
                (BOW, 0, 1..=1),
            ] {
                let before = counter.load(Ordering::Relaxed);
                let id = objects.new_item_id();
                init_weapon_in(&objects, id, which, &mut random, counter);
                let (grp, count) = objects.with_object(id, |o| (o.o_group, o.o_count)).unwrap();
                assert_eq!(grp, expected_group);
                assert!(counts.contains(&count));
                assert_eq!(counter.load(Ordering::Relaxed), before + i32::from(expected_group != 0));
            }
        }
        assert_eq!(group.load(Ordering::Relaxed), 4);
        assert_eq!(other_group.load(Ordering::Relaxed), 4);
    }

    #[test]
    fn thrown_combat_exposes_all_entity_dependencies() {
        let _: fn(
            i32, i32, ThingId, &mut Random, &Dungeon,
            &std::sync::atomic::AtomicI32, &std::sync::atomic::AtomicI32,
            &std::sync::atomic::AtomicU8, &std::sync::atomic::AtomicU8,
            &std::sync::atomic::AtomicU8, &std::sync::atomic::AtomicI32, &std::sync::atomic::AtomicU8,
            &std::sync::RwLock<[MonsterInfo; 26]>, &[ObjInfo; 10], &[i32; 21],
        ) -> i32 = hit_monster;
    }

    #[test]
    fn projectile_terrain_reads_only_the_supplied_dungeon() {
        let dungeon = Dungeon::empty();
        let other = Dungeon::empty();
        let pos = IVec2::new(4, 4);
        let item = dungeon.objects.insert(Thing::object(ThingObject {
            o_type: ItemType::Food,
            o_pos: pos,
            ..ThingObject::default()
        }));
        dungeon.with_level_mut(|level| level.add_item(item));

        {
            assert_eq!(chat(pos.y, pos.x, &dungeon), b':' as i32);
            assert_eq!(chat(pos.y, pos.x, &other), b' ' as i32);
        }
    }

    #[test]
    fn enchantment_numbers_preserve_signs_and_weapon_pairs() {
        assert_eq!(num(2, -3, WEAPON), "+2,-3");
        assert_eq!(num(0, 0, WEAPON), "+0,+0");
        assert_eq!(num(-2, 9, 0), "-2");
    }

    #[test]
    fn damage_copy_clears_old_bytes_and_truncates_long_specs() {
        let mut damage = [b'x'; 8];
        set_damage(&mut damage, b"2x4\0");
        assert_eq!(&damage, b"2x4\0\0\0\0\0");
        set_damage(&mut damage, b"123456789");
        assert_eq!(&damage, b"12345678");
        set_damage(&mut damage, b"");
        assert_eq!(damage, [0; 8]);
    }

    #[test]
    fn hero_reads_the_supplied_dungeon() {
        let dungeon = Dungeon::empty();
        assert_eq!(hero(&dungeon), dungeon.player.pos());
    }

}
