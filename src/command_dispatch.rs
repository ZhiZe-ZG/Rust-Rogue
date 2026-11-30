//! Runtime command dispatch.
//!
//! Executes player commands and owns the gameplay helpers used by the main loop.

use crate::command::Command;
use crate::config::GameConfig;
use crate::daemon::{do_daemons, do_fuses};
use crate::direction::Direction;
use crate::draw::{add_pass, look};
use crate::entity::chase::{diag_ok, see_monst};
use crate::entity::player::{do_move, do_run, MonsterFlags, ObjectFlags, Thing};
use crate::game::globals::{arm_info, pot_info, ring_info, scr_info, weap_info, ws_info};
use crate::help::{help, identify};
use crate::item::arena::{new_item_id, ThingId};
use crate::item::armor::{take_off, wear};
use crate::item::item_type::{ItemFilter, ItemType};
use crate::item::pack::{add_pack_id, get_item_id, inventory, pick_up, picky_inven};
use crate::item::potions::{quaff, raise_level, turn_see};
use crate::item::rings::{ring_off, ring_on};
use crate::item::scrolls::read_scroll;
use crate::item::sticks::do_zap;
use crate::item::things::{drop, inv_name_id};
use crate::item::weapons::{init_weapon, missile, wield};
use crate::dungeon::DUNGEON;
use crate::misc::{eat, get_dir};
use crate::options::read_line;
use crate::rip::total_winner;
use crate::rnd::{Random, RNG};
use crate::save::save_game;
use crate::startup::{quit, shell};
use crate::ui::output::{self, addmsg_str, endmsg, msg_str, status};
use crate::wizard::{create_obj, show_map, teleport, whatis};
use glam::IVec2;
use std::sync::atomic::{AtomicI32, AtomicU8, Ordering};
use std::sync::Mutex;
// ─── Constants ────────────────────────────────────────────────────────────────

const F_REAL: u8 = 0x10u8 as u8;

// Weapon/armor kinds for the wizard ('^I' = CTRL-I) cheat
const TWOSWORD: i32 = 5;
const PLATE_MAIL: i32 = 7;

// Delayed-action phases
const BEFORE: i32 = 1;
const AFTER: i32 = 2;

/// Wizard-mode: the preprocessor conditional in the C code is replaced by a
/// runtime check through `crate::wizard::is_wizard()`. All wizard helpers are
/// always compiled in, matching the other gameplay modules.
const MASTER: bool = true;

// ─── Command-local persistent state ──────────────────────────────────────────

/// A copyable command value whose lock never escapes an individual access.
/// Recover poisoned locks so a cancelled callback cannot disable command input.
pub struct CommandValue<T: Copy>(Mutex<T>);

impl<T: Copy> CommandValue<T> {
    pub const fn new(value: T) -> Self {
        Self(Mutex::new(value))
    }

    pub fn get(&self) -> T {
        *self.0.lock().unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    pub fn set(&self, value: T) {
        *self.0.lock().unwrap_or_else(|poisoned| poisoned.into_inner()) = value;
    }
}

/// Dungeon-owned command history, transient repeat state, and action delays.
pub struct CommandState {
    pub firstmove: AtomicU8,
    pub door_stop: AtomicU8,
    pub runch: CommandValue<Direction>,
    pub again: AtomicU8,
    pub count: AtomicI32,
    /// Movement-only delay; other commands remain available.
    pub no_move: AtomicI32,
    /// Dispatch delay; even the recovery turn does not read input.
    pub no_command: AtomicI32,
    pub move_on: CommandValue<bool>,
    pub last_comm: CommandValue<Command>,
    pub last_dir: CommandValue<Direction>,
    pub last_pick: CommandValue<Option<ThingId>>,
    pub l_last_comm: CommandValue<Command>,
    pub l_last_dir: CommandValue<Direction>,
    pub l_last_pick: CommandValue<Option<ThingId>>,
    pub(crate) repeat_command: CommandValue<Command>,
    pub(crate) run_command: CommandValue<Command>,
    pub(crate) new_count: CommandValue<bool>,
}

impl CommandState {
    pub const fn new() -> Self {
        Self {
            firstmove: AtomicU8::new(0),
            door_stop: AtomicU8::new(0),
            runch: CommandValue::new(Direction::None),
            again: AtomicU8::new(0),
            count: AtomicI32::new(0),
            no_move: AtomicI32::new(0),
            no_command: AtomicI32::new(0),
            move_on: CommandValue::new(false),
            last_comm: CommandValue::new(Command::UnknownKey),
            last_dir: CommandValue::new(Direction::None),
            last_pick: CommandValue::new(None),
            l_last_comm: CommandValue::new(Command::UnknownKey),
            l_last_dir: CommandValue::new(Direction::None),
            l_last_pick: CommandValue::new(None),
            repeat_command: CommandValue::new(Command::UnknownKey),
            run_command: CommandValue::new(Command::UnknownKey),
            new_count: CommandValue::new(false),
        }
    }

    /// Reuse a direction only while replaying a command with direction history.
    pub(crate) fn repeated_direction(&self) -> Option<Direction> {
        let direction = self.last_dir.get();
        (self.again.load(Ordering::Relaxed) != 0 && direction != Direction::None)
            .then_some(direction)
    }

    fn remember_command(&self, command: Command) {
        self.l_last_comm.set(self.last_comm.get());
        self.l_last_dir.set(self.last_dir.get());
        self.l_last_pick.set(self.last_pick.get());
        self.last_comm.set(command);
        self.last_dir.set(Direction::None);
        self.last_pick.set(None);
    }

    fn cancel_repetition(&self) {
        self.count.store(0, Ordering::Relaxed);
        self.again.store(0, Ordering::Relaxed);
    }

