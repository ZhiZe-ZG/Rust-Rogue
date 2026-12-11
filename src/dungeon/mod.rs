//! Dungeon-level generation and lifecycle orchestration.
//!
//! Owns the [`Dungeon`] singleton (the live level plus its `max_level`/`no_food`
//! counters) and the level-transition entry points ([`Dungeon::new_level`] and
//! [`Dungeon::door_open`]) that build and populate a fresh dungeon level,
//! driving the room/passage generation and population passes owned by
//! [`crate::level`].

use std::sync::atomic::{AtomicI32, AtomicU64, AtomicU8, Ordering};
use std::fs::File;
use std::path::Path;
use std::sync::{LazyLock, Mutex, RwLock};

use glam::IVec2;

use crate::game::Player;
use crate::item::arena::ThingArena;
use crate::level::Level;
use crate::rnd::Random;
use crate::tile::Tile;

mod generation;
mod monster_list;
mod monster_map;
mod presence;

pub use monster_list::{MonsterId, MonsterList};
pub use monster_map::MonsterMap;

/// Paired lamp position/room history. Accesses return copies, never guards.
pub struct LampHistory(Mutex<(IVec2, Option<usize>)>);

impl LampHistory {
    pub const fn new() -> Self {
        Self(Mutex::new((IVec2::ZERO, None)))
    }

    pub fn get(&self) -> (IVec2, Option<usize>) {
        *self.0.lock().unwrap_or_else(|p| p.into_inner())
    }

    pub fn set(&self, position: IVec2, room: Option<usize>) {
        *self.0.lock().unwrap_or_else(|p| p.into_inner()) = (position, room);
    }
}

impl Default for LampHistory {
    fn default() -> Self { Self::new() }
}

