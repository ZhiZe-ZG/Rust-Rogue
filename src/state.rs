//! Portable Rogue save-state code, now serialized as RON.
//!
//! This module used to be a byte-for-byte port of the legacy C `state.c`
//! binary serializer, complete with raw pointers, endian-swapping primitives
//! and `RSID_*` markers. It has been rewritten to store the whole game state
//! as [RON] (Rust Object Notation), a human-readable self-describing format.
//!
//! The engine's live state is still held in process-wide safe owners
//! (`DUNGEON.player`, `Dungeon::monster_list`,
//! `Dungeon::monster_map`, [`crate::dungeon::DUNGEON`], the item
//! arena and command state). This module snapshots that
//! state into plain value types, and rebuilds it on restore. Pointers between
//! things (intrusive list links, chase targets, equipment slots) are encoded as
//! indices/ids so the on-disk form contains no addresses.
//!
//! [RON]: https://github.com/ron-rs/ron

use crate::command::Command;
use crate::direction::Direction;
use glam::IVec2;
use serde::{Deserialize, Serialize};
use std::io::{Read, Write};
use std::sync::atomic::Ordering;

use crate::daemon::CDelayedAction;
use crate::entity::monsters::MonsterType;
use crate::entity::player::{MonsterFlags, Stats, Thing, ThingObject};
use crate::dungeon::{Dungeon, DUNGEON};
use crate::ui::terminal::{UiState, UI};
use crate::game::MonsterId;
use crate::item::arena::ThingId;
use crate::level::{LevelFlags, PassageLinks, RoomGraph};
use crate::structure::{Passage, Room, Structure};


// ─── Snapshot value types ────────────────────────────────────────────────────

/// A chase destination, encoded as an index instead of a raw pointer.
///
/// Mirrors the legacy `(listid, index)` scheme used by `state.c`.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Serialize, Deserialize)]
pub enum DestRef {
    /// No chase target.
    None,
    /// Chasing the hero (position read live from `DUNGEON.player`).
    Hero,
    /// Chasing the monster at this index in the monster list.
    Monster(usize),
    /// Chasing the floor item at this index in the level's item list.
    Object(usize),
    /// Heading for the gold stash of this room index.
    RoomGold(usize),
}

/// A monster/actor [`Thing`] without any pointers.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct MonsterSnapshot {
    pub t_pos: IVec2,
    pub t_turn: bool,
    pub t_type: Option<MonsterType>,
    pub t_disguise: u8,
    pub t_oldch: u8,
    pub t_dest: DestRef,
    pub t_flags: MonsterFlags,
    pub t_stats: Stats,
    pub t_room: Option<usize>,
    /// Items carried in the monster's pack, head first.
    pub t_pack: Vec<ThingObject>,
    /// Deferred chase-target index (resolved after every monster exists).
    #[serde(default)]
    pub t_reserved: i32,
}

/// The player's equipped items, encoded as indices into the player's pack.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct EquipmentSnapshot {
    pub armor: Option<usize>,
    pub left_ring: Option<usize>,
    pub right_ring: Option<usize>,
    pub weapon: Option<usize>,
    pub last_pick: Option<usize>,
    pub l_last_pick: Option<usize>,
}

/// The mutable parts of the current dungeon level.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct LevelSnapshot {
    pub depth: i32,
    pub stairs: IVec2,
    pub rooms: Vec<Room>,
    pub room_graph: RoomGraph,
    pub passages: Vec<Passage>,
    pub map: Structure,
    pub flags: LevelFlags,
    pub passage_links: Vec<PassageLinks>,
    /// Floor items, head first.
    pub items: Vec<ThingObject>,
    /// Per-cell monster occupancy as `(y, x, monster_index)`.
    pub monster_cells: Vec<(usize, usize, usize)>,
    /// Legacy per-room gold coordinates, retained for save compatibility.
    pub room_gold: Vec<IVec2>,
}

/// The mutable `oi_guess`/`oi_know` state of one object-info table entry.
#[derive(Clone, Debug, Default, Serialize, Deserialize)]
pub struct ObjInfoState {
    pub guess: Option<String>,
    pub know: bool,
}

/// The full serialized game state.
#[derive(Clone, Debug, Serialize, Deserialize)]
pub struct GameSnapshot {
    // ── boolean/char flags ──────────────────────────────────────────────
    pub after: bool,
    pub again: bool,
    pub seenstairs: bool,
    pub amulet: bool,
    pub door_stop: bool,
    pub fight_flush: bool,
    pub firstmove: bool,
    /// Compatibility-only legacy state; ignored on restore.
    #[serde(default)]
    pub got_ltc: bool,
    pub has_hit: bool,
    #[serde(default)]
    pub in_shell: bool,
    /// Compatibility-only scratch fields: accepted but never restored.
    #[serde(default)]
    pub inv_describe: bool,
    pub jump: bool,
    pub kamikaze: bool,
    pub lower_msg: bool,
    pub move_on: bool,
    pub msg_esc: bool,
    pub passgo: bool,
    pub playing: bool,
    #[serde(default)]
    pub q_comm: bool,
    pub running: bool,
    pub save_msg: bool,
    pub see_floor: bool,
    pub stat_msg: bool,
    pub terse: bool,
    pub to_death: bool,
    pub tombstone: bool,
    pub wizard: i32,
    pub pack_used: [u8; 26],
    #[serde(default)]
    pub dir_ch: Direction,
    pub runch: Direction,
    #[serde(default)]
    pub take: u8,

    // ── strings / string tables ─────────────────────────────────────────
    pub file_name: String,
    pub huh: String,
    pub prbuf: String,
    pub release: String,
    pub whoami: String,
    pub fruit: String,
    pub home: String,
    pub scroll_names: Vec<String>,
    /// Retained for save compatibility; restoration ignores these fixed names.
    #[serde(default)]
    pub inv_t_names: Vec<String>,
    /// Retained for save compatibility; restoration ignores these fixed names.
    #[serde(default)]
    pub trap_names: Vec<String>,
    pub p_colors: Vec<String>,
    pub r_stones: Vec<String>,
    pub ws_type: Vec<String>,
    pub ws_made: Vec<String>,