    /// Only fresh input clears move-on mode; automatic turns retain it.
    fn next_command(&self, automatic: bool, direction: Direction, read: impl FnOnce() -> Command) -> Command {
        if automatic {
            Command::Move(direction)
        } else if self.count.load(Ordering::Relaxed) != 0 {
            self.repeat_command.get()
        } else {
            let command = read();
            self.move_on.set(false);
            command
        }
    }
}

impl Default for CommandState {
    fn default() -> Self {
        Self::new()
    }
}

fn begin_run_prefix(firstmove: &AtomicU8, stop_at_door: &AtomicU8, blind: bool) {
    if !blind {
        stop_at_door.store(1, Ordering::Relaxed);
        firstmove.store(1, Ordering::Relaxed);
    }
}

// ─── Extern C globals ─────────────────────────────────────────────────────────

use crate::game::globals::{
    e_levels,
    monsters, vf_hit,
    after, has_hit,
    kamikaze, max_hit,
    running, terse, to_death,
};

// ─── Extern C functions called from this module ───────────────────────────────

// ─── Module-local helpers ─────────────────────────────────────────────────────

#[inline]
fn hero_pos() -> IVec2 {
    DUNGEON.player.pos()
}

#[inline]
fn player_has(flag: MonsterFlags) -> bool {
    DUNGEON.player.has_flag(flag)
}

/// Copy a string slice into an owned [`String`].
#[inline]
fn cstr_at(s: &str) -> String {
    s.to_owned()
}

// ─── command() ────────────────────────────────────────────────────────────────

/// command:
/// Process the user commands.
///
/// Uses globals: player, has_hit, running,
/// purse, hero, jump, after,
/// to_death, lvl_obj,
/// terse, mlist (via moat), max_hit, mp/t_flags (via to_death),
/// release, amulet, level, seenstairs,
/// tr_name, inpack, food_left, equipment.
/// Message state is owned by `crate::ui::terminal::UI`.
/// Repeat counts and command history are owned by the supplied `CommandState`.
/// Wizard mode is queried and updated through `crate::wizard` accessors.
pub(crate) unsafe fn do_command(command_state: &CommandState) {
    let mut ntimes = initial_move_budget(player_has(MonsterFlags::HASTE));

    /*
     * Let the daemons start up
     */
    do_daemons(BEFORE, &mut RNG.lock().unwrap());
    do_fuses(BEFORE, &mut RNG.lock().unwrap());
    if crate::startup::exit_requested() {
        return;
    }

    while ntimes > 0 {
        ntimes -= 1;
        command_state.again.store(0, Ordering::Relaxed);
        // Level transitions can retry this command before the AFTER daemon
        // phase, so let the UI repaint a changed level before look/input.
        crate::daemon::Daemon::UiRender.run(0, &mut RNG.lock().unwrap());
        if has_hit != 0 {
            look(false as u8, &mut RNG.lock().unwrap(), DUNGEON.see_floor_atomic(), DUNGEON.jump_atomic(), &command_state.firstmove, &command_state.door_stop, &command_state.runch, &DUNGEON.lamp_history);
            endmsg();
            has_hit = false as u8;
        }

        look(true as u8, &mut RNG.lock().unwrap(), DUNGEON.see_floor_atomic(), DUNGEON.jump_atomic(), &command_state.firstmove, &command_state.door_stop, &command_state.runch, &DUNGEON.lamp_history);
        if running == 0 {
            command_state.door_stop.store(0, Ordering::Relaxed);
        }
        crate::daemon::Daemon::UiRender.run(0, &mut RNG.lock().unwrap());
        let hero = hero_pos();
        crate::ui::terminal::UI.move_cursor(IVec2::new(hero.x, hero.y));
        if !((running != 0 || command_state.count.load(Ordering::Relaxed) != 0) && DUNGEON.jump_atomic().load(Ordering::Relaxed) != 0) {
            output::refresh(); // Draw screen
        }
        let mut pickup = None;
        after = true as u8;

        /*
         * Read command or continue run
         */
        let (mut command, can_dispatch) = read_command(command_state);
        if crate::startup::exit_requested() {
            return;
        }
        if can_dispatch {
            /*
             * execute a command
             */
            if command_state.count.load(Ordering::Relaxed) != 0 && running == 0 {
                command_state.count.fetch_sub(1, Ordering::Relaxed);
            }
            if !matches!(command, Command::Again | Command::Escape)
                && running == 0
                && command_state.count.load(Ordering::Relaxed) == 0
                && to_death == 0
            {
                command_state.remember_command(command);
            }

            // ── Command dispatch ────────────────────────────────────────────
            // The C code uses `goto over` from a few arms; we emulate it with
            // a labelled loop: arms that re-dispatch set `ch` and `continue`.
            'dispatch: loop {
                // Item/UI callbacks may mutate the live metadata. Never lend
                // those tables across a reentrant command.
                let arm_names = (&*(&raw const arm_info)).clone();
                let pot_names = (&*(&raw const pot_info)).clone();
                let ring_names = (&*(&raw const ring_info)).clone();
                let scr_names = (&*(&raw const scr_info)).clone();
                let weap_names = (&*(&raw const weap_info)).clone();
                let ws_names = (&*(&raw const ws_info)).clone();
                match command {
                    Command::Pickup => {
                        let hero = hero_pos();
                        let mut found_obj: Option<ThingId> = None;
                        for obj in crate::game::item_ids() {
                            if crate::item::arena::with_object(&DUNGEON.objects, obj, |o| {
                                o.o_pos.y == hero.y && o.o_pos.x == hero.x
                            })
                            .unwrap_or(false)
                            {
                                found_obj = Some(obj);
                                break;
                            }
                        }

                        if let Some(obj) = found_obj {
                            if levit_check() == 0 {
                                let code =
                                    crate::item::arena::with_object(&DUNGEON.objects, obj, |o| o.o_type.code())
                                        .unwrap_or(0);
                                pick_up(code as u8, &DUNGEON, &DUNGEON.player.inpack, command_state.move_on.get(),
                                    &DUNGEON.player.pack_used, &DUNGEON.player.purse, terse, true,
                                    &arm_names, &pot_names, &ring_names, &scr_names,
                                    &weap_names, &ws_names);
                            }
                        } else {
                            if terse == 0 {
                                addmsg_str("there is ");
                            }
                            addmsg_str("nothing here");
                            if terse == 0 {
                                addmsg_str(" to pick up");
                            }
                            endmsg();
                        }
                    }
                    Command::Shell => shell(),
                    Command::Move(direction) => {
                        let movement_delta = direction.delta();
                        pickup = do_move(
                            movement_delta.y, movement_delta.x, &DUNGEON,
                            &mut RNG.lock().unwrap(), &command_state.firstmove, &command_state.no_move,
                            &raw mut after, &raw mut running, &raw mut to_death,
                            DUNGEON.passgo_atomic(), &command_state.runch, &DUNGEON.lamp_history,
                            &command_state.count, &command_state.no_command,
                            &DUNGEON.group, &raw mut has_hit, &raw const weap_info,
                            &terse, &DUNGEON.player.max_stats, &DUNGEON.player.quiet,
                            &raw mut kamikaze, &raw mut vf_hit, DUNGEON.fight_flush_atomic(),
                            &raw mut monsters, &e_levels,
                            DUNGEON.jump_atomic(),
                            DUNGEON.see_floor_atomic(),
                            &command_state.door_stop,
                        );
                    }
                    Command::Run(direction) => do_run(
                        direction, &raw mut running, &raw mut after, &command_state.runch,
                    ),
                    Command::RunPrefix(direction) => {
                        begin_run_prefix(&command_state.firstmove, &command_state.door_stop, player_has(MonsterFlags::BLIND));
                        command = if command_state.count.load(Ordering::Relaxed) != 0 && !command_state.new_count.get() {
                            command_state.run_command.get()
                        } else {
                            let run = Command::Run(direction);
                            command_state.run_command.set(run);
                            run
                        };
                        continue 'dispatch;
                    }
                    Command::Fire | Command::FireKamikaze => {
                        if command == Command::FireKamikaze {
                            kamikaze = true as u8;
                        }
                        if let Some(choice) = get_dir(command_state) {
                            let hero = hero_pos();
                            let delta = hero + choice.delta;
                            let mp = crate::game::monster_id_at(delta.y, delta.x);
                            let no_monster = match mp {
                                None => true,
                                Some(id) => {
                                    see_monst(id, &DUNGEON) == 0 && !player_has(MonsterFlags::SEEMONST)
                                }
                            };
                            if no_monster {
                                if terse == 0 {
                                    addmsg_str("I see ");
                                }
                                msg_str("no monster there");
                                after = false as u8;
                            } else if diag_ok(hero_pos(), delta, &DUNGEON) != 0 {
                                to_death = true as u8;
                                max_hit = 0;
                                if let Some(id) = mp {
                                    crate::game::DUNGEON.monster_list.with_mut(id, |t| {
                                        if let Thing::Monster { data } = t {
                                            data.t_flags.insert(MonsterFlags::TARGET);
                                        }
                                    });
                                }
                                command_state.runch.set(choice.direction);
                                command = Command::Move(choice.direction);
                                continue 'dispatch;
                            }
                        } else {
                            after = false as u8;
                        }
                    }
                    Command::Throw => {
                        if let Some(choice) = get_dir(command_state) {
                            missile(
                                choice.delta.y,
                                choice.delta.x,
                                &raw mut has_hit,
                                &mut RNG.lock().unwrap(),
                                &DUNGEON, terse, &weap_names, &raw mut after, command_state.again.load(Ordering::Relaxed),
                                &DUNGEON.player.inpack, command_state.l_last_comm.get(), command_state.l_last_dir.get(), command_state.l_last_pick.get(),
                                &command_state.last_comm, &command_state.last_dir, &command_state.last_pick,
                                &crate::ui::terminal::UI.mpos, &crate::ui::terminal::UI.msg_esc,
                                &DUNGEON.player.pack_used, true, &arm_names, &pot_names,
                                &ring_names, &scr_names, &ws_names,
                                &command_state.count, &DUNGEON.player.quiet, &raw mut to_death,
                                &raw mut kamikaze, &raw mut vf_hit, DUNGEON.fight_flush_atomic(),
                                &raw mut monsters, &e_levels, &DUNGEON.player.max_stats,
                            );
                        } else {
                            after = false as u8;
                        }
                    }
                    Command::Again => {
                        if command_state.last_comm.get() == Command::UnknownKey {
                            msg_str("you haven't typed a command yet");
                            after = false as u8;
                        } else {
                            command = command_state.last_comm.get();
                            command_state.again.store(1, Ordering::Relaxed);
                            continue 'dispatch;
                        }
                    }
                    Command::Quaff => {
                        let levels = e_levels;
                        let fruit = DUNGEON.fruit();
                        quaff(&mut RNG.lock().unwrap(), &DUNGEON, &crate::ui::terminal::UI,
                            &raw mut pot_info as *mut [_], &raw mut after, terse,
                            DUNGEON.player.max_stats().strength, &levels, &fruit, command_state.again.load(Ordering::Relaxed), &DUNGEON.player.inpack,
                            command_state.l_last_comm.get(), command_state.l_last_dir.get(), command_state.l_last_pick.get(), &command_state.last_comm,
                            &command_state.last_dir, &command_state.last_pick, &crate::ui::terminal::UI.mpos,
                            &crate::ui::terminal::UI.msg_esc, &DUNGEON.player.pack_used,
                            true, &arm_names, &ring_names, &scr_names,
                            &weap_names, &ws_names, &DUNGEON.player.max_stats,
                            &command_state.door_stop, &command_state.runch, &command_state.no_command);
                    }
                    Command::Quit => {
                        after = false as u8;
                        quit(true);
                    }
                    Command::Inventory => {
                        after = false as u8;
                        inventory(&crate::item::pack::pack_ptrs(&DUNGEON), ItemFilter::Any,
                            &DUNGEON, &crate::ui::terminal::UI.msg_esc, terse,
                            true, &arm_names, &pot_names, &ring_names,
                            &scr_names, &weap_names, &ws_names);
                    }
                    Command::InventorySelect => {
                        after = false as u8;
                        picky_inven(&DUNGEON, &crate::ui::terminal::UI.mpos, terse, true,
                            &arm_names, &pot_names, &ring_names, &scr_names,
                            &weap_names, &ws_names);
                    }
                    Command::Drop => drop(&mut RNG.lock().unwrap(), &DUNGEON,
                        &raw mut after, command_state.again.load(Ordering::Relaxed), &DUNGEON.player.inpack, command_state.l_last_comm.get(), command_state.l_last_dir.get(),
                        command_state.l_last_pick.get(), &command_state.last_comm, &command_state.last_dir,
                        &command_state.last_pick, &crate::ui::terminal::UI.mpos, &crate::ui::terminal::UI.msg_esc,
                        &DUNGEON.player.pack_used, terse, true,
                        &arm_names, &pot_names, &ring_names, &scr_names, &weap_names, &ws_names,
                        &DUNGEON.player.max_stats),
                    Command::ReadScroll => read_scroll(&mut RNG.lock().unwrap(), &DUNGEON,
                        &crate::ui::terminal::UI, &raw mut scr_info as *mut [_],
                        &weap_names, &command_state.no_command, terse, &raw mut after,
                        command_state.again.load(Ordering::Relaxed), &DUNGEON.player.inpack, command_state.l_last_comm.get(), command_state.l_last_dir.get(), command_state.l_last_pick.get(),
                        &command_state.last_comm, &command_state.last_dir, &command_state.last_pick,
                        &crate::ui::terminal::UI.mpos, &crate::ui::terminal::UI.msg_esc,
                        &DUNGEON.player.pack_used, true, &arm_names, &pot_names,
                        &ring_names, &ws_names, &raw const monsters,
                        &command_state.door_stop, &command_state.runch, &command_state.no_move),
                    Command::Eat => eat(),
                    Command::Wield => wield(&mut RNG.lock().unwrap(), &DUNGEON, terse,
                        &raw mut after, command_state.again.load(Ordering::Relaxed), command_state.l_last_comm.get(), command_state.l_last_dir.get(), command_state.l_last_pick.get(),
                        &command_state.last_comm, &command_state.last_dir, &command_state.last_pick,
                        &crate::ui::terminal::UI.mpos, &crate::ui::terminal::UI.msg_esc, true,
                        &arm_names, &pot_names, &ring_names, &scr_names, &weap_names, &ws_names,
                        &DUNGEON.player.max_stats),
                    Command::Wear => wear(&mut RNG.lock().unwrap(), &DUNGEON, terse,
                        &raw mut after, command_state.again.load(Ordering::Relaxed), command_state.l_last_comm.get(), command_state.l_last_dir.get(), command_state.l_last_pick.get(),
                        &command_state.last_comm, &command_state.last_dir, &command_state.last_pick,
                        &crate::ui::terminal::UI.mpos, &crate::ui::terminal::UI.msg_esc, true,
                        &arm_names, &pot_names, &ring_names, &scr_names, &weap_names, &ws_names),
                    Command::TakeOff => take_off(&mut RNG.lock().unwrap(), &DUNGEON,
                        terse, &raw mut after, true, &arm_names, &pot_names,
                        &ring_names, &scr_names, &weap_names, &ws_names, &DUNGEON.player.max_stats),
                    Command::RingOn => ring_on(&mut RNG.lock().unwrap(), &DUNGEON,
                        terse, &crate::ui::terminal::UI.mpos, &raw mut after, command_state.again.load(Ordering::Relaxed), command_state.l_last_comm.get(),
                        command_state.l_last_dir.get(), command_state.l_last_pick.get(), &command_state.last_comm, &command_state.last_dir,
                        &command_state.last_pick, &crate::ui::terminal::UI.msg_esc, true,
                        &arm_names, &pot_names, &ring_names, &scr_names, &weap_names, &ws_names,
                        &DUNGEON.player.max_stats),
                    Command::RingOff => ring_off(&mut RNG.lock().unwrap(), &DUNGEON,
                        terse, &crate::ui::terminal::UI.mpos, true, &arm_names, &pot_names,
                        &ring_names, &scr_names, &weap_names, &ws_names, &DUNGEON.player.max_stats),
                    Command::Options => {
                        crate::options::option_with_run_control(&command_state.door_stop, &command_state.runch);
                        after = false as u8;
                    }
                    Command::Call => {
                        call();
                        after = false as u8;
                    }
                    Command::Descend => {
                        after = false as u8;
                        d_level();
                    }
                    Command::Ascend => {
                        after = false as u8;
                        u_level();
                    }
                    Command::Help => {
                        after = false as u8;
                        help();
                    }
                    Command::Identify => {
                        after = false as u8;
                        identify();
                    }
                    Command::Search => search_with_run_control(&mut RNG.lock().unwrap(), &command_state.door_stop, &command_state.runch),
                    Command::Zap => {
                        if let Some(choice) = get_dir(command_state) {
                            do_zap(&mut RNG.lock().unwrap(), &DUNGEON,
                                &raw mut ws_info as *mut [_], &raw mut after, choice.delta, terse,
                                command_state.again.load(Ordering::Relaxed), command_state.l_last_comm.get(), command_state.l_last_dir.get(), command_state.l_last_pick.get(),
                                &command_state.last_comm, &command_state.last_dir, &command_state.last_pick,
                                &crate::ui::terminal::UI.mpos, &crate::ui::terminal::UI.msg_esc,
                                true, &arm_names, &pot_names, &ring_names,
                                &scr_names, &weap_names, &command_state.count, &DUNGEON.player.quiet,
                                &raw mut has_hit, &raw mut to_death, &raw mut kamikaze,
                                &raw mut vf_hit, DUNGEON.fight_flush_atomic(), &raw mut monsters,
                                &e_levels);
                        } else {
                            after = false as u8;
                        }
                    }
                    Command::Discover => after = false as u8,
                    Command::MessageHistory => {
                        after = false as u8;
                        msg_str(&crate::ui::terminal::UI.huh_string());
                    }
                    Command::Refresh => {
                        after = false as u8;
                        output::refresh();
                    }
                    Command::Version => {
                        after = false as u8;
                        msg_str(&format!(
                            "version {}. (mctesq was here)",
                            DUNGEON.release()
                        ));
                    }
                    Command::Save => {
                        after = false as u8;
                        save_game();
                    }
                    Command::Rest => {
                        // Rest command
                    }
                    Command::Space => {
                        after = false as u8; // "Legal" illegal command
                    }
                    Command::FindTrap => {
                        after = false as u8;
                        if let Some(choice) = get_dir(command_state) {
                            let hero = hero_pos();
                            let delta = hero + choice.delta;
                            if terse == 0 {
                                addmsg_str("You have found ");
                            }
                            if !crate::draw::is_trap_cell(delta.y, delta.x) {
                                msg_str("no trap there");
                            } else if player_has(MonsterFlags::HALU) {
                                let name = crate::game::globals::trap_name(
                                    {
                                        let mut random = RNG.lock().unwrap();
                                        random.rnd(GameConfig::TRAP_KIND_COUNT)
                                    } as usize,
                                );
                                msg_str(&name);
                            } else {
                                let name = crate::game::globals::trap_name(
                                    crate::draw::trap_kind_at(delta.y, delta.x) as usize,
                                );
                                msg_str(&name);
                                crate::draw::set_seen_at(delta.y, delta.x);
                            }
                        }
                    }
                    Command::WizardToggle => {
                        // Wizard toggle (was the `when '+'` arm under `#ifdef MASTER`)
                        after = false as u8;
                        if MASTER {
                            if crate::wizard::is_wizard() {
                                crate::wizard::set_wizard_mode(0);
                                turn_see(true as u8, &mut RNG.lock().unwrap(), &DUNGEON);
                                msg_str("not wizard any more");
                            } else {
                                crate::wizard::set_wizard_mode(1);
                                turn_see(false as u8, &mut RNG.lock().unwrap(), &DUNGEON);
                                msg_str(&format!(
                                    "you are suddenly as smart as Ken Arnold in dungeon #{}",
                                    1234
                                    // should show seed here
                                    // get_dnum()
                                ));
                            }
                        }
                    }
                    Command::Escape => {
                        command_state.door_stop.store(0, Ordering::Relaxed);
                        command_state.cancel_repetition();
                        after = false as u8;
                    }
                    Command::MoveOn => {
                        command_state.move_on.set(true);
                        if let Some(choice) = get_dir(command_state) {
                            command = Command::Move(choice.direction);
                            command_state.repeat_command.set(Command::Move(choice.direction));
                            continue 'dispatch;
                        } else {
                            after = false as u8;
                        }
                    }
                    Command::CurrentWeapon => {
                        current(DUNGEON.player.equipment().weapon_id(), "wielding", "");
                    }
                    Command::CurrentArmor => {
                        current(DUNGEON.player.equipment().armor_id(), "wearing", "");
                    }
                    Command::CurrentRings => {
                        let eq = DUNGEON.player.equipment();
                        current(
                            eq.left_ring_id(),
                            "wearing",
                            if terse != 0 { "(L)" } else { "on left hand" },
                        );
                        current(
                            eq.right_ring_id(),
                            "wearing",
                            if terse != 0 { "(R)" } else { "on right hand" },
                        );
                    }
                    Command::Status => {
                        crate::ui::terminal::UI.stat_msg.store(1, std::sync::atomic::Ordering::Relaxed);
                        status();
                        crate::ui::terminal::UI.stat_msg.store(0, std::sync::atomic::Ordering::Relaxed);
                        after = false as u8;
                    }
                    _ => {
                        after = false as u8;
                        if MASTER && crate::wizard::is_wizard() {
                            match command {
                                Command::WizardPosition => {
                                    let hero = hero_pos();
                                    msg_str(&format!("@ {},{}", hero.y, hero.x));
                                }
                                Command::WizardCreate => create_obj(),
                                Command::WizardInpack => {
                                    msg_str(&format!("inpack = {}", DUNGEON.player.inpack.load(Ordering::Relaxed)));
                                }
                                Command::WizardInventory => {
                                    let _ = inventory(&DUNGEON.player.pack(), ItemFilter::Any,
                                        &DUNGEON, &crate::ui::terminal::UI.msg_esc, terse,
                                        true, &arm_names, &pot_names, &ring_names,
                                        &scr_names, &weap_names, &ws_names);
                                }
                                Command::WizardIdentify => whatis(false as u8, ItemFilter::Any),
                                Command::WizardDown => {
                                    crate::game::set_current_depth(
                                        crate::game::current_depth() + 1,
                                    );
                                    DUNGEON.new_level();
                                }
                                Command::WizardUp => {
                                    crate::game::set_current_depth(
                                        crate::game::current_depth() - 1,
                                    );
                                    DUNGEON.new_level();
                                }
                                Command::WizardMap => show_map(),
                                Command::WizardTeleport => teleport(&mut RNG.lock().unwrap(), DUNGEON.see_floor_atomic(), DUNGEON.jump_atomic(), &command_state.firstmove, &command_state.door_stop, &command_state.runch, &DUNGEON.lamp_history, &command_state.no_move),
                                Command::WizardFood => {
                                    msg_str(&format!("food left: {}", DUNGEON.player.food_left.load(Ordering::Relaxed)));
                                }
                                Command::WizardAddPassage => add_pass(),
                                Command::WizardToggleSee => {
                                    turn_see(if player_has(MonsterFlags::SEEMONST) {
                                        true as u8
                                    } else {
                                        false as u8
                                    }, &mut RNG.lock().unwrap(), &DUNGEON);
                                }
                                Command::WizardCharge => {
                                    let item = get_item_id(
                                        "charge",
                                        ItemFilter::Category(ItemType::STICK),
                                        &DUNGEON, &raw mut after, command_state.again.load(Ordering::Relaxed), command_state.l_last_comm.get(),
                                        command_state.l_last_dir.get(), command_state.l_last_pick.get(), &command_state.last_comm,
                                        &command_state.last_dir, &command_state.last_pick, &crate::ui::terminal::UI.mpos,
                                        &crate::ui::terminal::UI.msg_esc, terse, true,
                                        &arm_names, &pot_names, &ring_names, &scr_names,
                                        &weap_names, &ws_names,
                                    ).selected();
                                    if let Some(id) = item {
                                        DUNGEON.objects.with_object_mut(id, |o| o.o_arm = 10000);
                                    }
                                }
                                Command::WizardGear => {
                                    let levels = e_levels;
                                    for _ in 0..9 {
                                        raise_level(&mut RNG.lock().unwrap(), &DUNGEON, &levels);
                                    }
                                    /*
                                     * Give him a sword (+1,+1)
                                     */
                                    let sword = new_item_id(&DUNGEON.objects);
                                    init_weapon(sword, TWOSWORD, &mut RNG.lock().unwrap(),
                                        &DUNGEON, &DUNGEON.group);
                                    DUNGEON.objects.with_object_mut(sword, |o| {
                                        o.o_hplus = 1;
                                        o.o_dplus = 1;
                                    });
                                    add_pack_id(Some(sword), true, &DUNGEON, &DUNGEON.player.inpack,
                                        &DUNGEON.player.pack_used, terse, true, &arm_names,
                                        &pot_names, &ring_names, &scr_names, &weap_names, &ws_names);
                                    DUNGEON.player.set_weapon_id(Some(sword));
                                    /*
                                     * And his suit of armor
                                     */
                                    let armor = new_item_id(&DUNGEON.objects);
                                    DUNGEON.objects.with_object_mut(armor, |o| {
                                        o.o_type = ItemType::Armor(PLATE_MAIL);
                                        o.o_which = PLATE_MAIL;
                                        o.o_arm = -5;
                                        o.o_flags.insert(ObjectFlags::KNOW);
                                        o.o_count = 1;
                                        o.o_group = 0;
                                    });
                                    DUNGEON.player.set_armor_id(Some(armor));
                                    add_pack_id(Some(armor), true, &DUNGEON, &DUNGEON.player.inpack,
                                        &DUNGEON.player.pack_used, terse, true, &arm_names,
                                        &pot_names, &ring_names, &scr_names, &weap_names, &ws_names);
                                }
                                Command::WizardList => pr_list(),
                                _ => illcom(command),
                            }
                        } else {
                            illcom(command);
                        }
                    }
                }
                break; // Fall out of the dispatch loop; C's `break` out of switch.
            }
        }

        if crate::startup::exit_requested() {
            return;
        }

        /*
         * If he ran into something to take, let him pick it up.
         */
        if let Some(code) = pickup {
            let arm_names = (&*(&raw const arm_info)).clone();
            let pot_names = (&*(&raw const pot_info)).clone();
            let ring_names = (&*(&raw const ring_info)).clone();
            let scr_names = (&*(&raw const scr_info)).clone();
            let weap_names = (&*(&raw const weap_info)).clone();
            let ws_names = (&*(&raw const ws_info)).clone();
            pick_up(code, &DUNGEON, &DUNGEON.player.inpack, command_state.move_on.get(), &DUNGEON.player.pack_used,
                &DUNGEON.player.purse, terse, true, &arm_names, &pot_names,
                &ring_names, &scr_names, &weap_names, &ws_names);
        }
        if running == 0 {
            command_state.door_stop.store(0, Ordering::Relaxed);
        }
        if after == 0 {
            ntimes += 1;
        }
    }

