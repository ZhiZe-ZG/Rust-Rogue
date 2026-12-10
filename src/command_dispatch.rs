//! Runtime command dispatch.
//!
//! Executes player commands and owns the gameplay helpers used by the main loop.

use crate::command::Command;
use crate::config::GameConfig;
use crate::daemon::{run_daemons_in, run_fuses_in};
use crate::direction::Direction;
use crate::draw::add_pass;
use crate::entity::chase::{diag_ok, see_monst};
use crate::entity::player::{do_move_in, do_run, MonsterFlags, ObjectFlags, Thing};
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
use crate::dungeon::{Dungeon, DUNGEON};
use crate::ui::terminal::UiState;
use crate::misc::{eat, get_dir};
use crate::options::read_line;
use crate::rip::total_winner;
use crate::rnd::Random;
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
    pub(crate) after: AtomicU8,
    pub(crate) running: AtomicU8,
    pub(crate) to_death: AtomicU8,
    pub(crate) has_hit: AtomicU8,
    pub(crate) kamikaze: AtomicU8,
    pub(crate) max_hit: AtomicI32,
    pub(crate) vf_hit: AtomicI32,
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
            after: AtomicU8::new(0),
            running: AtomicU8::new(0),
            to_death: AtomicU8::new(0),
            has_hit: AtomicU8::new(0),
            kamikaze: AtomicU8::new(0),
            max_hit: AtomicI32::new(0),
            vf_hit: AtomicI32::new(0),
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
    e_levels, terse,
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
pub(crate) unsafe fn do_command(dungeon: &Dungeon, ui: &UiState, mut read_input: impl FnMut() -> Command) {
    let command_state = &dungeon.command_state;
    let should_stop = || !dungeon.playing()
        || (std::ptr::eq(dungeon, &DUNGEON) && crate::startup::exit_requested());
    let mut ntimes = initial_move_budget(dungeon.player.has_flag(MonsterFlags::HASTE));

    /*
     * Let the daemons start up
     */
    run_daemons_in(dungeon, ui, BEFORE, &mut dungeon.random.lock().unwrap());
    run_fuses_in(dungeon, ui, BEFORE, &mut dungeon.random.lock().unwrap());
    if should_stop() {
        return;
    }

    while ntimes > 0 {
        ntimes -= 1;
        command_state.again.store(0, Ordering::Relaxed);
        // Level transitions can retry this command before the AFTER daemon
        // phase, so let the UI repaint a changed level before look/input.
        crate::daemon::render_current_level_in(dungeon, ui, &mut dungeon.random.lock().unwrap());
        if command_state.has_hit.load(Ordering::Relaxed) != 0 {
            crate::draw::look_in(dungeon, ui, false as u8, &mut dungeon.random.lock().unwrap(), dungeon.see_floor_atomic(), dungeon.jump_atomic(), &command_state.firstmove, &command_state.door_stop, &command_state.runch, &dungeon.lamp_history);
            output::endmsg_in(ui);
            command_state.has_hit.store(false as u8, Ordering::Relaxed);
        }

        crate::draw::look_in(dungeon, ui, true as u8, &mut dungeon.random.lock().unwrap(), dungeon.see_floor_atomic(), dungeon.jump_atomic(), &command_state.firstmove, &command_state.door_stop, &command_state.runch, &dungeon.lamp_history);
        if command_state.running.load(Ordering::Relaxed) == 0 {
            command_state.door_stop.store(0, Ordering::Relaxed);
        }
        crate::daemon::render_current_level_in(dungeon, ui, &mut dungeon.random.lock().unwrap());
        let hero = dungeon.player.pos();
        ui.move_cursor(IVec2::new(hero.x, hero.y));
        if !((command_state.running.load(Ordering::Relaxed) != 0 || command_state.count.load(Ordering::Relaxed) != 0) && dungeon.jump_atomic().load(Ordering::Relaxed) != 0) {
            output::refresh_in(ui);
        }
        command_state.after.store(true as u8, Ordering::Relaxed);

        let action = select_turn_action(dungeon, &mut read_input, || {
            output::msg_str_in(ui, "you can move again");
        }, || {
            if ui.get_mpos() != 0 {
                output::msg_str_in(ui, "");
            }
        });
        if should_stop() {
            return;
        }
        let pickup = match action {
            TurnAction::Execute(command) => execute_command(dungeon, ui, command),
            TurnAction::Cooldown => None,
        };

        if should_stop() {
            return;
        }

        /*
         * If he ran into something to take, let him pick it up.
         */
        if let Some(code) = pickup {
            let arm_names = dungeon.arm_info.read().unwrap().clone();
            let pot_names = dungeon.pot_info.read().unwrap().clone();
            let ring_names = dungeon.ring_info.read().unwrap().clone();
            let scr_names = dungeon.scr_info.read().unwrap().clone();
            let weap_names = dungeon.weap_info.read().unwrap().clone();
            let ws_names = dungeon.ws_info.read().unwrap().clone();
            pick_up(code, dungeon, &dungeon.player.inpack, command_state.move_on.get(), &dungeon.player.pack_used,
                &dungeon.player.purse, terse, true, &arm_names, &pot_names,
                &ring_names, &scr_names, &weap_names, &ws_names);
        }
        if command_state.running.load(Ordering::Relaxed) == 0 {
            command_state.door_stop.store(0, Ordering::Relaxed);
        }
        if command_state.after.load(Ordering::Relaxed) == 0 {
            ntimes += 1;
        }
    }

    run_daemons_in(dungeon, ui, AFTER, &mut dungeon.random.lock().unwrap());
    run_fuses_in(dungeon, ui, AFTER, &mut dungeon.random.lock().unwrap());
}