/// Owns one dungeon’s level, player, live entities, and gameplay state.
///
/// Replaces the scattered process-wide globals of the legacy engine (the
/// `CURRENT_LEVEL` singleton, the `max_level`/`no_food` counters, the
/// `amulet`/`ntraps`/`seenstairs` counters, and the
/// `mlist`/`DUNGEON.monster_map` monster owners) with one owner, keeping the
/// same scoped-closure access pattern (see [`Dungeon::with_level`]).
pub struct Dungeon {
    playing: AtomicU8,
    pub(crate) visibility_generation: AtomicU64,
    wizard_mode: AtomicI32,
    pub(crate) arm_info: RwLock<[crate::game::globals::ObjInfo; 8]>,
    pub(crate) pot_info: RwLock<[crate::game::globals::ObjInfo; 14]>,
    pub(crate) ring_info: RwLock<[crate::game::globals::ObjInfo; 14]>,
    pub(crate) scr_info: RwLock<[crate::game::globals::ObjInfo; 18]>,
    pub(crate) weap_info: RwLock<[crate::game::globals::ObjInfo; 10]>,
    pub(crate) ws_info: RwLock<[crate::game::globals::ObjInfo; 14]>,
    pub(crate) things: RwLock<[crate::game::globals::ObjInfo; 7]>,
    pub(crate) monster_info: RwLock<[crate::game::globals::MonsterInfo; 26]>,
    pub(crate) random: LazyLock<Mutex<Random>>,
    home: RwLock<String>,
    save_file_name: RwLock<String>,
    release: RwLock<String>,
    fight_flush: AtomicU8,
    jump: AtomicU8,
    passgo: AtomicU8,
    see_floor: AtomicU8,
    tombstone: AtomicU8,
    pub lamp_history: LampHistory,
    /// Open-once score resource, never retained across UI or lock callbacks.
    score_file: Mutex<Option<File>>,
    /// Saved seed metadata, not the live generator state.
    seed_metadata: AtomicI32,
    /// Stored numeric option; not an inventory renderer mode.
    inventory_display_index: AtomicI32,
    /// Command history and repeat state for this game.
    pub command_state: crate::command_dispatch::CommandState,
    /// Per-game delayed actions and wandering-monster pacing.
    pub scheduler: crate::daemon::Scheduler,
    /// Next item stack-group identifier; legacy allocation starts at two.
    pub group: AtomicI32,
    /// The live [`Level`], created lazily on first access.
    level: RwLock<Option<Level>>,
    /// Generated scroll labels, shared across levels within this game.
    scroll_names: RwLock<Vec<String>>,
    /// Randomized potion color assignments, shared across levels.
    p_colors: RwLock<[&'static str; 14]>,
    /// Randomized ring stone assignments, shared across levels.
    r_stones: RwLock<[&'static str; 14]>,
    /// Randomized wand/staff material assignments, shared across levels.
    ws_made: RwLock<[&'static str; 14]>,
    /// Randomized wand/staff kind assignments, shared across levels.
    ws_type: RwLock<[&'static str; 14]>,
    /// Custom fruit name used in food and potion flavor text.
    fruit: RwLock<String>,
    /// Player name used by options, scores, and save files.
    whoami: RwLock<String>,
    /// Highest dungeon depth reached so far.
    max_level: AtomicI32,
    /// Whether food generation is disabled.
    no_food: AtomicI32,
    /// Number of traps on the current level.
    ntraps: AtomicI32,
    /// Whether the player has seen the current level's staircase.
    seenstairs: AtomicU8,
    /// Whether the player carries the amulet.
    amulet: AtomicU8,
    /// The live monsters for the current level.
    pub monster_list: MonsterList,
    /// The per-cell monster occupancy grid for the current level.
    pub monster_map: MonsterMap,
    /// Generational arena owning the dungeon's live objects (including pack items).
    pub objects: ThingArena,
    /// The hero actor and its equipped object handles.
    pub player: Player,
}

impl Dungeon {
    /// Create an independent game with the standard starting inventory,
    /// first level, and scheduled gameplay effects.
    pub fn new_game(seed: i32) -> Self {
        let dungeon = Self::empty();
        dungeon.seed_game(seed);
        // These legacy initialization routines operate on the fresh dungeon.
        {
            dungeon.initialize_player_and_items();
            dungeon.start_first_level();
        }
        dungeon
    }

    pub(crate) fn seed_game(&self, seed: i32) {
        self.set_seed_metadata(seed);
        self.random.lock().unwrap().set_seed(seed);
    }

    pub(crate) fn initialize_player_and_items(&self) {
        use crate::init::{init_colors, init_materials, init_names, init_player, init_probs, init_stones};

        init_probs(self);
        init_player(self);
        init_names(self);
        init_colors(self);
        init_stones(self);
        init_materials(self);
    }

    pub(crate) fn start_first_level(&self) {
        use crate::daemon::Daemon;
        const AFTER: i32 = 2;
        const WANDERTIME: i32 = 70;

        self.new_level();
        self.scheduler.start_daemon(Daemon::Runners, 0, AFTER);
        self.scheduler.start_daemon(Daemon::Doctor, 0, AFTER);
        self.scheduler.fuse(Daemon::Swander, 0, WANDERTIME, AFTER);
        self.scheduler.start_daemon(Daemon::Stomach, 0, AFTER);
        self.scheduler.start_daemon(Daemon::RingEffects, 0, AFTER);
    }

    pub(crate) fn wizard_mode(&self) -> i32 {
        self.wizard_mode.load(Ordering::Relaxed)
    }

    pub(crate) fn set_wizard_mode(&self, value: i32) {
        self.wizard_mode.store(value, Ordering::Relaxed);
    }

    /// Unlink all floor items, then discard them from the object arena.
    /// The level lock is released before acquiring any arena lock.
    pub fn clear_items(&self) {
        let items = self.with_level_mut(|level| std::mem::take(&mut level.items));
        for id in items {
            let _ = self.objects.remove(id);
        }
    }

    /// Build an empty dungeon, ready for lazy initialization.
    pub const fn empty() -> Self {
        Self {
            playing: AtomicU8::new(1),
            visibility_generation: AtomicU64::new(u64::MAX),
            wizard_mode: AtomicI32::new(0),
            arm_info: RwLock::new(crate::game::globals::ARM_INFO_DEFAULTS),
            pot_info: RwLock::new(crate::game::globals::POT_INFO_DEFAULTS),
            ring_info: RwLock::new(crate::game::globals::RING_INFO_DEFAULTS),
            scr_info: RwLock::new(crate::game::globals::SCR_INFO_DEFAULTS),
            weap_info: RwLock::new(crate::game::globals::WEAP_INFO_DEFAULTS),
            ws_info: RwLock::new(crate::game::globals::WS_INFO_DEFAULTS),
            things: RwLock::new(crate::game::globals::THINGS_DEFAULTS),
            monster_info: RwLock::new(crate::game::globals::MONSTER_DEFAULTS),
            random: LazyLock::new(|| Mutex::new(Random::new())),
            home: RwLock::new(String::new()),
            save_file_name: RwLock::new(String::new()),
            release: RwLock::new(String::new()),
            fight_flush: AtomicU8::new(0),
            jump: AtomicU8::new(0),
            passgo: AtomicU8::new(0),
            see_floor: AtomicU8::new(1),
            tombstone: AtomicU8::new(1),
            lamp_history: LampHistory::new(),
            score_file: Mutex::new(None),
            seed_metadata: AtomicI32::new(0),
            inventory_display_index: AtomicI32::new(0),
            scheduler: crate::daemon::Scheduler::new(),
            command_state: crate::command_dispatch::CommandState::new(),
            group: AtomicI32::new(2),
            level: RwLock::new(None),
            scroll_names: RwLock::new(Vec::new()),
            p_colors: RwLock::new([""; 14]),
            r_stones: RwLock::new([""; 14]),
            ws_made: RwLock::new([""; 14]),
            ws_type: RwLock::new([""; 14]),
            fruit: RwLock::new(String::new()),
            whoami: RwLock::new(String::new()),
            max_level: AtomicI32::new(0),
            no_food: AtomicI32::new(0),
            ntraps: AtomicI32::new(0),
            seenstairs: AtomicU8::new(0),
            amulet: AtomicU8::new(0),
            monster_list: MonsterList::new(),
            monster_map: MonsterMap::new(),
            objects: ThingArena::new(),
            player: Player::EMPTY,
        }
    }

    pub fn playing(&self) -> bool { self.playing.load(Ordering::Relaxed) != 0 }
    pub fn set_playing(&self, value: bool) { self.playing.store(value as u8, Ordering::Relaxed); }

    pub fn home(&self) -> String {
        self.home.read().unwrap_or_else(|p| p.into_inner()).clone()
    }
    pub fn set_home(&self, value: String) {
        *self.home.write().unwrap_or_else(|p| p.into_inner()) = value;
    }
    pub fn file_name(&self) -> String {
        self.save_file_name.read().unwrap_or_else(|p| p.into_inner()).clone()
    }
    pub fn set_file_name(&self, value: String) {
        *self.save_file_name.write().unwrap_or_else(|p| p.into_inner()) = value;
    }
    /// An empty version is lazily replaced with the historical default on read.
    pub fn release(&self) -> String {
        let mut value = self.release.write().unwrap_or_else(|p| p.into_inner());
        if value.is_empty() {
            *value = crate::vers::DEFAULT_RELEASE.to_owned();
        }
        value.clone()
    }
    pub fn set_release(&self, value: String) {
        *self.release.write().unwrap_or_else(|p| p.into_inner()) = value;
    }
    /// The callback receives a stable copy with no owner lock retained.
    pub fn with_release<R>(&self, operation: impl FnOnce(&str) -> R) -> R {
        let value = self.release();
        operation(&value)
    }
    pub(crate) fn home_storage(&self) -> &RwLock<String> { &self.home }
    pub(crate) fn file_name_storage(&self) -> &RwLock<String> { &self.save_file_name }
    pub(crate) fn whoami_storage(&self) -> &RwLock<String> { &self.whoami }
    pub(crate) fn fruit_storage(&self) -> &RwLock<String> { &self.fruit }

    pub fn seed_metadata(&self) -> i32 {
        self.seed_metadata.load(Ordering::Relaxed)
    }

    pub fn fight_flush(&self) -> bool { self.fight_flush.load(Ordering::Relaxed) != 0 }
    pub fn jump(&self) -> bool { self.jump.load(Ordering::Relaxed) != 0 }
    pub fn passgo(&self) -> bool { self.passgo.load(Ordering::Relaxed) != 0 }
    pub fn see_floor(&self) -> bool { self.see_floor.load(Ordering::Relaxed) != 0 }
    pub fn tombstone(&self) -> bool { self.tombstone.load(Ordering::Relaxed) != 0 }
    pub fn set_fight_flush(&self, value: bool) { self.fight_flush.store(value as u8, Ordering::Relaxed); }
    pub fn set_jump(&self, value: bool) { self.jump.store(value as u8, Ordering::Relaxed); }
    pub fn set_passgo(&self, value: bool) { self.passgo.store(value as u8, Ordering::Relaxed); }
    pub fn set_see_floor(&self, value: bool) { self.see_floor.store(value as u8, Ordering::Relaxed); }
    pub fn set_tombstone(&self, value: bool) { self.tombstone.store(value as u8, Ordering::Relaxed); }
    pub(crate) fn fight_flush_atomic(&self) -> &AtomicU8 { &self.fight_flush }
    pub(crate) fn jump_atomic(&self) -> &AtomicU8 { &self.jump }
    pub(crate) fn passgo_atomic(&self) -> &AtomicU8 { &self.passgo }
    pub(crate) fn see_floor_atomic(&self) -> &AtomicU8 { &self.see_floor }
    pub(crate) fn tombstone_atomic(&self) -> &AtomicU8 { &self.tombstone }

    /// Restore metadata without reseeding any generator.
    pub fn set_seed_metadata(&self, value: i32) {
        self.seed_metadata.store(value, Ordering::Relaxed);
    }

    pub fn inventory_display_index(&self) -> i32 {
        self.inventory_display_index.load(Ordering::Relaxed)
    }

    pub fn set_inventory_display_index(&self, value: i32) {
        self.inventory_display_index.store(value, Ordering::Relaxed);
    }

    /// Individual shared dependency for option editing across input callbacks.
    pub(crate) fn inventory_display_index_atomic(&self) -> &AtomicI32 {
        &self.inventory_display_index
    }

    pub(crate) fn open_score(&self, path: &Path, enabled: bool) {
        let mut slot = self.score_file.lock().unwrap_or_else(|p| p.into_inner());
        crate::machdep::open_score(&mut slot, path, enabled);
    }

    /// Only ordinary file I/O belongs in this closure, never output or input.
    pub(crate) fn with_score_file<R>(&self, io: impl FnOnce(&mut File) -> R) -> Option<R> {
        let mut slot = self.score_file.lock().unwrap_or_else(|p| p.into_inner());
        slot.as_mut().map(io)
    }

    /// A snapshot of potion color assignments, empty until initialized.
    pub fn p_colors(&self) -> [&'static str; 14] {
        *self.p_colors.read().unwrap_or_else(|poison| poison.into_inner())
    }

    /// Replace all potion color assignments during initialization or restore.
    pub fn set_p_colors(&self, colors: [&'static str; 14]) {
        *self.p_colors.write().unwrap_or_else(|poison| poison.into_inner()) = colors;
    }

    /// A snapshot of ring stone assignments, empty until initialized.
    pub fn r_stones(&self) -> [&'static str; 14] {
        *self.r_stones.read().unwrap_or_else(|poison| poison.into_inner())
    }

    /// Replace all ring stone assignments during initialization or restore.
    pub fn set_r_stones(&self, stones: [&'static str; 14]) {
        *self.r_stones.write().unwrap_or_else(|poison| poison.into_inner()) = stones;
    }

    /// A snapshot of wand/staff material assignments, empty until initialized.
    pub fn ws_made(&self) -> [&'static str; 14] {
        *self.ws_made.read().unwrap_or_else(|poison| poison.into_inner())
    }

    /// Replace all wand/staff materials during initialization or restore.
    pub fn set_ws_made(&self, materials: [&'static str; 14]) {
        *self.ws_made.write().unwrap_or_else(|poison| poison.into_inner()) = materials;
    }

    /// A snapshot of wand/staff kinds, empty until initialized.
    pub fn ws_type(&self) -> [&'static str; 14] {
        *self.ws_type.read().unwrap_or_else(|poison| poison.into_inner())
    }

    /// Replace all wand/staff kinds during initialization or restore.
    pub fn set_ws_type(&self, kinds: [&'static str; 14]) {
        *self.ws_type.write().unwrap_or_else(|poison| poison.into_inner()) = kinds;
    }

    /// The player's name, empty until set.
    pub fn whoami(&self) -> String {
        self.whoami.read().unwrap_or_else(|poison| poison.into_inner()).clone()
    }

    /// Replace the player's name used by options and save restoration.
    pub fn set_whoami(&self, name: String) {
        *self.whoami.write().unwrap_or_else(|poison| poison.into_inner()) = name;
    }

    /// The chosen fruit name, defaulting to `slime-mold` when unset or empty.
    pub fn fruit(&self) -> String {
        let mut fruit = self.fruit.write().unwrap_or_else(|poison| poison.into_inner());
        if fruit.is_empty() {
            *fruit = "slime-mold".to_owned();
        }
        fruit.clone()
    }

    /// Replace the fruit name used by options and save restoration.
    pub fn set_fruit(&self, name: String) {
        *self.fruit.write().unwrap_or_else(|poison| poison.into_inner()) = name;
    }

    /// Replace all generated scroll names, including when restoring a game.
    pub fn set_scroll_names(&self, names: Vec<String>) {
        *self.scroll_names.write().unwrap_or_else(|poison| poison.into_inner()) = names;
    }

    /// Set a scroll name, extending the table with empty names if needed.
    pub fn set_scroll_name(&self, index: usize, name: String) {
        let mut names = self.scroll_names.write().unwrap_or_else(|poison| poison.into_inner());
        if names.len() <= index {
            names.resize_with(index + 1, String::new);
        }
        names[index] = name;
    }

    /// A scroll name, or an empty string when the index is unset.
    pub fn scroll_name(&self, index: usize) -> String {
        self.scroll_names.read().unwrap_or_else(|poison| poison.into_inner())
            .get(index).cloned().unwrap_or_default()
    }

    /// Owned copies of all scroll names for saving without retaining a lock.
    pub fn scroll_names(&self) -> Vec<String> {
        self.scroll_names.read().unwrap_or_else(|poison| poison.into_inner()).clone()
    }

    /// Number of generated scroll names currently stored.
    pub fn scroll_name_count(&self) -> usize {
        self.scroll_names.read().unwrap_or_else(|poison| poison.into_inner()).len()
    }

    /// Ensure the live level exists, initializing it on first access.
    #[inline]
    fn ensure_initialized(&self) {
        let mut level = self
            .level
            .write()
            .unwrap_or_else(|poison| poison.into_inner());
        if level.is_none() {
            *level = Some(Level::new());
        }
    }

    /// Run `operation` with immutable access to the live level.
    #[inline]
    pub fn with_level<R>(&self, operation: impl FnOnce(&Level) -> R) -> R {
        self.ensure_initialized();
        let level = self
            .level
            .read()
            .unwrap_or_else(|poison| poison.into_inner());
        operation(level.as_ref().unwrap())
    }

    /// Run `operation` with mutable access to the live level.
    #[inline]
    pub fn with_level_mut<R>(&self, operation: impl FnOnce(&mut Level) -> R) -> R {
        self.ensure_initialized();
        let mut level = self
            .level
            .write()
            .unwrap_or_else(|poison| poison.into_inner());
        operation(level.as_mut().unwrap())
    }

    /// The current dungeon depth (`Level::depth`).
    #[inline]
    pub fn current_depth(&self) -> i32 {
        self.with_level(|level| level.depth)
    }

    /// Set the current dungeon depth (`Level::depth`).
    #[inline]
    pub fn set_current_depth(&self, depth: i32) {
        self.with_level_mut(|level| level.depth = depth);
    }

    /// The current down-staircase position (`Level::stairs`).
    #[inline]
    pub fn stairs(&self) -> IVec2 {
        self.with_level(|level| level.stairs)
    }

    /// Set the current down-staircase position (`Level::stairs`).
    #[inline]
    pub fn set_stairs(&self, pos: IVec2) {
        self.with_level_mut(|level| level.stairs = pos);
    }

    /// The highest dungeon depth reached so far.
    #[inline]
    pub fn max_depth(&self) -> i32 {
        self.max_level.load(Ordering::Relaxed)
    }

    /// Set the recorded maximum dungeon depth.
    #[inline]
    pub fn set_max_depth(&self, depth: i32) {
        self.max_level.store(depth, Ordering::Relaxed);
    }

    /// Raise the recorded maximum dungeon depth to at least `depth`.
    #[inline]
    pub fn record_max_depth(&self, depth: i32) {
        self.max_level.fetch_max(depth, Ordering::Relaxed);
    }

    /// The `no_food` counter.
    #[inline]
    pub fn no_food(&self) -> i32 {
        self.no_food.load(Ordering::Relaxed)
    }

    /// Set the `no_food` counter.
    #[inline]
    pub fn set_no_food(&self, value: i32) {
        self.no_food.store(value, Ordering::Relaxed);
    }

    /// Increment the `no_food` counter and return the new value.
    #[inline]
    pub fn bump_no_food(&self) -> i32 {
        self.no_food.fetch_add(1, Ordering::Relaxed) + 1
    }

    /// The number of traps on the current level.
    #[inline]
    pub fn ntraps(&self) -> i32 {
        self.ntraps.load(Ordering::Relaxed)
    }

    /// Set the number of traps on the current level.
    #[inline]
    pub fn set_ntraps(&self, value: i32) {
        self.ntraps.store(value, Ordering::Relaxed);
    }

    /// Whether the player has seen the current level's staircase.
    #[inline]
    pub fn seen_stairs(&self) -> bool {
        self.seenstairs.load(Ordering::Relaxed) != 0
    }

    /// Set whether the player has seen the current level's staircase.
    #[inline]
    pub fn set_seen_stairs(&self, seen: bool) {
        self.seenstairs.store(seen as u8, Ordering::Relaxed);
    }

    /// Whether the player carries the amulet.
    #[inline]
    pub fn has_amulet(&self) -> bool {
        self.amulet.load(Ordering::Relaxed) != 0
    }

    /// Set whether the player carries the amulet.
    #[inline]
    pub fn set_amulet(&self, carries: bool) {
        self.amulet.store(carries as u8, Ordering::Relaxed);
    }

    /// Find a floor cell in the live level to place something, optionally
    /// avoiding monsters.
    ///
    /// If `room_idx` is `None` a random room slot is tried each iteration via
    /// [`Level::rnd_room`]; otherwise the cell is chosen inside that room. The
    /// candidate cell is validated against the level's tile map and the
    /// per-cell monster occupancy grid. Returns the chosen cell, or `None` when
    /// `limit` (if nonzero) attempts are exhausted.
    pub(crate) fn find_floor(
        &self,
        room_idx: Option<usize>,
        limit: i32,
        monst: bool,
        random: &mut Random,
    ) -> Option<IVec2> {
        self.with_level(|level| {
            let mut cnt = limit;
            // Safety bound: unlimited scans must eventually give up rather than
            // hang level generation on a packed level.
            let mut guard = 0u32;
            loop {
                if limit != 0 {
                    if cnt == 0 {
                        return None;
                    }
                    cnt -= 1;
                }
                guard += 1;
                if guard > 1_000_000 {
                    return None;
                }

                let idx = room_idx.unwrap_or_else(|| level.rnd_room(random));
                let room = &level.rooms[idx];
                let expected_tile = if room.is_maze() {
                    Tile::Passage
                } else {
                    Tile::Floor
                };
                let pos = level.rnd_pos(room, random);

                // The candidate cell is validated against the map tile
                // directly; an object overlay does not count as a free cell.
                let tile = level.tile_at(pos.y as usize, pos.x as usize);

                if monst {
                    let occupied = self
                        .monster_map
                        .at(pos.y as usize, pos.x as usize)
                        .is_some();
                    if !occupied && tile.is_walkable() {
                        return Some(pos);
                    }
                } else if tile == expected_tile {
                    return Some(pos);
                }
            }
        })
    }
}

/// Process-wide dungeon singleton.
pub static DUNGEON: Dungeon = Dungeon::empty();

// ---------------------------------------------------------------------------
// Dungeon-global accessors
// ---------------------------------------------------------------------------
//
// Small helpers so callers read/update the dungeon counters without touching
// the singleton directly.

/// Raise the recorded maximum dungeon depth to at least `depth`.
pub(crate) fn record_max_depth(depth: i32) {
    DUNGEON.record_max_depth(depth);
}

/// The highest dungeon depth reached so far.
pub(crate) fn max_depth() -> i32 {
    DUNGEON.max_depth()
}

/// Set the recorded maximum dungeon depth.
pub(crate) fn set_max_depth(depth: i32) {
    DUNGEON.set_max_depth(depth);
}

/// The current `no_food` counter.
pub(crate) fn no_food() -> i32 {
    DUNGEON.no_food()
}

/// Set the `no_food` counter.
pub(crate) fn set_no_food(value: i32) {
    DUNGEON.set_no_food(value);
}

/// Increment the `no_food` counter.
pub(crate) fn bump_no_food() {
    DUNGEON.bump_no_food();
}

#[cfg(test)]
mod tests {
    #[test]
    fn lifecycle_and_strings_are_independent_and_callbacks_are_lock_free() {
        let first = super::Dungeon::empty();
        let second = super::Dungeon::empty();
        assert!(first.playing());
        assert_eq!(first.home(), "");
        assert_eq!(first.file_name(), "");
        assert_eq!(*first.release.read().unwrap(), "");
        assert_eq!(first.release(), crate::vers::DEFAULT_RELEASE);
        assert_eq!(*first.release.read().unwrap(), crate::vers::DEFAULT_RELEASE);
        first.set_playing(false);
        first.set_home("/custom/".to_owned());
        first.set_file_name("custom.save".to_owned());
        first.set_release("custom-version".to_owned());
        first.with_release(|version| {
            assert!(first.release.try_write().is_ok());
            first.set_release("changed-in-callback".to_owned());
            assert_eq!(version, "custom-version");
        });
        assert_eq!(first.release(), "changed-in-callback");
        first.set_release(String::new());
        assert_eq!(*first.release.read().unwrap(), "");
        assert_eq!(first.release(), crate::vers::DEFAULT_RELEASE);
        assert!(!first.playing());
        assert!(second.playing());
        assert_eq!(second.home(), "");
        assert_eq!(second.file_name(), "");
        assert_eq!(*second.release.read().unwrap(), "");
    }
    #[test]
    fn option_and_command_defaults_are_independent() {
        use std::sync::atomic::Ordering;
        let first = super::Dungeon::empty();
        let second = super::Dungeon::empty();
        assert!(!first.fight_flush());
        assert!(!first.jump());
        assert!(!first.passgo());
        assert!(first.see_floor());
        assert!(first.tombstone());
        assert_eq!(first.command_state.firstmove.load(Ordering::Relaxed), 0);
        assert_eq!(first.lamp_history.get(), (glam::IVec2::ZERO, None));
        first.set_fight_flush(true);
        first.set_jump(true);
        first.set_passgo(true);
        first.set_see_floor(false);
        first.set_tombstone(false);
        first.command_state.firstmove.store(1, Ordering::Relaxed);
        first.lamp_history.set(glam::IVec2::new(5, 6), Some(2));
        assert!(first.fight_flush() && first.jump() && first.passgo());
        assert!(!first.see_floor() && !first.tombstone());
        assert!(!second.fight_flush() && !second.jump() && !second.passgo());
        assert!(second.see_floor() && second.tombstone());
        assert_eq!(second.command_state.firstmove.load(Ordering::Relaxed), 0);
        assert_eq!(second.lamp_history.get(), (glam::IVec2::ZERO, None));
    }

    #[test]
    fn lamp_history_copies_release_guards_and_recover_poison() {
        let history = super::LampHistory::new();
        history.set(glam::IVec2::new(4, 5), Some(3));
        let copied = history.get();
        assert!(history.0.try_lock().is_ok());
        history.set(glam::IVec2::new(7, 8), None);
        assert_eq!(copied, (glam::IVec2::new(4, 5), Some(3)));
        let panic = std::panic::catch_unwind(|| {
            let mut guard = history.0.lock().unwrap();
            *guard = (glam::IVec2::new(9, 10), Some(1));
            panic!("cancelled history update");
        });
        assert!(panic.is_err());
        assert_eq!(history.get(), (glam::IVec2::new(9, 10), Some(1)));
        history.set(glam::IVec2::ZERO, None);
        assert_eq!(history.get(), (glam::IVec2::ZERO, None));
    }

    #[test]
    fn concurrent_history_reads_never_mix_position_and_room() {
        let history = std::sync::Arc::new(super::LampHistory::new());
        history.set(glam::IVec2::new(0, 0), Some(0));
        let writer = history.clone();
        let thread = std::thread::spawn(move || {
            for i in 0..1000 {
                writer.set(glam::IVec2::new(i, -i), Some(i as usize));
            }
        });
        for _ in 0..1000 {
            let (position, room) = history.get();
            assert_eq!(room, Some(position.x as usize));
            assert_eq!(position.y, -position.x);
        }
        thread.join().unwrap();
    }

    #[test]
    fn random_streams_and_wizard_mode_belong_to_each_dungeon() {
        let first = Dungeon::empty();
        let second = Dungeon::empty();
        let mut expected = crate::rnd::Random::new();
        expected.set_seed(12345);
        second.random.lock().unwrap().set_seed(12345);

        first.set_wizard_mode(1);
        assert_eq!(second.wizard_mode(), 0);
        for seed in [33, 44, 55] {
            let mut first_random = first.random.lock().unwrap();
            first_random.set_seed(seed);
            first_random.rnd(1000);
            assert_eq!(second.random.lock().unwrap().rnd(1000), expected.rnd(1000));
        }
    }

    #[test]
    fn metadata_and_score_resources_are_independent() {
        use std::io::{Read, Seek, SeekFrom, Write};
        use std::os::unix::io::AsRawFd;
        use std::os::unix::fs::PermissionsExt;
        let first = super::Dungeon::empty();
        let second = super::Dungeon::empty();
        assert_eq!(first.seed_metadata(), 0);
        assert_eq!(first.inventory_display_index(), 0);
        first.set_seed_metadata(-42);
        first.set_inventory_display_index(-99);
        assert_eq!(first.seed_metadata(), -42);
        assert_eq!(first.inventory_display_index(), -99);
        assert_eq!(second.seed_metadata(), 0);
        assert_eq!(second.inventory_display_index(), 0);

        let path = std::env::temp_dir().join(format!("rogue-score-owner-{}-{}.dat",
            std::process::id(), std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
        let other_path = path.with_extension("other");
        let invalid_path = path.with_extension("missing-directory").join("scores");
        second.open_score(&invalid_path, true);
        assert!(second.with_score_file(|_| ()).is_none());
        assert!(second.score_file.try_lock().is_ok());
        first.open_score(&path, false);
        assert!(!path.exists());
        assert!(first.with_score_file(|_| ()).is_none());
        first.open_score(&path, true);
        assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o664);
        let descriptor = first.with_score_file(|file| {
            file.write_all(b"preserved").unwrap();
            file.as_raw_fd()
        }).unwrap();
        assert!(first.score_file.try_lock().is_ok());
        assert!(second.with_score_file(|_| ()).is_none());
        first.open_score(&other_path, true);
        first.with_score_file(|file| {
            assert_eq!(file.as_raw_fd(), descriptor);
            assert_eq!(file.stream_position().unwrap(), 0);
            let mut text = String::new();
            file.read_to_string(&mut text).unwrap();
            assert_eq!(text, "preserved");
        });
        assert!(!other_path.exists(), "already-open owner must not reopen another path");
        second.open_score(&other_path, true);
        second.with_score_file(|file| { file.write_all(b"other").unwrap(); });
        assert!(second.score_file.try_lock().is_ok());
        assert_eq!(std::fs::read(&path).unwrap(), b"preserved");
        first.with_score_file(|file| { file.seek(SeekFrom::Start(0)).unwrap(); });
        first.open_score(&path, false);
        assert!(first.with_score_file(|_| ()).is_none());
        drop(first);
        drop(second);
        std::fs::remove_file(path).unwrap();
        std::fs::remove_file(other_path).unwrap();
    }
    use super::Dungeon;

    #[test]
    fn stack_group_counters_are_owned_by_each_dungeon() {
        use std::sync::atomic::Ordering::Relaxed;
        let first = Dungeon::empty();
        let second = Dungeon::empty();
        assert_eq!(first.group.fetch_add(1, Relaxed), 2);
        assert_eq!(first.group.fetch_add(1, Relaxed), 3);
        assert_eq!(second.group.load(Relaxed), 2);
        second.group.store(first.group.load(Relaxed), Relaxed);
        assert_eq!(second.group.fetch_add(1, Relaxed), 4);
        assert_eq!(first.group.load(Relaxed), 4);
    }

    #[test]
    fn inventory_accounting_is_owned_by_each_player() {
        use std::sync::atomic::Ordering::Relaxed;

        let first = Dungeon::empty();
        let second = Dungeon::empty();
        first.player.inpack.store(3, Relaxed);
        let letter = crate::item::pack::pack_char(&first.player.pack_used);
        assert_eq!(letter, b'a');
        assert_eq!(second.player.inpack.load(Relaxed), 0);
        assert_eq!(*second.player.pack_used.lock().unwrap(), [0; 26]);

        let saved_letters = *first.player.pack_used.lock().unwrap();
        second.player.inpack.store(first.player.inpack.load(Relaxed), Relaxed);
        *second.player.pack_used.lock().unwrap() = saved_letters;
        first.player.inpack.store(0, Relaxed);
        *first.player.pack_used.lock().unwrap() = [0; 26];
        assert_eq!(second.player.inpack.load(Relaxed), 3);
        assert_eq!(second.player.pack_used.lock().unwrap()[0], 1);
        assert_eq!(crate::item::pack::pack_char(&second.player.pack_used), b'b');
    }

    #[test]
    fn player_progress_is_owned_by_each_dungeon() {
        use std::sync::atomic::Ordering::Relaxed;

        let first = Dungeon::empty();
        let second = Dungeon::empty();
        let defaults = first.player.max_stats();
        assert_eq!(defaults.strength, 16);
        assert_eq!(defaults.level, 1);
        assert_eq!(defaults.armor, 10);
        assert_eq!(defaults.hit_points, 12);
        assert_eq!(defaults.max_hit_points, 12);
        assert_eq!(&defaults.damage[..4], b"1x4\0");
        first.player.purse.store(123, Relaxed);
        first.player.food_left.store(456, Relaxed);
        first.player.hungry_state.store(2, Relaxed);
        first.player.quiet.store(7, Relaxed);
        first.player.with_max_stats_mut(|stats| stats.strength = 20);
        assert_eq!(second.player.purse.load(Relaxed), 0);
        assert_eq!(second.player.food_left.load(Relaxed), 0);
        assert_eq!(second.player.hungry_state.load(Relaxed), 0);
        assert_eq!(second.player.quiet.load(Relaxed), 0);
        assert_eq!(second.player.max_stats().strength, 16);

        let restored = Dungeon::empty();
        restored.player.purse.store(first.player.purse.load(Relaxed), Relaxed);
        restored.player.food_left.store(first.player.food_left.load(Relaxed), Relaxed);
        restored.player.hungry_state.store(first.player.hungry_state.load(Relaxed), Relaxed);
        restored.player.quiet.store(first.player.quiet.load(Relaxed), Relaxed);
        restored.player.set_max_stats(first.player.max_stats());
        first.player.with_max_stats_mut(|stats| stats.strength = 18);
        assert_eq!(restored.player.purse.load(Relaxed), 123);
        assert_eq!(restored.player.food_left.load(Relaxed), 456);
        assert_eq!(restored.player.hungry_state.load(Relaxed), 2);
        assert_eq!(restored.player.quiet.load(Relaxed), 7);
        assert_eq!(restored.player.max_stats().strength, 20);
    }

    #[test]
    fn wand_tables_are_owned_by_each_dungeon() {
        let first = Dungeon::empty();
        let second = Dungeon::empty();
        assert_eq!(first.ws_made(), [""; 14]);
        assert_eq!(first.ws_type(), [""; 14]);

        let mut materials = first.ws_made();
        let mut kinds = first.ws_type();
        materials[0] = "oaken";
        kinds[0] = "staff";
        first.set_ws_made(materials);
        first.set_ws_type(kinds);
        materials[0] = "iron";
        kinds[0] = "wand";
        assert_eq!(materials[0], "iron");
        assert_eq!(kinds[0], "wand");
        assert_eq!(first.ws_made()[0], "oaken");
        assert_eq!(first.ws_type()[0], "staff");
        assert_eq!(second.ws_made(), [""; 14]);
        assert_eq!(second.ws_type(), [""; 14]);

        let restored = Dungeon::empty();
        restored.set_ws_made(first.ws_made());
        restored.set_ws_type(first.ws_type());
        first.set_ws_made([""; 14]);
        first.set_ws_type([""; 14]);
        assert_eq!(first.ws_made(), [""; 14]);
        assert_eq!(first.ws_type(), [""; 14]);
        restored.set_current_depth(2);
        assert_eq!(restored.ws_made()[0], "oaken");
        assert_eq!(restored.ws_type()[0], "staff");
    }

    #[test]
    fn appearance_tables_are_owned_by_each_dungeon() {
        let first = Dungeon::empty();
        let second = Dungeon::empty();
        assert_eq!(first.p_colors(), [""; 14]);
        assert_eq!(first.r_stones(), [""; 14]);

        let mut colors = first.p_colors();
        colors[0] = "red";
        let mut stones = first.r_stones();
        stones[0] = "agate";
        first.set_p_colors(colors);
        first.set_r_stones(stones);
        colors[0] = "blue";
        stones[0] = "diamond";
        assert_eq!(colors[0], "blue");
        assert_eq!(stones[0], "diamond");
        assert_eq!(first.p_colors()[0], "red");
        assert_eq!(first.r_stones()[0], "agate");
        assert_eq!(second.p_colors(), [""; 14]);
        assert_eq!(second.r_stones(), [""; 14]);

        let restored = Dungeon::empty();
        restored.set_p_colors(first.p_colors());
        restored.set_r_stones(first.r_stones());
        first.set_p_colors([""; 14]);
        first.set_r_stones([""; 14]);
        assert_eq!(restored.p_colors()[0], "red");
        assert_eq!(restored.r_stones()[0], "agate");
        assert_eq!(first.p_colors(), [""; 14]);
        assert_eq!(first.r_stones(), [""; 14]);
    }

    #[test]
    fn player_names_are_owned_by_each_dungeon() {
        let first = Dungeon::empty();
        let second = Dungeon::empty();
        assert_eq!(first.whoami(), "");
        first.set_whoami("Ada".to_owned());
        assert_eq!(first.whoami(), "Ada");
        assert_eq!(second.whoami(), "");

        let mut snapshot = first.whoami();
        snapshot.push_str(" Lovelace");
        assert_eq!(first.whoami(), "Ada");
        let restored = Dungeon::empty();
        restored.set_whoami(snapshot);
        assert_eq!(restored.whoami(), "Ada Lovelace");
        first.set_whoami(String::new());
        assert_eq!(first.whoami(), "");
        assert_eq!(restored.whoami(), "Ada Lovelace");
    }

    #[test]
    fn fruit_names_are_owned_by_each_dungeon() {
        let first = Dungeon::empty();
        let second = Dungeon::empty();
        assert_eq!(first.fruit(), "slime-mold");
        first.set_fruit("mango".to_owned());
        assert_eq!(first.fruit(), "mango");
        assert_eq!(second.fruit(), "slime-mold");

        let restored = Dungeon::empty();
        restored.set_fruit(first.fruit());
        assert_eq!(restored.fruit(), "mango");
        first.set_fruit(String::new());
        assert_eq!(first.fruit(), "slime-mold");
        assert_eq!(restored.fruit(), "mango");
    }

    #[test]
    fn scroll_names_are_owned_by_each_dungeon() {
        let first = Dungeon::empty();
        let second = Dungeon::empty();
        assert_eq!(first.scroll_name_count(), 0);
        assert_eq!(first.scroll_name(usize::MAX), "");

        first.set_scroll_names(vec!["foo bar".to_owned(), "baz".to_owned()]);
        second.set_scroll_name(2, "quux".to_owned());
        assert_eq!(first.scroll_name(0), "foo bar");
        assert_eq!(first.scroll_name_count(), 2);
        assert_eq!(second.scroll_names(), vec!["", "", "quux"]);

        let mut snapshot = first.scroll_names();
        snapshot[0] = "changed".to_owned();
        assert_eq!(first.scroll_name(0), "foo bar");

        // A shorter restored table replaces old entries rather than leaving
        // labels from the previous game behind.
        let restored = Dungeon::empty();
        restored.set_scroll_names(snapshot.clone());
        assert_eq!(restored.scroll_names(), snapshot);
        first.set_scroll_names(vec!["replacement".to_owned()]);
        assert_eq!(first.scroll_name(1), "");
        first.with_level_mut(|level| level.depth = 2);
        assert_eq!(first.scroll_name(0), "replacement");
        assert_eq!(second.scroll_name(2), "quux");
    }

    #[test]
    fn players_are_owned_by_each_dungeon() {
        use crate::entity::player::MonsterFlags;
        use glam::IVec2;

        let first = Dungeon::empty();
        let second = Dungeon::empty();
        let weapon = first.objects.new_item_id();
        first.player.set_pos(IVec2::new(3, 4));
        first.player.set_room(Some(2));
        first.player.add_flag(MonsterFlags::BLIND);
        first.player.with_stats_mut(|stats| stats.hit_points = 7);
        first.player.push_pack_front(weapon);
        first.player.set_weapon_id(Some(weapon));

        assert_eq!(second.player.pos(), IVec2::ZERO);
        assert_eq!(second.player.room(), None);
        assert!(!second.player.has_flag(MonsterFlags::BLIND));
        assert_eq!(second.player.stats().hit_points, 0);
        assert!(second.player.pack().is_empty());
        assert_eq!(second.player.weapon_id(), None);

        second.player.set_pos(IVec2::new(5, 6));
        assert_eq!(first.player.pos(), IVec2::new(3, 4));
        assert_eq!(first.player.room(), Some(2));
        assert!(first.player.has_flag(MonsterFlags::BLIND));
        assert_eq!(first.player.stats().hit_points, 7);
        assert_eq!(first.player.pack(), vec![weapon]);
        assert_eq!(first.player.weapon_id(), Some(weapon));
    }

    #[test]
    fn clear_items_removes_only_floor_objects_and_is_repeatable() {
        use crate::entity::player::{Thing, ThingObject};
        let dungeon = Dungeon::empty();
        let floor = dungeon.objects.insert(Thing::object(ThingObject::default()));
        let stale = dungeon.objects.insert(Thing::object(ThingObject::default()));
        dungeon.objects.remove(stale);
        let unrelated = dungeon.objects.insert(Thing::object(ThingObject::default()));
        dungeon.with_level_mut(|level| {
            level.add_item(floor);
            level.add_item(stale);
            level.add_item(floor);
        });

        dungeon.clear_items();
        assert!(dungeon.with_level(|level| level.item_ids().is_empty()));
        assert!(!dungeon.objects.contains(floor));
        assert!(dungeon.objects.contains(unrelated));
        dungeon.clear_items();
        assert!(dungeon.objects.contains(unrelated));
        dungeon.objects.remove(unrelated);
    }

    #[test]
    fn object_arenas_are_owned_by_each_dungeon() {
        let first = Dungeon::empty();
        let second = Dungeon::empty();
        let id = first.objects.new_item_id();
        assert!(first.objects.contains(id));
        assert!(second.objects.is_empty());
        assert!(!second.objects.contains(id));
        first.with_level_mut(|level| level.add_item(id));
        second.clear_items();
        assert!(first.objects.contains(id));
        first.clear_items();
        assert!(first.objects.is_empty());
    }

    #[test]
    fn level_initializes_once_and_shares_scoped_views() {
        let dungeon = Dungeon::empty();

        // A mutation through `with_level_mut` is visible to a later
        // `with_level`, confirming both scoped views observe the same
        // lazily-created level.
        dungeon.with_level_mut(|level| level.depth = 7);
        assert_eq!(dungeon.with_level(|level| level.depth), 7);
    }

    #[test]
    fn counters_round_trip() {
        let dungeon = Dungeon::empty();
        dungeon.record_max_depth(3);
        dungeon.record_max_depth(2);
        assert_eq!(dungeon.max_depth(), 3);
        dungeon.set_max_depth(9);
        assert_eq!(dungeon.max_depth(), 9);

        assert_eq!(dungeon.no_food(), 0);
        assert_eq!(dungeon.bump_no_food(), 1);
        dungeon.set_no_food(5);
        assert_eq!(dungeon.no_food(), 5);

        dungeon.set_ntraps(4);
        assert_eq!(dungeon.ntraps(), 4);
        assert!(!dungeon.seen_stairs());
        dungeon.set_seen_stairs(true);
        assert!(dungeon.seen_stairs());
        assert!(!dungeon.has_amulet());
        dungeon.set_amulet(true);
        assert!(dungeon.has_amulet());
    }
}