    do_daemons(AFTER, &mut RNG.lock().unwrap());
    do_fuses(AFTER, &mut RNG.lock().unwrap());
}

/// Read the next command, consume any repeat-count prefix, and report whether
/// the command should be dispatched this turn (cooldown turns dispatch nothing).
unsafe fn read_command(command_state: &CommandState) -> (Command, bool) {
    dispatch_after_cooldown(&command_state.no_command,
        || {
            DUNGEON.player.add_flag(MonsterFlags::RUN);
            msg_str("you can move again");
        },
        || read_ready_command(command_state))
}

unsafe fn read_ready_command(command_state: &CommandState) -> (Command, bool) {
    let fresh_input = running == 0 && to_death == 0
        && command_state.count.load(Ordering::Relaxed) == 0;
    let mut command = command_state.next_command(running != 0 || to_death != 0, command_state.runch.get(), || {
        Command::from_key_event(crate::ui::input::read_key_event())
    });
    if fresh_input && crate::ui::terminal::UI.get_mpos() != 0 {
        msg_str("");
    }

    command_state.new_count.set(false);
    if let Command::Digit(first_digit) = command {
        command_state.count.store(0, Ordering::Relaxed);
        command_state.new_count.set(true);
        let (next_command, prefix_count) = Command::capture_count_prefix(first_digit, || {
            Command::from_key_event(crate::ui::input::read_key_event())
        });
        command = next_command;
        command_state.count.store(prefix_count, Ordering::Relaxed);
        command_state.repeat_command.set(command);
        if !command_state.repeat_command.get().is_repeatable() {
            command_state.count.store(0, Ordering::Relaxed);
        }
    }

    (command, true)
}