/// Execute a selected command and return the tile code for any pending pickup.
unsafe fn execute_command(dungeon: &Dungeon, ui: &UiState, mut command: Command) -> Option<u8> {
    let command_state = &dungeon.command_state;
    let mut pickup = None;
    if command_state.count.load(Ordering::Relaxed) != 0 && command_state.running.load(Ordering::Relaxed) == 0 {
        command_state.count.fetch_sub(1, Ordering::Relaxed);
    }
    if !matches!(command, Command::Again | Command::Escape)
        && command_state.running.load(Ordering::Relaxed) == 0
        && command_state.count.load(Ordering::Relaxed) == 0
        && command_state.to_death.load(Ordering::Relaxed) == 0
    {
        command_state.remember_command(command);
    }

    // The C code uses `goto over` from a few arms; we emulate it with
    // a labelled loop: arms that re-dispatch replace `command` and continue.
    'dispatch: loop {
        // Item/UI callbacks may mutate the live metadata. Never lend
        // those tables across a reentrant command.
        let arm_names = dungeon.arm_info.read().unwrap().clone();
        let pot_names = dungeon.pot_info.read().unwrap().clone();
        let ring_names = dungeon.ring_info.read().unwrap().clone();
        let scr_names = dungeon.scr_info.read().unwrap().clone();
        let weap_names = dungeon.weap_info.read().unwrap().clone();
        let ws_names = dungeon.ws_info.read().unwrap().clone();
        match command {
            Command::Pickup => {
                let hero = dungeon.player.pos();
                let mut found_obj: Option<ThingId> = None;
                for obj in dungeon.with_level(|level| level.items.clone()) {
                    if crate::item::arena::with_object(&dungeon.objects, obj, |o| {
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
                            crate::item::arena::with_object(&dungeon.objects, obj, |o| o.o_type.code())
                                .unwrap_or(0);
                        pick_up(code as u8, dungeon, &dungeon.player.inpack, command_state.move_on.get(),
                            &dungeon.player.pack_used, &dungeon.player.purse, terse, true,
                            &arm_names, &pot_names, &ring_names, &scr_names,
                            &weap_names, &ws_names);
                    }
                } else {
                    if terse == 0 {
                        output::addmsg_str_in(ui, "there is ");
                    }
                    output::addmsg_str_in(ui, "nothing here");
                    if terse == 0 {
                        output::addmsg_str_in(ui, " to pick up");
                    }
                    output::endmsg_in(ui);
                }
            }
            Command::Shell => shell(),
            Command::Move(direction) => {
                let movement_delta = direction.delta();
                pickup = do_move_in(
                    movement_delta.y, movement_delta.x, dungeon, ui,
                    &mut dungeon.random.lock().unwrap(), &command_state.firstmove, &command_state.no_move,
                    &command_state.after, &command_state.running, &command_state.to_death,
                    dungeon.passgo_atomic(), &command_state.runch, &dungeon.lamp_history,
                    &command_state.count, &command_state.no_command,
                    &dungeon.group, &command_state.has_hit, &weap_names,
                    &terse, &dungeon.player.max_stats, &dungeon.player.quiet,
                    &command_state.kamikaze, &command_state.vf_hit, dungeon.fight_flush_atomic(),
                    &dungeon.monster_info, &e_levels,
                    dungeon.jump_atomic(),
                    dungeon.see_floor_atomic(),
                    &command_state.door_stop,
                );
            }
            Command::Run(direction) => do_run(
                direction, &command_state.running, &command_state.after, &command_state.runch,
            ),
            Command::RunPrefix(direction) => {
                begin_run_prefix(&command_state.firstmove, &command_state.door_stop, dungeon.player.has_flag(MonsterFlags::BLIND));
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
                    command_state.kamikaze.store(true as u8, Ordering::Relaxed);
                }
                if let Some(choice) = get_dir(command_state) {
                    let hero = dungeon.player.pos();
                    let delta = hero + choice.delta;
                    let mp = dungeon.monster_map.at(delta.y as usize, delta.x as usize);
                    let no_monster = match mp {
                        None => true,
                        Some(id) => {
                            see_monst(id, dungeon) == 0 && !dungeon.player.has_flag(MonsterFlags::SEEMONST)
                        }
                    };
                    if no_monster {
                        if terse == 0 {
                            output::addmsg_str_in(ui, "I see ");
                        }
                        output::msg_str_in(ui, "no monster there");
                        command_state.after.store(false as u8, Ordering::Relaxed);
                    } else if diag_ok(dungeon.player.pos(), delta, dungeon) != 0 {
                        command_state.to_death.store(true as u8, Ordering::Relaxed);
                        command_state.max_hit.store(0, Ordering::Relaxed);
                        if let Some(id) = mp {
                            dungeon.monster_list.with_mut(id, |t| {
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
                    command_state.after.store(false as u8, Ordering::Relaxed);
                }
            }
            Command::Throw => {
                if let Some(choice) = get_dir(command_state) {
                    missile(
                        choice.delta.y,
                        choice.delta.x,
                        &command_state.has_hit,
                        &mut dungeon.random.lock().unwrap(),
                        dungeon, terse, &weap_names, &command_state.after, command_state.again.load(Ordering::Relaxed),
                        &dungeon.player.inpack, command_state.l_last_comm.get(), command_state.l_last_dir.get(), command_state.l_last_pick.get(),
                        &command_state.last_comm, &command_state.last_dir, &command_state.last_pick,
                        &ui.mpos, &ui.msg_esc,
                        &dungeon.player.pack_used, true, &arm_names, &pot_names,
                        &ring_names, &scr_names, &ws_names,
                        &command_state.count, &dungeon.player.quiet, &command_state.to_death,
                        &command_state.kamikaze, &command_state.vf_hit, dungeon.fight_flush_atomic(),
                        &dungeon.monster_info, &e_levels, &dungeon.player.max_stats,
                    );
                } else {
                    command_state.after.store(false as u8, Ordering::Relaxed);
                }
            }
            Command::Again => {
                if command_state.last_comm.get() == Command::UnknownKey {
                    output::msg_str_in(ui, "you haven't typed a command yet");
                    command_state.after.store(false as u8, Ordering::Relaxed);
                } else {
                    command = command_state.last_comm.get();
                    command_state.again.store(1, Ordering::Relaxed);
                    continue 'dispatch;
                }
            }
            Command::Quaff => {
                let levels = e_levels;
                let fruit = dungeon.fruit();
                quaff(&mut dungeon.random.lock().unwrap(), dungeon, ui,
                    &dungeon.pot_info, &command_state.after, terse,
                    dungeon.player.max_stats().strength, &levels, &fruit, command_state.again.load(Ordering::Relaxed), &dungeon.player.inpack,
                    command_state.l_last_comm.get(), command_state.l_last_dir.get(), command_state.l_last_pick.get(), &command_state.last_comm,
                    &command_state.last_dir, &command_state.last_pick, &ui.mpos,
                    &ui.msg_esc, &dungeon.player.pack_used,
                    true, &arm_names, &ring_names, &scr_names,
                    &weap_names, &ws_names, &dungeon.player.max_stats,
                    &command_state.door_stop, &command_state.runch, &command_state.no_command);
            }
            Command::Quit => {
                command_state.after.store(false as u8, Ordering::Relaxed);
                quit(true);
            }
            Command::Inventory => {
                command_state.after.store(false as u8, Ordering::Relaxed);
                inventory(&crate::item::pack::pack_ptrs(dungeon), ItemFilter::Any,
                    dungeon, &ui.msg_esc, terse,
                    true, &arm_names, &pot_names, &ring_names,
                    &scr_names, &weap_names, &ws_names);
            }
            Command::InventorySelect => {
                command_state.after.store(false as u8, Ordering::Relaxed);
                picky_inven(dungeon, &ui.mpos, terse, true,
                    &arm_names, &pot_names, &ring_names, &scr_names,
                    &weap_names, &ws_names);
            }
            Command::Drop => drop(&mut dungeon.random.lock().unwrap(), dungeon,
                &command_state.after, command_state.again.load(Ordering::Relaxed), &dungeon.player.inpack, command_state.l_last_comm.get(), command_state.l_last_dir.get(),
                command_state.l_last_pick.get(), &command_state.last_comm, &command_state.last_dir,
                &command_state.last_pick, &ui.mpos, &ui.msg_esc,
                &dungeon.player.pack_used, terse, true,
                &arm_names, &pot_names, &ring_names, &scr_names, &weap_names, &ws_names,
                &dungeon.player.max_stats),
            Command::ReadScroll => read_scroll(&mut dungeon.random.lock().unwrap(), dungeon,
                ui, &dungeon.scr_info,
                &weap_names, &command_state.no_command, terse, &command_state.after,
                command_state.again.load(Ordering::Relaxed), &dungeon.player.inpack, command_state.l_last_comm.get(), command_state.l_last_dir.get(), command_state.l_last_pick.get(),
                &command_state.last_comm, &command_state.last_dir, &command_state.last_pick,
                &ui.mpos, &ui.msg_esc,
                &dungeon.player.pack_used, true, &arm_names, &pot_names,
                &ring_names, &ws_names, &dungeon.monster_info,
                &command_state.door_stop, &command_state.runch, &command_state.no_move),
            Command::Eat => eat(),
            Command::Wield => wield(&mut dungeon.random.lock().unwrap(), dungeon, terse,
                &command_state.after, command_state.again.load(Ordering::Relaxed), command_state.l_last_comm.get(), command_state.l_last_dir.get(), command_state.l_last_pick.get(),
                &command_state.last_comm, &command_state.last_dir, &command_state.last_pick,
                &ui.mpos, &ui.msg_esc, true,
                &arm_names, &pot_names, &ring_names, &scr_names, &weap_names, &ws_names,
                &dungeon.player.max_stats),
            Command::Wear => wear(&mut dungeon.random.lock().unwrap(), dungeon, terse,
                &command_state.after, command_state.again.load(Ordering::Relaxed), command_state.l_last_comm.get(), command_state.l_last_dir.get(), command_state.l_last_pick.get(),
                &command_state.last_comm, &command_state.last_dir, &command_state.last_pick,
                &ui.mpos, &ui.msg_esc, true,
                &arm_names, &pot_names, &ring_names, &scr_names, &weap_names, &ws_names),
            Command::TakeOff => take_off(&mut dungeon.random.lock().unwrap(), dungeon,
                terse, &command_state.after, true, &arm_names, &pot_names,
                &ring_names, &scr_names, &weap_names, &ws_names, &dungeon.player.max_stats),
            Command::RingOn => ring_on(&mut dungeon.random.lock().unwrap(), dungeon,
                terse, &ui.mpos, &command_state.after, command_state.again.load(Ordering::Relaxed), command_state.l_last_comm.get(),
                command_state.l_last_dir.get(), command_state.l_last_pick.get(), &command_state.last_comm, &command_state.last_dir,
                &command_state.last_pick, &ui.msg_esc, true,
                &arm_names, &pot_names, &ring_names, &scr_names, &weap_names, &ws_names,
                &dungeon.player.max_stats),
            Command::RingOff => ring_off(&mut dungeon.random.lock().unwrap(), dungeon,
                terse, &ui.mpos, true, &arm_names, &pot_names,
                &ring_names, &scr_names, &weap_names, &ws_names, &dungeon.player.max_stats),
            Command::Options => {
                crate::options::option_with_run_control(&command_state.door_stop, &command_state.runch);
                command_state.after.store(false as u8, Ordering::Relaxed);
            }
            Command::Call => {
                call();
                command_state.after.store(false as u8, Ordering::Relaxed);
            }
            Command::Descend => {
                command_state.after.store(false as u8, Ordering::Relaxed);
                d_level();
            }
            Command::Ascend => {
                command_state.after.store(false as u8, Ordering::Relaxed);
                u_level();
            }
            Command::Help => {
                command_state.after.store(false as u8, Ordering::Relaxed);
                help();
            }
            Command::Identify => {
                command_state.after.store(false as u8, Ordering::Relaxed);
                identify();
            }
            Command::Search => search_in(dungeon, ui, &mut dungeon.random.lock().unwrap()),
            Command::Zap => {
                if let Some(choice) = get_dir(command_state) {
                    do_zap(&mut dungeon.random.lock().unwrap(), dungeon,
                        &dungeon.ws_info, &command_state.after, choice.delta, terse,
                        command_state.again.load(Ordering::Relaxed), command_state.l_last_comm.get(), command_state.l_last_dir.get(), command_state.l_last_pick.get(),
                        &command_state.last_comm, &command_state.last_dir, &command_state.last_pick,
                        &ui.mpos, &ui.msg_esc,
                        true, &arm_names, &pot_names, &ring_names,
                        &scr_names, &weap_names, &command_state.count, &dungeon.player.quiet,
                        &command_state.has_hit, &command_state.to_death, &command_state.kamikaze,
                        &command_state.vf_hit, dungeon.fight_flush_atomic(), &dungeon.monster_info,
                        &e_levels);
                } else {
                    command_state.after.store(false as u8, Ordering::Relaxed);
                }
            }
            Command::Discover => command_state.after.store(0, Ordering::Relaxed),
            Command::MessageHistory => {
                command_state.after.store(false as u8, Ordering::Relaxed);
                output::msg_str_in(ui, &ui.huh_string());
            }
            Command::Refresh => {
                command_state.after.store(false as u8, Ordering::Relaxed);
                output::refresh();
            }
            Command::Version => {
                command_state.after.store(false as u8, Ordering::Relaxed);
                output::msg_str_in(ui, &format!(
                    "version {}. (mctesq was here)",
                    dungeon.release()
                ));
            }
            Command::Save => {
                command_state.after.store(false as u8, Ordering::Relaxed);
                save_game();
            }
            Command::Rest => {
                // Rest command
            }
            Command::Space => {
                command_state.after.store(false as u8, Ordering::Relaxed); // "Legal" illegal command
            }
            Command::FindTrap => {
                command_state.after.store(false as u8, Ordering::Relaxed);
                if let Some(choice) = get_dir(command_state) {
                    let hero = dungeon.player.pos();
                    let delta = hero + choice.delta;
                    if terse == 0 {
                        output::addmsg_str_in(ui, "You have found ");
                    }
                    if !crate::draw::is_trap_cell(delta.y, delta.x) {
                        output::msg_str_in(ui, "no trap there");
                    } else if dungeon.player.has_flag(MonsterFlags::HALU) {
                        let name = crate::game::globals::trap_name(
                            {
                                let mut random = dungeon.random.lock().unwrap();
                                random.rnd(GameConfig::TRAP_KIND_COUNT)
                            } as usize,
                        );
                        output::msg_str_in(ui, &name);
                    } else {
                        let name = crate::game::globals::trap_name(
                            crate::draw::trap_kind_at(delta.y, delta.x) as usize,
                        );
                        output::msg_str_in(ui, &name);
                        crate::draw::set_seen_at(delta.y, delta.x);
                    }
                }
            }
            Command::WizardToggle => {
                // Wizard toggle (was the `when '+'` arm under `#ifdef MASTER`)
                command_state.after.store(false as u8, Ordering::Relaxed);
                if MASTER {
                    if dungeon.wizard_mode() != 0 {
                        dungeon.set_wizard_mode(0);
                        turn_see(true as u8, &mut dungeon.random.lock().unwrap(), dungeon);
                        output::msg_str_in(ui, "not wizard any more");
                    } else {
                        dungeon.set_wizard_mode(1);
                        turn_see(false as u8, &mut dungeon.random.lock().unwrap(), dungeon);
                        output::msg_str_in(ui, &format!(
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
                command_state.after.store(false as u8, Ordering::Relaxed);
            }
            Command::MoveOn => {
                command_state.move_on.set(true);
                if let Some(choice) = get_dir(command_state) {
                    command = Command::Move(choice.direction);
                    command_state.repeat_command.set(Command::Move(choice.direction));
                    continue 'dispatch;
                } else {
                    command_state.after.store(false as u8, Ordering::Relaxed);
                }
            }
            Command::CurrentWeapon => {
                current(dungeon.player.equipment().weapon_id(), "wielding", "");
            }
            Command::CurrentArmor => {
                current(dungeon.player.equipment().armor_id(), "wearing", "");
            }
            Command::CurrentRings => {
                let eq = dungeon.player.equipment();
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
                ui.stat_msg.store(1, Ordering::Relaxed);
                output::status_in(dungeon, ui);
                ui.stat_msg.store(0, Ordering::Relaxed);
                command_state.after.store(false as u8, Ordering::Relaxed);
            }
            _ => {
                command_state.after.store(false as u8, Ordering::Relaxed);
                if MASTER && (dungeon.wizard_mode() != 0) {
                    match command {
                        Command::WizardPosition => {
                            let hero = dungeon.player.pos();
                            output::msg_str_in(ui, &format!("@ {},{}", hero.y, hero.x));
                        }
                        Command::WizardCreate => create_obj(),
                        Command::WizardInpack => {
                            output::msg_str_in(ui, &format!("inpack = {}", dungeon.player.inpack.load(Ordering::Relaxed)));
                        }
                        Command::WizardInventory => {
                            let _ = inventory(&dungeon.player.pack(), ItemFilter::Any,
                                dungeon, &ui.msg_esc, terse,
                                true, &arm_names, &pot_names, &ring_names,
                                &scr_names, &weap_names, &ws_names);
                        }
                        Command::WizardIdentify => whatis(false as u8, ItemFilter::Any),
                        Command::WizardDown => {
                            dungeon.set_current_depth(
                                dungeon.current_depth() + 1,
                            );
                            dungeon.new_level();
                        }
                        Command::WizardUp => {
                            dungeon.set_current_depth(
                                dungeon.current_depth() - 1,
                            );
                            dungeon.new_level();
                        }
                        Command::WizardMap => show_map(),
                        Command::WizardTeleport => teleport(&mut dungeon.random.lock().unwrap(), dungeon.see_floor_atomic(), dungeon.jump_atomic(), &command_state.firstmove, &command_state.door_stop, &command_state.runch, &dungeon.lamp_history, &command_state.no_move),
                        Command::WizardFood => {
                            output::msg_str_in(ui, &format!("food left: {}", dungeon.player.food_left.load(Ordering::Relaxed)));
                        }
                        Command::WizardAddPassage => add_pass(),
                        Command::WizardToggleSee => {
                            turn_see(if dungeon.player.has_flag(MonsterFlags::SEEMONST) {
                                true as u8
                            } else {
                                false as u8
                            }, &mut dungeon.random.lock().unwrap(), dungeon);
                        }
                        Command::WizardCharge => {
                            let item = get_item_id(
                                "charge",
                                ItemFilter::Category(ItemType::STICK),
                                dungeon, &command_state.after, command_state.again.load(Ordering::Relaxed), command_state.l_last_comm.get(),
                                command_state.l_last_dir.get(), command_state.l_last_pick.get(), &command_state.last_comm,
                                &command_state.last_dir, &command_state.last_pick, &ui.mpos,
                                &ui.msg_esc, terse, true,
                                &arm_names, &pot_names, &ring_names, &scr_names,
                                &weap_names, &ws_names,
                            ).selected();
                            if let Some(id) = item {
                                dungeon.objects.with_object_mut(id, |o| o.o_arm = 10000);
                            }
                        }
                        Command::WizardGear => {
                            let levels = e_levels;
                            for _ in 0..9 {
                                raise_level(&mut dungeon.random.lock().unwrap(), dungeon, &levels);
                            }
                            /*
                             * Give him a sword (+1,+1)
                             */
                            let sword = new_item_id(&dungeon.objects);
                            init_weapon(sword, TWOSWORD, &mut dungeon.random.lock().unwrap(),
                                dungeon, &dungeon.group);
                            dungeon.objects.with_object_mut(sword, |o| {
                                o.o_hplus = 1;
                                o.o_dplus = 1;
                            });
                            add_pack_id(Some(sword), true, dungeon, &dungeon.player.inpack,
                                &dungeon.player.pack_used, terse, true, &arm_names,
                                &pot_names, &ring_names, &scr_names, &weap_names, &ws_names);
                            dungeon.player.set_weapon_id(Some(sword));
                            /*
                             * And his suit of armor
                             */
                            let armor = new_item_id(&dungeon.objects);
                            dungeon.objects.with_object_mut(armor, |o| {
                                o.o_type = ItemType::Armor(PLATE_MAIL);
                                o.o_which = PLATE_MAIL;
                                o.o_arm = -5;
                                o.o_flags.insert(ObjectFlags::KNOW);
                                o.o_count = 1;
                                o.o_group = 0;
                            });
                            dungeon.player.set_armor_id(Some(armor));
                            add_pack_id(Some(armor), true, dungeon, &dungeon.player.inpack,
                                &dungeon.player.pack_used, terse, true, &arm_names,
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
    pickup
}

#[derive(Debug, PartialEq, Eq)]
enum TurnAction {
    Execute(Command),
    Cooldown,
}

fn select_turn_action(
    dungeon: &Dungeon,
    read_input: &mut impl FnMut() -> Command,
    recovered: impl FnOnce(),
    after_fresh_input: impl FnOnce(),
) -> TurnAction {
    let command_state = &dungeon.command_state;
    dispatch_after_cooldown(
        &command_state.no_command,
        || {
            dungeon.player.add_flag(MonsterFlags::RUN);
            recovered();
        },
        || read_ready_command(command_state, read_input, after_fresh_input),
    )
}

fn read_ready_command(
    command_state: &CommandState,
    read_input: &mut impl FnMut() -> Command,
    after_fresh_input: impl FnOnce(),
) -> Command {
    let automatic = command_state.running.load(Ordering::Relaxed) != 0
        || command_state.to_death.load(Ordering::Relaxed) != 0;
    let fresh_input = !automatic && command_state.count.load(Ordering::Relaxed) == 0;
    let mut command = command_state.next_command(
        automatic,
        command_state.runch.get(),
        &mut *read_input,
    );
    if fresh_input {
        after_fresh_input();
    }

    command_state.new_count.set(false);
    if let Command::Digit(first_digit) = command {
        command_state.count.store(0, Ordering::Relaxed);
        command_state.new_count.set(true);
        let (next_command, prefix_count) = Command::capture_count_prefix(first_digit, read_input);
        command = next_command;
        command_state.count.store(prefix_count, Ordering::Relaxed);
        command_state.repeat_command.set(command);
        if !command_state.repeat_command.get().is_repeatable() {
            command_state.count.store(0, Ordering::Relaxed);
        }
    }

    command
}

/// Ordinary signed arithmetic retains checked-debug / wrapping-release behavior.
/// No callbacks or locks span this update; it is not a concurrent transaction.
pub(crate) fn add_disabled_turns(counter: &AtomicI32, turns: i32) {
    counter.store(counter.load(Ordering::Relaxed) + turns, Ordering::Relaxed);
}

fn dispatch_after_cooldown(
    counter: &AtomicI32,
    recover: impl FnOnce(),
    ready: impl FnOnce() -> Command,
) -> TurnAction {
    if counter.load(Ordering::Relaxed) != 0 {
        counter.store(counter.load(Ordering::Relaxed) - 1, Ordering::Relaxed);
        if counter.load(Ordering::Relaxed) == 0 {
            recover();
        }
        // Recovery still consumes this turn, even if its callback changes state.
        TurnAction::Cooldown
    } else {
        TurnAction::Execute(ready())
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
    use super::{initial_move_budget, CommandState, CommandValue, TurnAction};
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
            TurnAction::Cooldown);
        assert_eq!(state.no_command.load(Ordering::Relaxed), 1);
        assert_eq!(dispatch_after_cooldown(&state.no_command, || {
            assert_eq!(state.no_command.load(Ordering::Relaxed), 0);
            state.no_command.store(4, Ordering::Relaxed);
        }, || panic!("recovery turn read input")), TurnAction::Cooldown);
        assert_eq!(state.no_command.load(Ordering::Relaxed), 4);
        assert_eq!(state.no_move.load(Ordering::Relaxed), 9);
        state.no_command.store(0, Ordering::Relaxed);
        assert_eq!(dispatch_after_cooldown(&state.no_command,
            || panic!("zero must not recover"), || Command::Inventory),
            TurnAction::Execute(Command::Inventory));
        state.no_command.store(-1, Ordering::Relaxed);
        assert_eq!(dispatch_after_cooldown(&state.no_command,
            || panic!("negative must not recover"), || panic!("negative cooldown read input")),
            TurnAction::Cooldown);
        assert_eq!(state.no_command.load(Ordering::Relaxed), -2);
    }

    #[test]
    fn interleaved_movement_rest_and_cooldown_match_isolated_turns() {
        use super::{do_command, Dungeon, UiState};
        use glam::IVec2;

        fn prepared(seed: i32) -> Dungeon {
            let dungeon = Dungeon::new_game(seed);
            dungeon.monster_list.clear();
            dungeon.monster_map.clear();
            dungeon.player.set_pos(IVec2::new(10, 10));
            dungeon.player.set_room(None);
            dungeon.with_level_mut(|level| {
                for x in 9..=13 {
                    level.map.set(IVec2::new(x, 10), crate::tile::Tile::Floor);
                    let index = 10 * crate::config::GameConfig::LEVEL_WIDTH + x as usize;
                    level.flags.real[index] = true;
                    level.flags.passage[index] = false;
                }
            });
            dungeon
        }

        let first = prepared(111);
        let second = prepared(222);
        let control = prepared(111);
        let first_ui = UiState::new();
        let second_ui = UiState::new();
        let control_ui = UiState::new();
        let mut other_turns = 0;
        let mut play_other = || {
            unsafe { do_command(&second, &second_ui, || Command::Rest) };
            other_turns += 1;
        };

        for command in [Command::Move(Direction::East), Command::Rest, Command::Move(Direction::East)] {
            unsafe { do_command(&first, &first_ui, || command) };
            play_other();
            unsafe { do_command(&control, &control_ui, || command) };
        }
        for dungeon in [&first, &control] {
            dungeon.command_state.no_command.store(1, Ordering::Relaxed);
            dungeon.player.remove_flag(super::MonsterFlags::RUN);
        }
        unsafe { do_command(&first, &first_ui, || panic!("cooldown consumed input")) };
        play_other();
        unsafe { do_command(&control, &control_ui, || panic!("cooldown consumed input")) };

        assert_eq!(first.player.pos(), IVec2::new(12, 10));
        assert_eq!(first.player.pos(), control.player.pos());
        assert_eq!(second.player.pos(), IVec2::new(10, 10));
        assert_eq!(other_turns, 4);
        assert_eq!(first.player.food_left.load(Ordering::Relaxed), control.player.food_left.load(Ordering::Relaxed));
        assert_eq!(first.command_state.last_comm.get(), control.command_state.last_comm.get());
        assert!(first.player.has_flag(super::MonsterFlags::RUN));
        assert_eq!(first.random.lock().unwrap().rnd(1000), control.random.lock().unwrap().rnd(1000));
    }

    #[test]
    fn select_turn_action_recovers_only_the_supplied_player() {
        use super::{select_turn_action, Dungeon, MonsterFlags};

        let dungeon = Dungeon::empty();
        let other = Dungeon::empty();
        dungeon.player.remove_flag(MonsterFlags::RUN);
        other.player.remove_flag(MonsterFlags::RUN);
        dungeon.command_state.no_command.store(2, Ordering::Relaxed);
        other.command_state.no_command.store(27, Ordering::Relaxed);
        let mut read = || panic!("cooldown read input");
        assert_eq!(
            select_turn_action(&dungeon, &mut read, || panic!("recovered too soon"), || {}),
            TurnAction::Cooldown,
        );
        assert!(!dungeon.player.has_flag(MonsterFlags::RUN));
        let mut recovered = false;
        assert_eq!(
            select_turn_action(&dungeon, &mut read, || recovered = true, || {}),
            TurnAction::Cooldown,
        );
        assert!(recovered && dungeon.player.has_flag(MonsterFlags::RUN));
        assert!(!other.player.has_flag(MonsterFlags::RUN));
        assert_eq!(other.command_state.no_command.load(Ordering::Relaxed), 27);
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
        let running = std::sync::atomic::AtomicU8::new(0);
        let after = std::sync::atomic::AtomicU8::new(1);
        state.last_dir.set(Direction::West);
        state.run_command.set(Command::Run(Direction::East));
        for direction in [Direction::North, Direction::SouthWest, Direction::None] {
            unsafe { crate::entity::player::do_run(direction, &running, &after, &state.runch); }
            assert_eq!(running.load(Ordering::Relaxed), 1);
            assert_eq!(after.load(Ordering::Relaxed), 0);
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
    crate::ui::terminal::UI.save_msg.store(0, Ordering::Relaxed);
    DUNGEON.command_state.count.store(0, Ordering::Relaxed);
    msg_str(&format!(
        "illegal command '{}'",
        command.illegal_command_name()
    ));
    crate::ui::terminal::UI.save_msg.store(1, Ordering::Relaxed);
}

// ─── search() ─────────────────────────────────────────────────────────────────

/// search:
/// Player gropes about him to find hidden things.
///
/// Uses dungeon-owned repeat count and globals: hero, player, places (via chat/flat), running,
/// terse, tr_name.
pub unsafe fn search(random: &mut Random) {
    search_in(&DUNGEON, &crate::ui::terminal::UI, random);
}

pub(crate) unsafe fn search_in(dungeon: &Dungeon, ui: &UiState, random: &mut Random) {
    let state = &dungeon.command_state;
    let hero = dungeon.player.pos();
    let ey = hero.y + 1;
    let ex = hero.x + 1;
    let mut probinc: i32 = 0;
    let mut found = false;

    if dungeon.player.has_flag(MonsterFlags::HALU) {
        probinc += 3;
    }
    if dungeon.player.has_flag(MonsterFlags::BLIND) {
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
            let flags = crate::draw::flat_at_in(dungeon, y, x);
            if (flags as u8 & F_REAL as u8) == 0 {
                let tile = dungeon.with_level(|level| level.tile_at(y as usize, x as usize));
                match tile {
                    crate::tile::Tile::Wall | crate::tile::Tile::HiddenDoor => {
                        if random.rnd(5 + probinc) == 0
                        {
                            crate::draw::reveal_secret_at_in(dungeon, y, x);
                            output::msg_str_in(ui, "a secret door");
                            found = true;
                            dungeon.command_state.count.store(0, Ordering::Relaxed);
                            dungeon.command_state.running.store(false as u8, Ordering::Relaxed);
                        }
                    }
                    crate::tile::Tile::Trap(_) => {
                        if random.rnd(2 + probinc) == 0
                        {
                            dungeon.with_level_mut(|current| {
                                current.reveal_trap(y as usize, x as usize);
                            });
                            if terse == 0 {
                                output::addmsg_str_in(ui, "you found ");
                            }
                            if dungeon.player.has_flag(MonsterFlags::HALU) {
                                let name = crate::game::globals::trap_name(
                                    random.rnd(GameConfig::TRAP_KIND_COUNT) as usize,
                                );
                                output::msg_str_in(ui, &name);
                            } else {
                                let name = crate::game::globals::trap_name(
                                    tile.trap() as usize,
                                );
                                output::msg_str_in(ui, &name);
                            }
                            found = true;
                            dungeon.command_state.count.store(0, Ordering::Relaxed);
                            dungeon.command_state.running.store(false as u8, Ordering::Relaxed);
                        }
                    }
                    crate::tile::Tile::Empty => {
                        if random.rnd(3 + probinc) == 0
                        {
                            crate::draw::reveal_secret_at_in(dungeon, y, x);
                            found = true;
                            dungeon.command_state.count.store(0, Ordering::Relaxed);
                            dungeon.command_state.running.store(false as u8, Ordering::Relaxed);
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
        crate::draw::look_in(dungeon, ui, 0, random, dungeon.see_floor_atomic(), dungeon.jump_atomic(), &state.firstmove, &state.door_stop, &state.runch, &dungeon.lamp_history);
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
    let arm_names = DUNGEON.arm_info.read().unwrap().clone();
    let pot_names = DUNGEON.pot_info.read().unwrap().clone();
    let ring_names = DUNGEON.ring_info.read().unwrap().clone();
    let scr_names = DUNGEON.scr_info.read().unwrap().clone();
    let weap_names = DUNGEON.weap_info.read().unwrap().clone();
    let ws_names = DUNGEON.ws_info.read().unwrap().clone();
    let Some(obj) = get_item_id("call", ItemFilter::Callable, &DUNGEON,
        &DUNGEON.command_state.after, DUNGEON.command_state.again.load(Ordering::Relaxed), DUNGEON.command_state.l_last_comm.get(), DUNGEON.command_state.l_last_dir.get(), DUNGEON.command_state.l_last_pick.get(),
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

    // Copy the item name before prompting and write the guess afterwards.
    let which = o_which as usize;
    let info = match otype {
        ItemType::Ring(_) => DUNGEON.ring_info.read().unwrap()[which].clone(),
        ItemType::Potion(_) => DUNGEON.pot_info.read().unwrap()[which].clone(),
        ItemType::Scroll(_) => DUNGEON.scr_info.read().unwrap()[which].clone(),
        _ => DUNGEON.ws_info.read().unwrap()[which].clone(),
    };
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
        match otype {
            ItemType::Ring(_) => DUNGEON.ring_info.write().unwrap()[which].oi_guess = Some(text),
            ItemType::Potion(_) => DUNGEON.pot_info.write().unwrap()[which].oi_guess = Some(text),
            ItemType::Scroll(_) => DUNGEON.scr_info.write().unwrap()[which].oi_guess = Some(text),
            _ => DUNGEON.ws_info.write().unwrap()[which].oi_guess = Some(text),
        }
    }
}

// ─── current() ────────────────────────────────────────────────────────────────

/// current:
/// Print the currently equipped weapon/armor/ring, identified by arena handle.
///
/// Uses globals: after, terse. Equipment suffixes are suppressed by value.
pub unsafe fn current(cur: Option<crate::item::arena::ThingId>, how: &str, where_: &str) {
    DUNGEON.command_state.after.store(false as u8, Ordering::Relaxed);
    if let Some(id) = cur {
        if terse == 0 {
            addmsg_str(&format!("you are {} (", how));
        }
        let arm_names = DUNGEON.arm_info.read().unwrap().clone();
        let pot_names = DUNGEON.pot_info.read().unwrap().clone();
        let ring_names = DUNGEON.ring_info.read().unwrap().clone();
        let scr_names = DUNGEON.scr_info.read().unwrap().clone();
        let weap_names = DUNGEON.weap_info.read().unwrap().clone();
        let ws_names = DUNGEON.ws_info.read().unwrap().clone();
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
        let arm_names = DUNGEON.arm_info.read().unwrap().clone();
        let pot_names = DUNGEON.pot_info.read().unwrap().clone();
        let ring_names = DUNGEON.ring_info.read().unwrap().clone();
        let scr_names = DUNGEON.scr_info.read().unwrap().clone();
        let weap_names = DUNGEON.weap_info.read().unwrap().clone();
        let ws_names = DUNGEON.ws_info.read().unwrap().clone();
        let otype = crate::item::arena::with_object(&DUNGEON.objects, obj, |o| o.o_type).unwrap_or(ItemType::None);
        msg_str(&format!(
            "{}) {}",
            crate::draw::item_glyph(otype),
            inv_name_id(obj, false, &DUNGEON, true, &arm_names,
                &pot_names, &ring_names, &scr_names, &weap_names, &ws_names)
        ));
    }
}