    // ── numeric globals ─────────────────────────────────────────────────
    #[serde(default)]
    pub orig_dsusp: i32,
    pub l_last_comm: Command,
    pub l_last_dir: Direction,
    pub last_comm: Command,
    pub last_dir: Direction,
    #[serde(default)]
    pub n_objs: i32,
    pub ntraps: i32,
    pub hungry_state: i32,
    pub inpack: i32,
    pub inv_type: i32,
    pub max_level: i32,
    pub mpos: i32,
    pub no_food: i32,
    /// Retained for save compatibility; restoration uses the fixed armor table.
    #[serde(default)]
    pub a_class: Vec<i32>,
    pub count: i32,
    // Optional for compatibility with saves predating command-state ownership.
    #[serde(default)]
    pub repeat_command: Option<Command>,
    #[serde(default)]
    pub run_command: Option<Command>,
    #[serde(default)]
    pub new_count: bool,
    pub food_left: i32,
    #[serde(default = "default_lastscore")]
    pub lastscore: i32,
    pub no_command: i32,
    pub no_move: i32,
    pub purse: i32,
    pub quiet: i32,
    pub vf_hit: i32,
    pub seed: i32,
    /// Retained for save compatibility; restoration uses fixed thresholds.
    #[serde(default)]
    pub e_levels: Vec<i32>,
    #[serde(default)]
    pub delta: IVec2,
    pub oldpos: IVec2,

    // ── tables that gameplay mutates in place ───────────────────────────
    pub monster_stats: Vec<Stats>,
    pub arm_info: Vec<ObjInfoState>,
    pub pot_info: Vec<ObjInfoState>,
    pub ring_info: Vec<ObjInfoState>,
    pub scr_info: Vec<ObjInfoState>,
    pub weap_info: Vec<ObjInfoState>,
    pub ws_info: Vec<ObjInfoState>,
    pub things: Vec<ObjInfoState>,

    // ── delayed actions ─────────────────────────────────────────────────
    pub daemons: Vec<CDelayedAction>,

    // ── player, level and misc game state ───────────────────────────────
    pub player: MonsterSnapshot,
    /// The live monster list, in traversal order.
    pub monsters: Vec<MonsterSnapshot>,
    pub player_pack: Vec<ThingObject>,
    pub equipment: EquipmentSnapshot,
    pub level: LevelSnapshot,
    pub max_stats: Stats,
    pub oldrp: Option<usize>,
    pub between: i32,
    pub group: i32,
    #[serde(default)]
    pub nh: IVec2,
}

fn default_lastscore() -> i32 {
    -1
}

// ─── Pointer-free helpers ────────────────────────────────────────────────────

fn level_item_ids(dungeon: &Dungeon) -> Vec<ThingId> {
    dungeon.with_level(|level| {
        level.items.iter().copied()
            .filter(|&id| dungeon.objects.contains(id))
            .collect()
    })
}

/// Collect the objects behind a list of pack handles into `Vec<ThingObject>`,
/// head first.
fn collect_objects(dungeon: &Dungeon, ids: &[ThingId]) -> Vec<ThingObject> {
    ids.iter()
        .filter_map(|&id| {
            dungeon.objects
                .with(id, |t| match t {
                    Thing::Object { data, .. } => Some(data.clone()),
                    Thing::Monster { .. } => None,
                })
                .flatten()
        })
        .collect()
}

/// Allocate objects for `items` (head = index 0) and return their handles.
fn build_object_list(dungeon: &Dungeon, items: &[ThingObject]) -> Vec<ThingId> {
    items
        .iter()
        .map(|data| {
            let id = dungeon.objects.new_item_id();
            let _ = dungeon.objects.with_mut(id, |t| {
                if let Thing::Object { data: slot, .. } = t {
                    *slot = data.clone();
                }
            });
            id
        })
        .collect()
}

/// Index of the object handle `target` within the pack `pack`, or `None`.
fn list_index_of_id(pack: &[ThingId], target: Option<ThingId>) -> Option<usize> {
    let target = target?;
    pack.iter().position(|&id| id == target)
}

/// Snapshot the fields of an actor (monster or the hero) into a
/// pointer-free [`MonsterSnapshot`], resolving any live [`DestRef`] handle into
/// the index-based, address-free form. `level_items` is the live floor-item
/// handle list, head first (used to resolve object chase targets).
fn snapshot_actor(
    dungeon: &Dungeon,
    pos: IVec2,
    turn: bool,
    typ: Option<MonsterType>,
    disguise: u8,
    oldch: u8,
    dest_ref: crate::entity::player::DestRef,
    flags: MonsterFlags,
    stats: Stats,
    room: Option<usize>,
    pack: &[ThingId],
    reserved: i32,
    level_items: &[ThingId],
) -> MonsterSnapshot {
    let dest = match dest_ref {
        crate::entity::player::DestRef::None => DestRef::None,
        crate::entity::player::DestRef::Hero => DestRef::Hero,
        crate::entity::player::DestRef::Monster(id) => {
            DestRef::Monster(dungeon.monster_list.position(id).unwrap_or(usize::MAX))
        }
        crate::entity::player::DestRef::Object(id) => DestRef::Object(
            level_items
                .iter()
                .position(|&o| o == id)
                .unwrap_or(usize::MAX),
        ),
        crate::entity::player::DestRef::RoomGold(r) => DestRef::RoomGold(r),
    };

    MonsterSnapshot {
        t_pos: pos,
        t_turn: turn,
        t_type: typ,
        t_disguise: disguise,
        t_oldch: oldch,
        t_dest: dest,
        t_flags: flags,
        t_stats: stats,
        t_room: room,
        t_pack: collect_objects(dungeon, pack),
        t_reserved: reserved,
    }
}

/// Snapshot a live monster `id` into a pointer-free [`MonsterSnapshot`].
fn snapshot_monster(dungeon: &Dungeon, id: MonsterId, level_items: &[ThingId]) -> Option<MonsterSnapshot> {
    dungeon.monster_list
        .with(id, |t| match t {
            Thing::Monster { data } => Some(snapshot_actor(
                dungeon,
                data.t_pos,
                data.t_turn,
                data.t_type,
                data.t_disguise,
                data.t_oldch,
                data.t_dest,
                data.t_flags,
                data.t_stats,
                data.t_room,
                &data.t_pack,
                data.t_reserved,
                level_items,
            )),
            Thing::Object { .. } => None,
        })
        .flatten()
}

// ─── Save ────────────────────────────────────────────────────────────────────