/// Ordinary signed arithmetic retains checked-debug / wrapping-release behavior.
/// No callbacks or locks span this update; it is not a concurrent transaction.
pub(crate) fn add_disabled_turns(counter: &AtomicI32, turns: i32) {
    counter.store(counter.load(Ordering::Relaxed) + turns, Ordering::Relaxed);
}

fn dispatch_after_cooldown(
    counter: &AtomicI32,
    recover: impl FnOnce(),
    ready: impl FnOnce() -> (Command, bool),
) -> (Command, bool) {
    if counter.load(Ordering::Relaxed) != 0 {
        counter.store(counter.load(Ordering::Relaxed) - 1, Ordering::Relaxed);
        if counter.load(Ordering::Relaxed) == 0 {
            recover();
        }
        // Recovery still consumes this turn, even if its callback changes state.
        (Command::Rest, false)
    } else {
        ready()
    }
}

fn initial_move_budget(haste: bool) -> i32 {
    if haste {
        2
    } else {
        1
    }
}

#[cfg(test)]
mod command_loop_tests {
    #[test]
    fn run_prefix_sets_only_supplied_firstmove_and_preserves_blind_behavior() {
        use super::*;
        let first = CommandState::new();
        let second = CommandState::new();
        let stop_at_door = &first.door_stop;
        assert_eq!(first.firstmove.load(Ordering::Relaxed), 0);
        begin_run_prefix(&first.firstmove, stop_at_door, false);
        assert_eq!(first.firstmove.load(Ordering::Relaxed), 1);
        assert_eq!(stop_at_door.load(Ordering::Relaxed), 1);
        assert_eq!(second.firstmove.load(Ordering::Relaxed), 0);
        first.firstmove.store(0, Ordering::Relaxed);
        stop_at_door.store(0, Ordering::Relaxed);
        begin_run_prefix(&first.firstmove, stop_at_door, true);
        assert_eq!(first.firstmove.load(Ordering::Relaxed), 0);
        assert_eq!(stop_at_door.load(Ordering::Relaxed), 0);
        first.firstmove.store(1, Ordering::Relaxed);
        stop_at_door.store(1, Ordering::Relaxed);
        begin_run_prefix(&first.firstmove, stop_at_door, true);
        assert_eq!(first.firstmove.load(Ordering::Relaxed), 1);
        assert_eq!(stop_at_door.load(Ordering::Relaxed), 1);
    }
    use super::{initial_move_budget, CommandState, CommandValue};
    use crate::command::Command;
    use crate::direction::Direction;
    use crate::item::arena::ThingArena;
    use std::sync::atomic::Ordering;