/// Builds the full [`GameSnapshot`] from the supplied dungeon and UI.
pub(crate) fn build_snapshot(dungeon: &Dungeon, ui: &UiState) -> GameSnapshot {
    use crate::game::globals::*;

    // Player actor snapshot (without its pack, which is captured separately).
    let hero_pack = dungeon.player.pack();
    let level_items = level_item_ids(dungeon);

    let mut player = dungeon.player.with_monster(|data| {
        snapshot_actor(
            dungeon,
            data.t_pos,
            data.t_turn,
            data.t_type,
            data.t_disguise,
            data.t_oldch,
            data.t_dest,
            data.t_flags,
            data.t_stats,
            data.t_room,
            &data.t_pack,
            data.t_reserved,
            &level_items,
        )
    });
    player.t_pack = Vec::new();

    let monster_snaps: Vec<MonsterSnapshot> = dungeon.monster_list
        .ids()
        .into_iter()
        .filter_map(|id| snapshot_monster(dungeon, id, &level_items))
        .collect();

    let player_pack = collect_objects(dungeon, &hero_pack);
    let eq = dungeon.player.equipment();
    let equipment = EquipmentSnapshot {
        armor: list_index_of_id(&hero_pack, eq.armor_id()),
        left_ring: list_index_of_id(&hero_pack, eq.left_ring_id()),
        right_ring: list_index_of_id(&hero_pack, eq.right_ring_id()),
        weapon: list_index_of_id(&hero_pack, eq.weapon_id()),
        last_pick: list_index_of_id(&hero_pack, dungeon.command_state.last_pick.get()),
        l_last_pick: list_index_of_id(&hero_pack, dungeon.command_state.l_last_pick.get()),
    };

    // Level snapshot.
    let level = dungeon.with_level(|lvl| {
        let mut monster_cells = Vec::new();
        for y in 0..crate::config::GameConfig::LEVEL_HEIGHT {
            for x in 0..crate::config::GameConfig::LEVEL_WIDTH {
                if let Some(id) = dungeon.monster_map.at(y, x) {
                    if let Some(pos) = dungeon.monster_list.position(id) {
                        monster_cells.push((y, x, pos));
                    }
                }
            }
        }

        LevelSnapshot {
            depth: lvl.depth,
            stairs: lvl.stairs,
            rooms: lvl.rooms.clone(),
            room_graph: lvl.room_graph.clone(),
            passages: lvl.passages.clone(),
            map: lvl.map.clone(),
            flags: lvl.flags.clone(),
            passage_links: lvl.passage_links.clone(),
            items: level_items
                .iter()
                .filter_map(|&id| {
                    dungeon.objects
                        .with(id, |t| match t {
                            Thing::Object { data, .. } => Some(data.clone()),
                            Thing::Monster { .. } => None,
                        })
                        .flatten()
                })
                .collect(),
            monster_cells,
            room_gold: lvl.rooms.iter().map(|room| room.gold).collect(),
        }
    });

    // Monster table stats (mutated in place by combat/wizard code).
    let mut monster_stats = Vec::new();
    for m in dungeon.monster_info.read().unwrap().iter() {
        monster_stats.push(m.m_stats);
    }

    let obj_states = |table: &[ObjInfo]| -> Vec<ObjInfoState> {
        table
            .iter()
            .map(|info| ObjInfoState {
                guess: info.oi_guess.clone(),
                know: info.oi_know,
            })
            .collect()
    };

    let daemons: Vec<CDelayedAction> = dungeon.scheduler.snapshot().to_vec();
    let (oldpos, oldrp) = dungeon.lamp_history.get();

    GameSnapshot {
        after: dungeon.command_state.after.load(Ordering::Relaxed) != 0,
        again: dungeon.command_state.again.load(Ordering::Relaxed) != 0,
        seenstairs: dungeon.seen_stairs(),
        amulet: dungeon.has_amulet(),
        door_stop: dungeon.command_state.door_stop.load(Ordering::Relaxed) != 0,
        fight_flush: dungeon.fight_flush(),
        firstmove: dungeon.command_state.firstmove.load(Ordering::Relaxed) != 0,
        got_ltc: false,
        has_hit: dungeon.command_state.has_hit.load(Ordering::Relaxed) != 0,
        in_shell: false,
        inv_describe: true,
        jump: dungeon.jump(),
        kamikaze: dungeon.command_state.kamikaze.load(Ordering::Relaxed) != 0,
        lower_msg: ui.lower_msg_enabled(),
        move_on: dungeon.command_state.move_on.get(),
        msg_esc: ui.msg_esc_enabled(),
        passgo: dungeon.passgo(),
        playing: dungeon.playing(),
        q_comm: false,
        running: dungeon.command_state.running.load(Ordering::Relaxed) != 0,
        save_msg: ui.save_msg_enabled(),
        see_floor: dungeon.see_floor(),
        stat_msg: ui.stat_msg_enabled(),
        terse: terse != 0,
        to_death: dungeon.command_state.to_death.load(Ordering::Relaxed) != 0,
        tombstone: dungeon.tombstone(),
        wizard: dungeon.wizard_mode(),
        pack_used: *dungeon.player.pack_used.lock().unwrap_or_else(|poison| poison.into_inner()),
        dir_ch: Direction::None,
        runch: dungeon.command_state.runch.get(),
        take: 0,

        file_name: dungeon.file_name(),
        huh: ui.huh_string(),
        prbuf: ui.prbuf(),
        release: dungeon.release(),
        whoami: dungeon.whoami(),
        fruit: dungeon.fruit(),
        home: dungeon.home(),
        scroll_names: dungeon.scroll_names(),
        inv_t_names: crate::game::globals::inv_t_names(),
        trap_names: crate::game::globals::trap_names(),
        p_colors: dungeon.p_colors().iter().map(|c| (*c).to_string()).collect(),
        r_stones: dungeon.r_stones().iter().map(|c| (*c).to_string()).collect(),
        ws_type: dungeon.ws_type().iter().map(|c| (*c).to_string()).collect(),
        ws_made: dungeon.ws_made().iter().map(|c| (*c).to_string()).collect(),

        orig_dsusp: 0,
        l_last_comm: dungeon.command_state.l_last_comm.get(),
        l_last_dir: dungeon.command_state.l_last_dir.get(),
        last_comm: dungeon.command_state.last_comm.get(),
        last_dir: dungeon.command_state.last_dir.get(),
        n_objs: 0,
        ntraps: dungeon.ntraps(),
        hungry_state: dungeon.player.hungry_state.load(Ordering::Relaxed),
        inpack: dungeon.player.inpack.load(Ordering::Relaxed),
        inv_type: dungeon.inventory_display_index(),
        max_level: dungeon.max_depth(),
        mpos: ui.get_mpos(),
        no_food: dungeon.no_food(),
        a_class: a_class.to_vec(),
        count: dungeon.command_state.count.load(Ordering::Relaxed),
        repeat_command: Some(dungeon.command_state.repeat_command.get()),
        run_command: Some(dungeon.command_state.run_command.get()),
        new_count: dungeon.command_state.new_count.get(),
        food_left: dungeon.player.food_left.load(Ordering::Relaxed),
        lastscore: -1,
        no_command: dungeon.command_state.no_command.load(Ordering::Relaxed),
        no_move: dungeon.command_state.no_move.load(Ordering::Relaxed),
        purse: dungeon.player.purse.load(Ordering::Relaxed),
        quiet: dungeon.player.quiet.load(Ordering::Relaxed),
        vf_hit: dungeon.command_state.vf_hit.load(Ordering::Relaxed),
        seed: dungeon.seed_metadata(),
        e_levels: e_levels.to_vec(),
        delta: IVec2::ZERO,
        oldpos,

        monster_stats,
        arm_info: obj_states(&dungeon.arm_info.read().unwrap()[..]),
        pot_info: obj_states(&dungeon.pot_info.read().unwrap()[..]),
        ring_info: obj_states(&dungeon.ring_info.read().unwrap()[..]),
        scr_info: obj_states(&dungeon.scr_info.read().unwrap()[..]),
        weap_info: obj_states(&dungeon.weap_info.read().unwrap()[..]),
        ws_info: obj_states(&dungeon.ws_info.read().unwrap()[..]),
        things: obj_states(&dungeon.things.read().unwrap()[..]),

        daemons,

        player,
        monsters: monster_snaps,
        player_pack,
        equipment,
        level,
        max_stats: dungeon.player.max_stats(),
        oldrp,
        between: dungeon.scheduler.between(),
        group: dungeon.group.load(Ordering::Relaxed),
        nh: IVec2::ZERO,
    }
}

/// Serializes the whole game state into `out` as RON.
pub fn rs_save_file(out: &mut dyn Write) -> std::io::Result<()> {
    save_dungeon(out, &DUNGEON, &UI)
}

pub(crate) fn save_dungeon(out: &mut dyn Write, dungeon: &Dungeon, ui: &UiState) -> std::io::Result<()> {
    write_snapshot(out, &build_snapshot(dungeon, ui))
}

pub(crate) fn write_snapshot(out: &mut dyn Write, snapshot: &GameSnapshot) -> std::io::Result<()> {
    let pretty = ron::ser::PrettyConfig::default();
    let text = ron::ser::to_string_pretty(snapshot, pretty)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::Other, e))?;
    out.write_all(text.as_bytes())?;
    Ok(())
}

// ─── Restore ─────────────────────────────────────────────────────────────────

/// Restores the whole game state from the RON document in `input`.
pub fn rs_restore_file(input: &mut dyn Read) -> std::io::Result<()> {
    restore_dungeon(input, &DUNGEON, &UI)
}

pub(crate) fn restore_dungeon(input: &mut dyn Read, dungeon: &Dungeon, ui: &UiState) -> std::io::Result<()> {
    apply_snapshot(dungeon, ui, read_snapshot(input)?);
    Ok(())
}

pub(crate) fn read_snapshot(input: &mut dyn Read) -> std::io::Result<GameSnapshot> {
    let mut text = String::new();
    input.read_to_string(&mut text)?;
    ron::de::from_str(&text)
        .map_err(|e| std::io::Error::new(std::io::ErrorKind::InvalidData, e))
}

/// Resolve an `Option<usize>` pack index against the rebuilt pack handles,
/// returning the arena handle (or `None`).
fn resolve_id(pack: &[ThingId], index: Option<usize>) -> Option<ThingId> {
    pack.get(index?).copied()
}