    #[test]
    fn command_values_are_independent_and_const_constructible() {
        const INITIAL: CommandValue<Command> = CommandValue::new(Command::Rest);
        let value = INITIAL;
        let other = CommandValue::new(Command::Search);
        assert_eq!(value.get(), Command::Rest);
        value.set(Command::Drop);
        assert_eq!(value.get(), Command::Drop);
        assert_eq!(other.get(), Command::Search);
    }

    #[test]
    fn command_value_recovers_poison_for_reads_and_writes() {
        let value = CommandValue::new(Command::Rest);
        let result = std::panic::catch_unwind(|| {
            let mut guard = value.0.lock().unwrap();
            *guard = Command::Search;
            panic!("poison command value");
        });
        assert!(result.is_err());
        assert!(value.0.is_poisoned());
        assert_eq!(value.get(), Command::Search);
        value.set(Command::Drop);
        assert_eq!(value.get(), Command::Drop);
    }

    #[test]
    fn command_state_constructors_start_with_empty_history() {
        const INITIAL: CommandState = CommandState::new();
        for state in [INITIAL, CommandState::default()] {
            assert_eq!(state.door_stop.load(Ordering::Relaxed), 0);
            assert_eq!(state.runch.get(), Direction::None);
            assert_eq!(state.again.load(Ordering::Relaxed), 0);
            assert_eq!(state.count.load(Ordering::Relaxed), 0);
            assert_eq!(state.no_move.load(Ordering::Relaxed), 0);
            assert_eq!(state.no_command.load(Ordering::Relaxed), 0);
            assert!(!state.move_on.get());
            assert_eq!(state.last_comm.get(), Command::UnknownKey);
            assert_eq!(state.last_dir.get(), Direction::None);
            assert_eq!(state.last_pick.get(), None);
            assert_eq!(state.l_last_comm.get(), Command::UnknownKey);
            assert_eq!(state.l_last_dir.get(), Direction::None);
            assert_eq!(state.l_last_pick.get(), None);
            assert_eq!(state.repeat_command.get(), Command::UnknownKey);
            assert_eq!(state.run_command.get(), Command::UnknownKey);
            assert!(!state.new_count.get());
        }
    }