/// Writes a `&'static str` table entry from a saved string, using `lookup` to
/// map back to a canonical `'static` literal (`""` when unknown).
fn resolve_static_str<'a>(value: &str, table: &'a [&'a str]) -> &'a str {
    table.iter().find(|&&c| c == value).copied().unwrap_or("")
}

/// Applies a restored [`GameSnapshot`] to the supplied dungeon and UI.
pub(crate) fn apply_snapshot(dungeon: &Dungeon, ui: &UiState, s: GameSnapshot) {
    use crate::game::globals::*;

    dungeon.visibility_generation.store(u64::MAX, Ordering::Relaxed);
    dungeon.clear_run_end();

    // ── boolean/char flags ──────────────────────────────────────────────
    dungeon.command_state.after.store(s.after as u8, Ordering::Relaxed);
    dungeon.command_state.again.store(s.again as u8, Ordering::Relaxed);
    dungeon.set_seen_stairs(s.seenstairs);
    dungeon.set_amulet(s.amulet);
    dungeon.command_state.door_stop.store(s.door_stop as u8, Ordering::Relaxed);
    dungeon.set_fight_flush(s.fight_flush);
    dungeon.command_state.firstmove.store(s.firstmove as u8, Ordering::Relaxed);
    dungeon.command_state.has_hit.store(s.has_hit as u8, Ordering::Relaxed);
    dungeon.set_jump(s.jump);
    dungeon.command_state.kamikaze.store(s.kamikaze as u8, Ordering::Relaxed);
    ui.lower_msg.store(s.lower_msg as u8, Ordering::Relaxed);
    dungeon.command_state.move_on.set(s.move_on);
    ui.msg_esc.store(s.msg_esc as u8, Ordering::Relaxed);
    dungeon.set_passgo(s.passgo);
    dungeon.set_playing(s.playing);
    dungeon.command_state.running.store(s.running as u8, Ordering::Relaxed);
    ui.save_msg.store(s.save_msg as u8, Ordering::Relaxed);
    dungeon.set_see_floor(s.see_floor);
    ui.stat_msg.store(s.stat_msg as u8, Ordering::Relaxed);
    // Keep the serialized terse field for compatibility, but output is now
    // fixed to verbose by the compile-time constant.
    dungeon.command_state.to_death.store(s.to_death as u8, Ordering::Relaxed);
    dungeon.set_tombstone(s.tombstone);
    dungeon.set_wizard_mode(s.wizard);
    *dungeon.player.pack_used.lock().unwrap_or_else(|poison| poison.into_inner()) = s.pack_used;
    dungeon.command_state.runch.set(s.runch);

    // ── strings / string tables ─────────────────────────────────────────
    dungeon.set_file_name(s.file_name);
    ui.set_huh_string(&s.huh);
    ui.set_prbuf(s.prbuf);
    dungeon.set_release(s.release);
    dungeon.set_whoami(s.whoami);
    dungeon.set_fruit(s.fruit);
    dungeon.set_home(s.home);
    dungeon.set_scroll_names(s.scroll_names);
    // Legacy inv_t_names and trap_names cannot override the fixed tables.
    let mut colors = [""; 14];
    for (i, name) in s.p_colors.iter().enumerate() {
        if i < colors.len() {
            colors[i] = resolve_static_str(name, &crate::colors::POTION_COLORS);
        }
    }
    dungeon.set_p_colors(colors);
    let mut stones = [""; 14];
    for (i, name) in s.r_stones.iter().enumerate() {
        if i < stones.len() {
            stones[i] = crate::init::stones
                .iter()
                .find(|st| st.st_name == name)
                .map(|st| st.st_name)
                .unwrap_or("");
        }
    }
    dungeon.set_r_stones(stones);
    let mut kinds = [""; 14];
    for (i, name) in s.ws_type.iter().enumerate() {
        if i < kinds.len() {
            kinds[i] = if name == "staff" { "staff" } else { "wand" };
        }
    }
    let mut materials = [""; 14];
    for (i, name) in s.ws_made.iter().enumerate() {
        if i < materials.len() {
            materials[i] = if kinds[i] == "staff" {
                crate::init::wood
                    .iter()
                    .find(|w| **w == *name)
                    .copied()
                    .unwrap_or("")
            } else {
                crate::init::metal
                    .iter()
                    .find(|m| **m == *name)
                    .copied()
                    .unwrap_or("")
            };
        }
    }
    dungeon.set_ws_type(kinds);
    dungeon.set_ws_made(materials);

    // ── numeric globals ─────────────────────────────────────────────────
    dungeon.command_state.l_last_comm.set(s.l_last_comm);
    dungeon.command_state.l_last_dir.set(s.l_last_dir);
    dungeon.command_state.last_comm.set(s.last_comm);
    dungeon.command_state.last_dir.set(s.last_dir);
    dungeon.set_ntraps(s.ntraps);
    dungeon.player.hungry_state.store(s.hungry_state, Ordering::Relaxed);
    dungeon.player.inpack.store(s.inpack, Ordering::Relaxed);
    dungeon.set_inventory_display_index(s.inv_type);
    dungeon.set_max_depth(s.max_level);
    ui.set_mpos(s.mpos);
    dungeon.set_no_food(s.no_food);
    // Legacy a_class and e_levels cannot override the fixed game rules.
    dungeon.command_state.count.store(s.count, Ordering::Relaxed);
    dungeon.command_state.repeat_command.set(s.repeat_command.unwrap_or(Command::UnknownKey));
    dungeon.command_state.run_command.set(s.run_command.unwrap_or(Command::UnknownKey));
    dungeon.command_state.new_count.set(s.new_count);
    // Older saves did not retain the command paired with a repeat count.
    if s.repeat_command.is_none() {
        dungeon.command_state.count.store(0, Ordering::Relaxed);
    }
    dungeon.player.food_left.store(s.food_left, Ordering::Relaxed);
    dungeon.command_state.no_command.store(s.no_command, Ordering::Relaxed);
    dungeon.command_state.no_move.store(s.no_move, Ordering::Relaxed);
    dungeon.player.purse.store(s.purse, Ordering::Relaxed);
    dungeon.player.quiet.store(s.quiet, Ordering::Relaxed);
    dungeon.command_state.vf_hit.store(s.vf_hit, Ordering::Relaxed);
    dungeon.set_seed_metadata(s.seed);
    dungeon.lamp_history.set(s.oldpos, s.oldrp);

    // ── in-place tables ─────────────────────────────────────────────────
    for (monster, stats) in dungeon.monster_info.write().unwrap().iter_mut().zip(&s.monster_stats) {
        monster.m_stats = *stats;
    }
    let apply_obj = |table: &mut [ObjInfo], states: &[ObjInfoState]| {
        for (i, st) in states.iter().enumerate() {
            if i < table.len() {
                table[i].oi_guess = st.guess.clone();
                table[i].oi_know = st.know;
            }
        }
    };
    apply_obj(&mut dungeon.arm_info.write().unwrap()[..], &s.arm_info);
    apply_obj(&mut dungeon.pot_info.write().unwrap()[..], &s.pot_info);
    apply_obj(&mut dungeon.ring_info.write().unwrap()[..], &s.ring_info);
    apply_obj(&mut dungeon.scr_info.write().unwrap()[..], &s.scr_info);
    apply_obj(&mut dungeon.weap_info.write().unwrap()[..], &s.weap_info);
    apply_obj(&mut dungeon.ws_info.write().unwrap()[..], &s.ws_info);
    apply_obj(&mut dungeon.things.write().unwrap()[..], &s.things);

    // ── daemons ─────────────────────────────────────────────────────────
    dungeon.scheduler.restore(&s.daemons);

    // ── level ───────────────────────────────────────────────────────────
    dungeon.clear_items();
    for item in dungeon.player.pack() {
        dungeon.objects.remove(item);
    }
    for monster in dungeon.monster_list.ids() {
        crate::entity::player::free_pack_id(monster, dungeon);
    }
    dungeon.monster_list.clear();
    dungeon.monster_map.clear();

    dungeon.with_level_mut(|lvl| {
        lvl.depth = s.level.depth;
        lvl.stairs = s.level.stairs;
        lvl.rooms = s.level.rooms.clone();
        // Older saves can carry a separate chase coordinate. Prefer the room's
        // recorded position, since the old mirror could contain zero for live gold.
        for (room, &legacy_gold) in lvl.rooms.iter_mut().zip(&s.level.room_gold) {
            if room.gold == IVec2::ZERO {
                room.gold = legacy_gold;
            }
        }
        lvl.room_graph = s.level.room_graph.clone();
        lvl.passages = s.level.passages.clone();
        lvl.map = s.level.map.clone();
        lvl.flags = s.level.flags.clone();
        lvl.passage_links = s.level.passage_links.clone();
        lvl.items = s
            .level
            .items
            .iter()
            .map(|data| {
                let item = dungeon.objects.new_item_id();
                let _ = dungeon.objects.with_mut(item, |t| {
                    if let Thing::Object { data: slot, .. } = t {
                        *slot = data.clone();
                    }
                });
                item
            })
            .collect();
    });
    dungeon.set_current_depth(s.level.depth);

    // ── monsters ────────────────────────────────────────────────────────
    let mut monster_ids: Vec<MonsterId> = Vec::new();
    for snap in &s.monsters {
        let id = dungeon.monster_list.spawn_actor();
        dungeon.monster_list.with_mut(id, |t| {
            if let Thing::Monster { data } = t {
                data.t_pos = snap.t_pos;
                data.t_turn = snap.t_turn;
                data.t_type = snap.t_type;
                data.t_disguise = snap.t_disguise;
                data.t_oldch = snap.t_oldch;
                data.t_flags = snap.t_flags;
                data.t_stats = snap.t_stats;
                data.t_room = snap.t_room;
                data.t_dest = crate::entity::player::DestRef::None;
            }
        });
        let pack = build_object_list(dungeon, &snap.t_pack);
        crate::entity::player::set_monster_pack(id, pack, dungeon);
        monster_ids.push(id);
    }

    // Monster occupancy.
    for &(y, x, idx) in &s.level.monster_cells {
        if let Some(&id) = monster_ids.get(idx) {
            dungeon.monster_map.set(y, x, Some(id));
        }
    }

    // Resolve object, monster and room-gold chase targets to live handles now
    // that everything exists.
    let item_ids = level_item_ids(dungeon);
    for (i, snap) in s.monsters.iter().enumerate() {
        let id = monster_ids[i];
        let live = match snap.t_dest {
            DestRef::None => crate::entity::player::DestRef::None,
            DestRef::Hero => crate::entity::player::DestRef::Hero,
            DestRef::Object(j) => item_ids.get(j).copied().map_or(
                crate::entity::player::DestRef::None,
                crate::entity::player::DestRef::Object,
            ),
            DestRef::RoomGold(j) => crate::entity::player::DestRef::RoomGold(j),
            DestRef::Monster(j) => monster_ids.get(j).copied().map_or(
                crate::entity::player::DestRef::None,
                crate::entity::player::DestRef::Monster,
            ),
        };
        crate::entity::player::set_monster_dest(id, live, dungeon);
    }

    // ── player ──────────────────────────────────────────────────────────
    dungeon.player.with_monster_mut(|data| {
        data.t_pos = s.player.t_pos;
        data.t_turn = s.player.t_turn;
        data.t_type = s.player.t_type;
        data.t_disguise = s.player.t_disguise;
        data.t_oldch = s.player.t_oldch;
        data.t_flags = s.player.t_flags;
        data.t_stats = s.player.t_stats;
        data.t_room = s.player.t_room;
        data.t_dest = crate::entity::player::DestRef::None;
    });
    let player_pack = build_object_list(dungeon, &s.player_pack);
    dungeon.player.set_pack(player_pack.clone());
    dungeon.player.set_weapon_id(None);
    dungeon.player.set_armor_id(None);
    dungeon.player.set_left_ring_id(None);
    dungeon.player.set_right_ring_id(None);

    dungeon.player.set_armor_id(resolve_id(&player_pack, s.equipment.armor));
    dungeon.player.set_left_ring_id(resolve_id(&player_pack, s.equipment.left_ring));
    dungeon.player.set_right_ring_id(resolve_id(&player_pack, s.equipment.right_ring));
    dungeon.player.set_weapon_id(resolve_id(&player_pack, s.equipment.weapon));
    dungeon.command_state.last_pick.set(resolve_id(&player_pack, s.equipment.last_pick));
    dungeon.command_state.l_last_pick.set(resolve_id(&player_pack, s.equipment.l_last_pick));

    // ── misc ────────────────────────────────────────────────────────────
    dungeon.player.set_max_stats(s.max_stats);
    dungeon.scheduler.set_between(s.between);
    dungeon.group.store(s.group, Ordering::Relaxed);
}

#[cfg(test)]
mod tests {
    #[test]
    fn restore_reconciles_legacy_room_gold_positions_in_the_target_dungeon() {
        use super::*;
        let first = Dungeon::empty();
        let second = Dungeon::empty();
        let first_ui = UiState::new();
        let second_ui = UiState::new();
        let placed_gold = IVec2::new(13, 8);
        let legacy_gold = IVec2::new(20, 9);
        let original_gold = IVec2::new(5, 6);
        first.with_level_mut(|level| level.rooms[0].gold = original_gold);
        first_ui.set_mpos(1);
        let mut saved = build_snapshot(&second, &second_ui);
        saved.level.rooms[0].gold = placed_gold;
        saved.level.rooms[1].gold = IVec2::ZERO;
        saved.level.room_gold = vec![IVec2::ZERO, legacy_gold];
        saved.mpos = 2;
        saved.running = true;
        saved.pot_info[0].know = true;

        let encoded = ron::to_string(&saved).unwrap();
        restore_dungeon(&mut encoded.as_bytes(), &second, &second_ui).unwrap();

        let restored = build_snapshot(&second, &second_ui);
        assert_eq!(restored.level.rooms[0].gold, placed_gold);
        assert_eq!(restored.level.rooms[1].gold, legacy_gold);
        assert_eq!(&restored.level.room_gold[..2], &[placed_gold, legacy_gold]);
        assert_eq!(restored.mpos, 2);
        assert!(restored.running && restored.pot_info[0].know);

        let unchanged = build_snapshot(&first, &first_ui);
        assert_eq!(unchanged.level.rooms[0].gold, original_gold);
        assert_eq!(unchanged.mpos, 1);
        assert!(!unchanged.running && !unchanged.pot_info[0].know);
    }

    #[test]
    fn action_disable_snapshot_round_trips_exact_signed_values() {
        use super::*;
        {
            let original = build_snapshot(&DUNGEON, &UI);
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                for (no_move, no_command) in [(0, 0), (2, 7), (-1, -9),
                    (i32::MIN, i32::MAX), (i32::MAX, i32::MIN)] {
                    DUNGEON.command_state.no_move.store(no_move, Ordering::Relaxed);
                    DUNGEON.command_state.no_command.store(no_command, Ordering::Relaxed);
                    let saved = build_snapshot(&DUNGEON, &UI);
                    assert_eq!((saved.no_move, saved.no_command), (no_move, no_command));
                    let text = ron::ser::to_string(&saved).unwrap();
                    assert!(text.contains(&format!("no_move:{no_move}")));
                    assert!(text.contains(&format!("no_command:{no_command}")));
                    DUNGEON.command_state.no_move.store(123, Ordering::Relaxed);
                    DUNGEON.command_state.no_command.store(456, Ordering::Relaxed);
                    apply_snapshot(&DUNGEON, &UI, ron::de::from_str(&text).unwrap());
                    assert_eq!(DUNGEON.command_state.no_move.load(Ordering::Relaxed), no_move);
                    assert_eq!(DUNGEON.command_state.no_command.load(Ordering::Relaxed), no_command);
                    let restored = build_snapshot(&DUNGEON, &UI);
                    assert_eq!((restored.no_move, restored.no_command), (no_move, no_command));
                }
            }));
            apply_snapshot(&DUNGEON, &UI, original);
            if let Err(error) = result {
                std::panic::resume_unwind(error);
            }
        }
    }

    #[test]
    fn owned_run_control_preserves_live_snapshot_fields_and_direction_tokens() {
        use super::*;
        {
            let original = build_snapshot(&DUNGEON, &UI);
            for enabled in [true, false] {
                for (token, direction) in [("None", Direction::None), ("West", Direction::West),
                    ("South", Direction::South), ("North", Direction::North), ("East", Direction::East),
                    ("NorthWest", Direction::NorthWest), ("NorthEast", Direction::NorthEast),
                    ("SouthWest", Direction::SouthWest), ("SouthEast", Direction::SouthEast)] {
                    DUNGEON.command_state.door_stop.store(enabled as u8, Ordering::Relaxed);
                    DUNGEON.command_state.runch.set(direction);
                    let text = ron::ser::to_string(&build_snapshot(&DUNGEON, &UI)).unwrap();
                    assert!(text.contains(&format!("door_stop:{enabled}")));
                    assert!(text.contains(&format!("runch:{token}")));
                    DUNGEON.command_state.door_stop.store(!enabled as u8, Ordering::Relaxed);
                    DUNGEON.command_state.runch.set(Direction::None);
                    apply_snapshot(&DUNGEON, &UI, ron::de::from_str(&text).unwrap());
                    assert_eq!(DUNGEON.command_state.door_stop.load(Ordering::Relaxed) != 0, enabled);
                    assert_eq!(DUNGEON.command_state.runch.get(), direction);
                }
            }
            apply_snapshot(&DUNGEON, &UI, original);
        }
    }
    #[test]
    fn lifecycle_paths_and_version_remain_live_saved_metadata() {
        use super::*;
        {
            let original = build_snapshot(&DUNGEON, &UI);
            for (home, file, release) in [("/custom/", "custom.save", "custom-version"), ("", "", "")] {
                let mut saved = build_snapshot(&DUNGEON, &UI);
                saved.playing = false;
                saved.home = home.to_owned();
                saved.file_name = file.to_owned();
                saved.release = release.to_owned();
                let text = ron::ser::to_string(&saved).unwrap();
                apply_snapshot(&DUNGEON, &UI, ron::de::from_str(&text).unwrap());
                assert!(!DUNGEON.playing());
                assert_eq!(DUNGEON.home(), home);
                assert_eq!(DUNGEON.file_name(), file);
                let effective_version = if release.is_empty() { crate::vers::DEFAULT_RELEASE } else { release };
                let restored = build_snapshot(&DUNGEON, &UI);
                assert!(!restored.playing);
                assert_eq!(restored.home, home);
                assert_eq!(restored.file_name, file);
                assert_eq!(restored.release, effective_version);
            }
            apply_snapshot(&DUNGEON, &UI, original);
        }
    }
    #[test]
    fn all_eight_owned_fields_are_live_saved_and_restored() {
        use super::*;
        {
            let original = build_snapshot(&DUNGEON, &UI);
            for enabled in [true, false] {
                DUNGEON.set_fight_flush(enabled);
                DUNGEON.set_jump(enabled);
                DUNGEON.set_passgo(enabled);
                DUNGEON.set_see_floor(!enabled);
                DUNGEON.set_tombstone(!enabled);
                DUNGEON.command_state.firstmove.store(enabled as u8, Ordering::Relaxed);
                let pair = if enabled { (IVec2::new(5, 6), Some(2)) } else { (IVec2::new(7, 8), None) };
                DUNGEON.lamp_history.set(pair.0, pair.1);
                let saved = build_snapshot(&DUNGEON, &UI);
                assert_eq!((saved.fight_flush, saved.jump, saved.passgo), (enabled, enabled, enabled));
                assert_eq!((saved.see_floor, saved.tombstone, saved.firstmove), (!enabled, !enabled, enabled));
                assert_eq!((saved.oldpos, saved.oldrp), pair);
                let text = ron::ser::to_string(&saved).unwrap();
                DUNGEON.set_fight_flush(!enabled);
                DUNGEON.set_jump(!enabled);
                DUNGEON.set_passgo(!enabled);
                DUNGEON.set_see_floor(enabled);
                DUNGEON.set_tombstone(enabled);
                DUNGEON.command_state.firstmove.store(!enabled as u8, Ordering::Relaxed);
                DUNGEON.lamp_history.set(IVec2::ZERO, None);
                apply_snapshot(&DUNGEON, &UI, ron::de::from_str(&text).unwrap());
                let restored = build_snapshot(&DUNGEON, &UI);
                assert_eq!((restored.fight_flush, restored.jump, restored.passgo), (enabled, enabled, enabled));
                assert_eq!((restored.see_floor, restored.tombstone, restored.firstmove), (!enabled, !enabled, enabled));
                assert_eq!((restored.oldpos, restored.oldrp), pair);
                assert_eq!(DUNGEON.lamp_history.get(), pair);
            }
            apply_snapshot(&DUNGEON, &UI, original);
        }
    }
    use super::*;

    /// A snapshot round-trips through RON without loss.
    #[test]
    fn game_snapshot_round_trips_through_ron() {
        let snapshot = GameSnapshot {
            after: true,
            again: false,
            seenstairs: true,
            amulet: false,
            door_stop: true,
            fight_flush: false,
            firstmove: true,
            got_ltc: false,
            has_hit: true,
            in_shell: false,
            inv_describe: true,
            jump: false,
            kamikaze: true,
            lower_msg: false,
            move_on: true,
            msg_esc: false,
            passgo: true,
            playing: true,
            q_comm: false,
            running: false,
            save_msg: true,
            see_floor: true,
            stat_msg: false,
            terse: false,
            to_death: false,
            tombstone: true,
            wizard: 0,
            pack_used: [0; 26],
            dir_ch: Direction::West,
            runch: Direction::None,
            take: 0,
            file_name: "save.ron".to_owned(),
            huh: String::new(),
            prbuf: String::new(),
            release: "5.4.4".to_owned(),
            whoami: "tester".to_owned(),
            fruit: "slime-mold".to_owned(),
            home: "/tmp".to_owned(),
            scroll_names: vec!["zap".to_owned()],
            inv_t_names: vec!["Overwrite".to_owned()],
            trap_names: vec!["a trapdoor".to_owned()],
            p_colors: vec!["red".to_owned()],
            r_stones: vec!["agate".to_owned()],
            ws_type: vec!["staff".to_owned()],
            ws_made: vec!["oaken".to_owned()],
            orig_dsusp: 0,
            l_last_comm: Command::UnknownKey,
            l_last_dir: Direction::None,
            last_comm: Command::UnknownKey,
            last_dir: Direction::None,
            n_objs: 0,
            ntraps: 0,
            hungry_state: 0,
            inpack: 0,
            inv_type: 0,
            max_level: 1,
            mpos: 0,
            no_food: 0,
            a_class: vec![8, 7, 7, 6, 5, 4, 4, 3],
            count: 0,
            repeat_command: Some(Command::Search),
            run_command: Some(Command::Run(Direction::East)),
            new_count: true,
            food_left: 1300,
            lastscore: -1,
            no_command: 0,
            no_move: 0,
            purse: 0,
            quiet: 0,
            vf_hit: 0,
            seed: 42,
            e_levels: vec![10, 20],
            delta: IVec2::new(1, 0),
            oldpos: IVec2::new(5, 6),
            monster_stats: vec![Stats::default()],
            arm_info: vec![ObjInfoState::default()],
            pot_info: vec![ObjInfoState {
                guess: Some("fizzy".to_owned()),
                know: true,
            }],
            ring_info: vec![ObjInfoState::default()],
            scr_info: vec![ObjInfoState::default()],
            weap_info: vec![ObjInfoState::default()],
            ws_info: vec![ObjInfoState::default()],
            things: vec![ObjInfoState::default()],
            daemons: vec![CDelayedAction {
                d_type: -1,
                d_func: None,
                d_arg: 0,
                d_time: 0,
            }],
            player: MonsterSnapshot {
                t_pos: IVec2::new(3, 4),
                t_turn: false,
                t_type: None,
                t_disguise: 0,
                t_oldch: 0,
                t_dest: DestRef::None,
                t_flags: MonsterFlags::NONE,
                t_stats: Stats::default(),
                t_room: None,
                t_pack: Vec::new(),
                t_reserved: -1,
            },
            monsters: Vec::new(),
            player_pack: Vec::new(),
            equipment: EquipmentSnapshot::default(),
            level: LevelSnapshot {
                depth: 1,
                stairs: IVec2::ZERO,
                rooms: Vec::new(),
                room_graph: RoomGraph::default(),
                passages: Vec::new(),
                map: Structure::new(1, 1, crate::tile::Tile::Empty),
                flags: LevelFlags {
                    real: vec![true],
                    passage: vec![false],
                    seen: vec![false],
                    passnum: vec![0],
                },
                passage_links: Vec::new(),
                items: Vec::new(),
                monster_cells: Vec::new(),
                room_gold: Vec::new(),
            },
            max_stats: Stats::default(),
            oldrp: None,
            between: 0,
            group: 2,
            nh: IVec2::ZERO,
        };

        let text = ron::ser::to_string_pretty(&snapshot, ron::ser::PrettyConfig::default())
            .expect("serialize");
        let back: GameSnapshot = ron::de::from_str(&text).expect("deserialize");
        assert_eq!(back.repeat_command, Some(Command::Search));
        assert_eq!(back.run_command, Some(Command::Run(Direction::East)));
        assert!(back.new_count);
        let old_command_text = text.lines()
            .filter(|line| !["repeat_command:", "run_command:", "new_count:"]
                .iter().any(|field| line.trim_start().starts_with(field)))
            .collect::<Vec<_>>().join("\n");
        let old_commands: GameSnapshot = ron::de::from_str(&old_command_text)
            .expect("load saves without repeat bookkeeping");
        assert_eq!(old_commands.repeat_command, None);
        assert_eq!(old_commands.run_command, None);
        assert!(!old_commands.new_count);
        assert_eq!(back.seed, 42);
        assert_eq!(back.player.t_pos, IVec2::new(3, 4));
        assert_eq!(back.pot_info[0].guess.as_deref(), Some("fizzy"));
        assert!(back.pot_info[0].know);

        let without_scratch = text.lines()
            .filter(|line| !["inv_describe:", "take:", "q_comm:", "n_objs:", "dir_ch:", "delta:",
                "got_ltc:", "orig_dsusp:", "nh:", "lastscore:", "in_shell:"]
                .iter().any(|field| line.trim_start().starts_with(field)))
            .collect::<Vec<_>>().join("\n");
        let missing_scratch: GameSnapshot = ron::de::from_str(&without_scratch)
            .expect("accept saves without transient compatibility fields");
        assert_eq!(missing_scratch.take, 0);
        assert_eq!(missing_scratch.n_objs, 0);
        assert_eq!(missing_scratch.dir_ch, Direction::None);
        assert_eq!(missing_scratch.delta, IVec2::ZERO);
        assert!(!missing_scratch.got_ltc);
        assert!(!missing_scratch.in_shell);
        assert_eq!(missing_scratch.orig_dsusp, 0);
        assert_eq!(missing_scratch.nh, IVec2::ZERO);
        assert_eq!(missing_scratch.lastscore, -1);
        assert!(missing_scratch.move_on);

        // Older saves include the removed score-suppression field. Serde
        // ignores it, and newly written snapshots must not reintroduce it.
        assert!(!text.contains("noscore:"));
        let legacy_text = text.replacen('(', "(noscore: 3,", 1);
        let legacy: GameSnapshot = ron::de::from_str(&legacy_text)
            .expect("deserialize save with removed score-suppression field");
        let migrated = ron::ser::to_string_pretty(&legacy, ron::ser::PrettyConfig::default())
            .expect("reserialize legacy save");
        assert_eq!(migrated, text);

        // Historical overrides still deserialize, but are only compatibility
        // data; the engine's rule tables remain compile-time constants.
        let mut old_rules = snapshot;
        old_rules.a_class = vec![-99];
        old_rules.e_levels = vec![123];
        old_rules.inv_t_names = vec!["Custom".to_owned()];
        let old_text = ron::ser::to_string(&old_rules).expect("serialize old rule overrides");
        let old: GameSnapshot = ron::de::from_str(&old_text).expect("accept old rule overrides");
        assert_eq!(old.a_class, vec![-99]);
        assert_eq!(old.e_levels, vec![123]);
        assert_eq!(old.inv_t_names, vec!["Custom"]);
        assert_eq!(crate::game::globals::a_class[0], 8);
        assert_eq!(crate::game::globals::e_levels[0], 10);
        assert_eq!(crate::game::globals::inv_t_name(0), "Overwrite");

        let without_rules = old_text
            .replace("a_class:[-99],", "")
            .replace("e_levels:[123],", "")
            .replace("inv_t_names:[\"Custom\"],", "");
        assert_ne!(without_rules, old_text);
        let missing: GameSnapshot = ron::de::from_str(&without_rules)
            .expect("accept saves without fixed rule fields");
        assert!(missing.a_class.is_empty());
        assert!(missing.e_levels.is_empty());
        assert!(missing.inv_t_names.is_empty());
    }

    #[test]
    fn legacy_scratch_overrides_are_ignored_but_move_on_is_restored() {
        {
            // Restore the complete original snapshot after exercising the
            // compatibility boundary, rather than leaving state for other tests.
            let original = build_snapshot(&DUNGEON, &UI);
            let mut legacy = build_snapshot(&DUNGEON, &UI);
            let mut random = DUNGEON.random.lock().unwrap();
            random.set_seed(123);
            let expected = [random.rnd(1000), random.rnd(1000)];
            random.set_seed(123);
            assert_eq!(random.rnd(1000), expected[0]);
            legacy.got_ltc = true;
            legacy.in_shell = true;
            legacy.orig_dsusp = 99;
            legacy.nh = IVec2::new(99, 99);
            legacy.lastscore = 999;
            legacy.seed = -987;
            legacy.inv_type = -99;
            legacy.inv_describe = false;
            legacy.take = b'!';
            legacy.q_comm = true;
            legacy.n_objs = 99;
            legacy.dir_ch = Direction::West;
            legacy.delta = IVec2::new(99, 99);
            legacy.move_on = true;
            apply_snapshot(&DUNGEON, &UI, legacy);
            let restored = build_snapshot(&DUNGEON, &UI);
            assert_eq!(random.rnd(1000), expected[1], "metadata restore must not reseed RNG");
            apply_snapshot(&DUNGEON, &UI, original);
            assert!(!restored.got_ltc);
            assert!(!restored.in_shell);
            assert_eq!(restored.orig_dsusp, 0);
            assert_eq!(restored.nh, IVec2::ZERO);
            assert_eq!(restored.lastscore, -1);
            assert_eq!(restored.seed, -987);
            assert_eq!(restored.inv_type, -99);
            assert!(restored.inv_describe);
            assert_eq!(restored.take, 0);
            assert!(!restored.q_comm);
            assert_eq!(restored.n_objs, 0);
            assert_eq!(restored.dir_ch, Direction::None);
            assert_eq!(restored.delta, IVec2::ZERO);
            assert!(restored.move_on);
        }
    }
}