    #[test]
    fn action_disable_counters_are_independent_and_additive() {
        use super::add_disabled_turns;
        let first = CommandState::new();
        let second = CommandState::default();
        let shared = &first.no_command;
        add_disabled_turns(shared, 3);
        add_disabled_turns(shared, 5);
        add_disabled_turns(shared, 0);
        add_disabled_turns(&first.no_move, 2);
        assert_eq!(first.no_command.load(Ordering::Relaxed), 8);
        assert_eq!(first.no_move.load(Ordering::Relaxed), 2);
        assert_eq!(second.no_command.load(Ordering::Relaxed), 0);
        assert_eq!(second.no_move.load(Ordering::Relaxed), 0);
    }

    #[test]
    fn cooldown_skips_input_including_recovery_and_keeps_callback_updates() {
        use super::dispatch_after_cooldown;
        let state = CommandState::new();
        state.no_command.store(2, Ordering::Relaxed);
        state.no_move.store(9, Ordering::Relaxed);
        assert_eq!(dispatch_after_cooldown(&state.no_command,
            || panic!("recovered too soon"), || panic!("cooldown read input")),
            (Command::Rest, false));
        assert_eq!(state.no_command.load(Ordering::Relaxed), 1);
        assert_eq!(dispatch_after_cooldown(&state.no_command, || {
            assert_eq!(state.no_command.load(Ordering::Relaxed), 0);
            state.no_command.store(4, Ordering::Relaxed);
        }, || panic!("recovery turn read input")), (Command::Rest, false));
        assert_eq!(state.no_command.load(Ordering::Relaxed), 4);
        assert_eq!(state.no_move.load(Ordering::Relaxed), 9);
        state.no_command.store(0, Ordering::Relaxed);
        assert_eq!(dispatch_after_cooldown(&state.no_command,
            || panic!("zero must not recover"), || (Command::Inventory, true)),
            (Command::Inventory, true));
        state.no_command.store(-1, Ordering::Relaxed);
        assert_eq!(dispatch_after_cooldown(&state.no_command,
            || panic!("negative must not recover"), || panic!("negative cooldown read input")),
            (Command::Rest, false));
        assert_eq!(state.no_command.load(Ordering::Relaxed), -2);
    }

    #[test]
    fn read_command_recovers_run_flag_but_never_dispatches_cooldown_turns() {
        use super::{read_command, MonsterFlags, DUNGEON};
        let state = CommandState::new();
        let original_flags = DUNGEON.player.flags();
        let original_disabled = DUNGEON.command_state.no_command.load(Ordering::Relaxed);
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| unsafe {
            DUNGEON.player.remove_flag(MonsterFlags::RUN);
            DUNGEON.command_state.no_command.store(27, Ordering::Relaxed);
            state.no_command.store(2, Ordering::Relaxed);
            assert_eq!(read_command(&state), (Command::Rest, false));
            assert_eq!(state.no_command.load(Ordering::Relaxed), 1);
            assert!(!DUNGEON.player.has_flag(MonsterFlags::RUN));
            assert_eq!(read_command(&state), (Command::Rest, false));
            assert_eq!(state.no_command.load(Ordering::Relaxed), 0);
            assert!(DUNGEON.player.has_flag(MonsterFlags::RUN));
            assert_eq!(DUNGEON.command_state.no_command.load(Ordering::Relaxed), 27);
        }));
        DUNGEON.player.with_monster_mut(|hero| hero.t_flags = original_flags);
        DUNGEON.command_state.no_command.store(original_disabled, Ordering::Relaxed);
        if let Err(error) = result {
            std::panic::resume_unwind(error);
        }
    }

    #[test]
    fn counter_arithmetic_retains_profile_overflow_behavior() {
        use super::{add_disabled_turns, dispatch_after_cooldown};
        let state = CommandState::new();
        state.no_command.store(i32::MAX, Ordering::Relaxed);
        let addition = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            add_disabled_turns(&state.no_command, 1);
        }));
        if cfg!(debug_assertions) {
            assert!(addition.is_err());
            assert_eq!(state.no_command.load(Ordering::Relaxed), i32::MAX);
        } else {
            assert!(addition.is_ok());
            assert_eq!(state.no_command.load(Ordering::Relaxed), i32::MIN);
        }
        state.no_command.store(i32::MIN, Ordering::Relaxed);
        let subtraction = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            dispatch_after_cooldown(&state.no_command,
                || panic!("must not recover"), || panic!("must not read"));
        }));
        if cfg!(debug_assertions) {
            assert!(subtraction.is_err());
            assert_eq!(state.no_command.load(Ordering::Relaxed), i32::MIN);
        } else {
            assert!(subtraction.is_ok());
            assert_eq!(state.no_command.load(Ordering::Relaxed), i32::MAX);
        }
    }

    #[test]
    fn owned_run_direction_drives_automatic_commands_without_changing_history() {
        let state = CommandState::new();
        let other = CommandState::new();
        let mut running = 0;
        let mut after = 1;
        state.last_dir.set(Direction::West);
        state.run_command.set(Command::Run(Direction::East));
        for direction in [Direction::North, Direction::SouthWest, Direction::None] {
            unsafe { crate::entity::player::do_run(direction, &mut running, &mut after, &state.runch); }
            assert_eq!(running, 1);
            assert_eq!(after, 0);
            assert_eq!(state.next_command(true, state.runch.get(), || panic!("automatic run read input")),
                Command::Move(direction));
        }
        state.door_stop.store(1, Ordering::Relaxed);
        assert_eq!(other.door_stop.load(Ordering::Relaxed), 0);
        assert_eq!(other.runch.get(), Direction::None);
        assert_eq!(state.last_dir.get(), Direction::West);
        assert_eq!(state.run_command.get(), Command::Run(Direction::East));
        assert!(state.runch.0.try_lock().is_ok());
    }

    #[test]
    fn move_on_survives_automatic_and_repeat_input_but_not_fresh_input() {
        let state = CommandState::new();
        let other = CommandState::new();
        state.move_on.set(true);
        state.repeat_command.set(Command::Move(Direction::East));
        state.count.store(3, Ordering::Relaxed);
        assert_eq!(state.next_command(false, Direction::None, || panic!("repeat must not read")),
            Command::Move(Direction::East));
        assert!(state.move_on.get());
        assert_eq!(state.next_command(true, Direction::North, || panic!("run must not read")),
            Command::Move(Direction::North));
        assert!(state.move_on.get());
        assert!(!other.move_on.get());
        state.count.store(0, Ordering::Relaxed);
        assert_eq!(state.next_command(false, Direction::None, || Command::Rest), Command::Rest);
        assert!(!state.move_on.get());
    }

    #[test]
    fn cancelled_item_command_restores_history_without_touching_other_state() {
        let state = CommandState::new();
        let other = CommandState::new();
        let arena = ThingArena::new();
        let id = arena.new_item_id();
        state.last_comm.set(Command::Throw);
        state.last_dir.set(Direction::North);
        state.last_pick.set(Some(id));

        state.remember_command(Command::Quaff);
        assert_eq!(state.last_comm.get(), Command::Quaff);
        assert_eq!(state.last_dir.get(), Direction::None);
        assert_eq!(state.last_pick.get(), None);
        assert_eq!(state.l_last_comm.get(), Command::Throw);
        assert_eq!(state.l_last_dir.get(), Direction::North);
        assert_eq!(state.l_last_pick.get(), Some(id));

        unsafe {
            crate::item::pack::reset_last(
                state.l_last_comm.get(), state.l_last_dir.get(), state.l_last_pick.get(),
                &state.last_comm, &state.last_dir, &state.last_pick,
            );
        }
        assert_eq!(state.last_comm.get(), Command::Throw);
        assert_eq!(state.last_dir.get(), Direction::North);
        assert_eq!(state.last_pick.get(), Some(id));
        assert_eq!(other.last_comm.get(), Command::UnknownKey);
        assert_eq!(other.last_dir.get(), Direction::None);
        assert_eq!(other.last_pick.get(), None);
    }

    #[test]
    fn repeated_direction_retains_the_movement_delta() {
        let state = CommandState::new();
        state.last_dir.set(Direction::East);
        assert_eq!(state.repeated_direction(), None);
        state.again.store(1, Ordering::Relaxed);
        assert_eq!(state.repeated_direction().map(Direction::delta), Some(glam::IVec2::new(1, 0)));
        state.last_dir.set(Direction::None);
        assert_eq!(state.repeated_direction(), None);
    }

    #[test]
    fn escape_cancels_repetition_without_erasing_history() {
        let state = CommandState::new();
        let other = CommandState::new();
        state.last_comm.set(Command::Search);
        state.last_dir.set(Direction::West);
        state.l_last_comm.set(Command::Rest);
        state.repeat_command.set(Command::Search);
        state.run_command.set(Command::Run(Direction::West));
        state.new_count.set(true);
        state.count.store(5, Ordering::Relaxed);
        state.again.store(1, Ordering::Relaxed);
        other.count.store(3, Ordering::Relaxed);
        other.again.store(1, Ordering::Relaxed);

        state.cancel_repetition();
        assert_eq!(state.count.load(Ordering::Relaxed), 0);
        assert_eq!(state.again.load(Ordering::Relaxed), 0);
        assert_eq!(state.last_comm.get(), Command::Search);
        assert_eq!(state.last_dir.get(), Direction::West);
        assert_eq!(state.l_last_comm.get(), Command::Rest);
        assert_eq!(state.repeat_command.get(), Command::Search);
        assert_eq!(state.run_command.get(), Command::Run(Direction::West));
        assert!(state.new_count.get());
        assert_eq!(other.count.load(Ordering::Relaxed), 3);
        assert_eq!(other.again.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn shared_state_keeps_callback_updates_live() {
        let state = CommandState::new();
        state.remember_command(Command::Throw);
        let callback = |state: &CommandState| {
            state.last_comm.set(Command::Drop);
            state.last_dir.set(Direction::East);
            state.count.store(7, Ordering::Relaxed);
            state.repeat_command.set(Command::Search);
        };
        callback(&state);
        assert_eq!(state.last_comm.get(), Command::Drop);
        assert_eq!(state.last_dir.get(), Direction::East);
        assert_eq!(state.count.fetch_sub(1, Ordering::Relaxed), 7);
        assert_eq!(state.count.load(Ordering::Relaxed), 6);
        assert_eq!(state.repeat_command.get(), Command::Search);
    }

    #[test]
    fn haste_adds_one_move_to_the_initial_budget() {
        assert_eq!(initial_move_budget(false), 1);
        assert_eq!(initial_move_budget(true), 2);
    }
}

// ─── illcom() ─────────────────────────────────────────────────────────────────

/// illcom:
/// What to do with an illegal command.
///
/// Uses dungeon-owned repeat count and UI-owned message-saving state.
pub unsafe fn illcom(command: Command) {
    crate::ui::terminal::UI.save_msg.store(0, std::sync::atomic::Ordering::Relaxed);
    DUNGEON.command_state.count.store(0, Ordering::Relaxed);
    msg_str(&format!(
        "illegal command '{}'",
        command.illegal_command_name()
    ));
    crate::ui::terminal::UI.save_msg.store(1, std::sync::atomic::Ordering::Relaxed);
}

// ─── search() ─────────────────────────────────────────────────────────────────

/// search:
/// Player gropes about him to find hidden things.
///
/// Uses dungeon-owned repeat count and globals: hero, player, places (via chat/flat), running,
/// terse, tr_name.
pub unsafe fn search(random: &mut Random) {
    search_with_run_control(random, &DUNGEON.command_state.door_stop, &DUNGEON.command_state.runch);
}

unsafe fn search_with_run_control(random: &mut Random, door_stop: &AtomicU8, runch: &CommandValue<Direction>) {
    let hero = hero_pos();
    let ey = hero.y + 1;
    let ex = hero.x + 1;
    let mut probinc: i32 = 0;
    let mut found = false;

    if player_has(MonsterFlags::HALU) {
        probinc += 3;
    }
    if player_has(MonsterFlags::BLIND) {
        probinc += 2;
    }

    let mut y = hero.y - 1;
    while y <= ey {
        let mut x = hero.x - 1;
        while x <= ex {
            if y == hero.y && x == hero.x {
                x += 1;
                continue;
            }
            let flags = crate::draw::flat_at(y, x);
            if (flags as u8 & F_REAL as u8) == 0 {
                match crate::game::tile_at(y, x) {
                    crate::tile::Tile::Wall | crate::tile::Tile::HiddenDoor => {
                        if random.rnd(5 + probinc) == 0
                        {
                            crate::draw::reveal_secret_at(y, x);
                            msg_str("a secret door");
                            found = true;
                            DUNGEON.command_state.count.store(0, Ordering::Relaxed);
                            running = false as u8;
                        }
                    }
                    crate::tile::Tile::Trap(_) => {
                        if random.rnd(2 + probinc) == 0
                        {
                            crate::level::with_current_level_mut(|current| {
                                current.reveal_trap(y as usize, x as usize);
                            });
                            if terse == 0 {
                                addmsg_str("you found ");
                            }
                            if player_has(MonsterFlags::HALU) {
                                let name = crate::game::globals::trap_name(
                                    random.rnd(GameConfig::TRAP_KIND_COUNT) as usize,
                                );
                                msg_str(&name);
                            } else {
                                let name = crate::game::globals::trap_name(
                                    crate::draw::trap_kind_at(y, x) as usize,
                                );
                                msg_str(&name);
                            }
                            found = true;
                            DUNGEON.command_state.count.store(0, Ordering::Relaxed);
                            running = false as u8;
                        }
                    }
                    crate::tile::Tile::Empty => {
                        if random.rnd(3 + probinc) == 0
                        {
                            crate::draw::reveal_secret_at(y, x);
                            found = true;
                            DUNGEON.command_state.count.store(0, Ordering::Relaxed);
                            running = false as u8;
                        }
                    }
                    _ => {}
                }
            }
            x += 1;
        }
        y += 1;
    }

    if found {
        look(false as u8, random, DUNGEON.see_floor_atomic(), DUNGEON.jump_atomic(), &DUNGEON.command_state.firstmove, door_stop, runch, &DUNGEON.lamp_history);
    }
}

// ─── d_level() / u_level() / levit_check() ────────────────────────────────────

/// d_level:
/// He wants to go down a level.
///
/// Uses globals: hero, places (via chat), level, seenstairs.
pub unsafe fn d_level() {
    if levit_check() != 0 {
        return;
    }
    let hero = hero_pos();
    if crate::game::tile_at(hero.y, hero.x) != crate::tile::Tile::Stairs {
        msg_str("I see no way down");
    } else {
        crate::game::set_current_depth(crate::game::current_depth() + 1);
        DUNGEON.set_seen_stairs(false);
        DUNGEON.new_level();
    }
}

/// u_level:
/// He wants to go up a level.
///
/// Uses globals: hero, places (via chat), amulet, level.
pub unsafe fn u_level() {
    if levit_check() != 0 {
        return;
    }
    let hero = hero_pos();
    if crate::game::tile_at(hero.y, hero.x) == crate::tile::Tile::Stairs {
        if DUNGEON.has_amulet() {
            crate::game::set_current_depth(crate::game::current_depth() - 1);
            if crate::game::current_depth() == 0 {
                total_winner();
                if crate::startup::exit_requested() {
                    return;
                }
            }
            DUNGEON.new_level();
            msg_str("you feel a wrenching sensation in your gut");
        } else {
            msg_str("your way is magically blocked");
        }
    } else {
        msg_str("I see no way up");
    }
}

/// levit_check:
/// Check to see if she's levitating, and if she is, print an
/// appropriate message.
///
/// Uses globals: player.
pub unsafe fn levit_check() -> u8 {
    if !player_has(MonsterFlags::LEVIT) {
        return false as u8;
    }
    msg_str("You can't.  You're floating off the ground!");
    true as u8
}

// ─── call() ───────────────────────────────────────────────────────────────────

/// call:
/// Allow a user to call a potion, scroll, or ring something.
///
/// Uses dungeon-owned appearance names and global item identification tables,
/// terse, and UI-owned message state.
pub unsafe fn call() {
    let arm_names = (&*(&raw const arm_info)).clone();
    let pot_names = (&*(&raw const pot_info)).clone();
    let ring_names = (&*(&raw const ring_info)).clone();
    let scr_names = (&*(&raw const scr_info)).clone();
    let weap_names = (&*(&raw const weap_info)).clone();
    let ws_names = (&*(&raw const ws_info)).clone();
    let Some(obj) = get_item_id("call", ItemFilter::Callable, &DUNGEON,
        &raw mut after, DUNGEON.command_state.again.load(Ordering::Relaxed), DUNGEON.command_state.l_last_comm.get(), DUNGEON.command_state.l_last_dir.get(), DUNGEON.command_state.l_last_pick.get(),
        &DUNGEON.command_state.last_comm, &DUNGEON.command_state.last_dir, &DUNGEON.command_state.last_pick,
        &crate::ui::terminal::UI.mpos, &crate::ui::terminal::UI.msg_esc, terse, true,
        &arm_names, &pot_names, &ring_names, &scr_names, &weap_names, &ws_names).selected() else {
        return;
    };

    let (otype, label, o_which) =
        match DUNGEON.objects.with_object(obj, |o| (o.o_type, o.o_label.clone(), o.o_which)) {
            Some(v) => v,
            None => return,
        };

    if matches!(otype, ItemType::Food) {
        msg_str("you can't call that anything");
        return;
    }

    // Weapons and armor store their player-assigned name directly in `o_label`.
    if !matches!(
        otype,
        ItemType::Ring(_) | ItemType::Potion(_) | ItemType::Scroll(_) | ItemType::Stick(_)
    ) {
        if let Some(elsewise) = label.as_ref() {
            if terse == 0 {
                addmsg_str("Was ");
            }
            msg_str(&format!("called \"{}\"", elsewise));
        }

        if terse != 0 {
            msg_str("call it: ");
        } else {
            msg_str("what do you want to call it? ");
        }

        let initial = label.clone().unwrap_or_default();
        if let Some(text) = read_line(&initial) {
            DUNGEON.objects.with_object_mut(obj, |o| o.o_label = Some(text));
        }
        return;
    }

    // Magic items keep their call-name in the obj-info table entry.
    // Keep the live table raw while prompts can reenter metadata updates.
    let op: *mut [crate::game::globals::ObjInfo] = match otype {
        ItemType::Ring(_) => &raw mut ring_info as *mut [_],
        ItemType::Potion(_) => &raw mut pot_info as *mut [_],
        ItemType::Scroll(_) => &raw mut scr_info as *mut [_],
        _ => &raw mut ws_info as *mut [_],
    };

    let which = o_which as usize;
    let info = (&*op)[which].clone();
    let mut elsewise: String = match otype {
        ItemType::Ring(_) => cstr_at(DUNGEON.r_stones()[which]),
        ItemType::Potion(_) => cstr_at(DUNGEON.p_colors()[which]),
        ItemType::Scroll(_) => DUNGEON.scroll_name(which),
        _ => cstr_at(DUNGEON.ws_made()[which]),
    };

    if let Some(guess) = &info.oi_guess {
        elsewise = guess.clone();
    }

    if info.oi_know {
        msg_str("that has already been identified");
        return;
    }

    if info.oi_guess.is_some() {
        if terse == 0 {
            addmsg_str("Was ");
        }
        msg_str(&format!("called \"{}\"", elsewise));
    }

    if terse != 0 {
        msg_str("call it: ");
    } else {
        msg_str("what do you want to call it? ");
    }

    if let Some(text) = read_line(&elsewise) {
        (&mut *op)[which].oi_guess = Some(text);
    }
}

// ─── current() ────────────────────────────────────────────────────────────────

/// current:
/// Print the currently equipped weapon/armor/ring, identified by arena handle.
///
/// Uses globals: after, terse. Equipment suffixes are suppressed by value.
pub unsafe fn current(cur: Option<crate::item::arena::ThingId>, how: &str, where_: &str) {
    after = false as u8;
    if let Some(id) = cur {
        if terse == 0 {
            addmsg_str(&format!("you are {} (", how));
        }
        let arm_names = (&*(&raw const arm_info)).clone();
        let pot_names = (&*(&raw const pot_info)).clone();
        let ring_names = (&*(&raw const ring_info)).clone();
        let scr_names = (&*(&raw const scr_info)).clone();
        let weap_names = (&*(&raw const weap_info)).clone();
        let ws_names = (&*(&raw const ws_info)).clone();
        let packch = DUNGEON.objects.with_object(id, |o| o.o_packch).unwrap_or(0);
        addmsg_str(&format!("{}) {}", packch as char, inv_name_id(id, true,
            &DUNGEON, false, &arm_names, &pot_names, &ring_names,
            &scr_names, &weap_names, &ws_names)));
        if !where_.is_empty() {
            addmsg_str(&format!(" {}", where_));
        }
        endmsg();
    } else {
        if terse == 0 {
            addmsg_str("you are ");
        }
        addmsg_str(&format!("{} nothing", how));
        if !where_.is_empty() {
            addmsg_str(&format!(" {}", where_));
        }
        endmsg();
    }
}

// ─── pr_list() ────────────────────────────────────────────────────────────────

/// pr_list:
/// Wizard command to list the objects on the current level.
///
/// Uses globals: lvl_obj, mlist.
pub unsafe fn pr_list() {
    for obj in crate::game::item_ids() {
        let arm_names = (&*(&raw const arm_info)).clone();
        let pot_names = (&*(&raw const pot_info)).clone();
        let ring_names = (&*(&raw const ring_info)).clone();
        let scr_names = (&*(&raw const scr_info)).clone();
        let weap_names = (&*(&raw const weap_info)).clone();
        let ws_names = (&*(&raw const ws_info)).clone();
        let otype = crate::item::arena::with_object(&DUNGEON.objects, obj, |o| o.o_type).unwrap_or(ItemType::None);
        msg_str(&format!(
            "{}) {}",
            crate::draw::item_glyph(otype),
            inv_name_id(obj, false, &DUNGEON, true, &arm_names,
                &pot_names, &ring_names, &scr_names, &weap_names, &ws_names)
        ));
    }
}
