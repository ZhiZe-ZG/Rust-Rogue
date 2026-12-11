//! Resumable turn scheduling, including direction and item selection for throws.

use std::sync::atomic::{AtomicI32, Ordering};

use crate::command::Command;
use crate::command_dispatch::{execute_command, CommandResult};
use crate::daemon::{run_daemons_in, run_fuses_in};
use crate::direction::{Direction, DirectionChoice};
use crate::dungeon::{Dungeon, RunEnd};
use crate::entity::player::MonsterFlags;
use crate::game::globals::terse;
use crate::item::arena::ThingId;
use crate::item::pack::pick_up;
use crate::item::weapons::throw_item;
use crate::misc::choose_direction;
use crate::ui::{output, terminal::UiState};

const BEFORE: i32 = 1;
const AFTER: i32 = 2;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[must_use]
pub(crate) enum TurnProgress {
    AwaitingCommand,
    AwaitingRepeatCount,
    AwaitingThrowDirection,
    AwaitingThrowItem,
    ShowThrowInventory,
    AwaitingApplication(ApplicationRequest),
    RunEnded(RunEnd),
    /// A command or cooldown was processed. This turn still has actions left.
    ActionComplete,
    /// The after-turn effects have run. The next advance starts a new turn.
    TurnComplete,
    Finished,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ApplicationRequest {
    Save,
    Shell,
    Quit,
}

pub(crate) enum ApplicationResult {
    SaveCompleted { filename: String },
    SaveCancelled,
    SaveFailed,
    ShellReturned,
    QuitConfirmed,
    QuitCancelled,
}

pub(crate) enum ThrowDirectionInput {
    Choose(Direction),
    Invalid,
    Cancel,
}

pub(crate) enum ThrowItemInput {
    Select(ThingId),
    Invalid(u8),
    List,
    Cancel,
}

#[derive(Clone, Copy)]
enum TurnPhase {
    Begin,
    PrepareAction {
        remaining: u8,
    },
    Waiting {
        remaining: u8,
        count: Option<i32>,
    },
    ThrowDirection {
        remaining: u8,
    },
    ThrowItem {
        remaining: u8,
        choice: DirectionChoice,
    },
    Application {
        remaining: u8,
        request: ApplicationRequest,
    },
    Finished,
}

/// One driver per session. No state lock is held when control returns to the
/// caller for input or between automatic actions.
pub(crate) struct TurnLoop<'a> {
    dungeon: &'a Dungeon,
    ui: &'a UiState,
    exit_requested: &'a dyn Fn() -> bool,
    phase: TurnPhase,
}

impl<'a> TurnLoop<'a> {
    pub(crate) fn new(
        dungeon: &'a Dungeon,
        ui: &'a UiState,
        exit_requested: &'a dyn Fn() -> bool,
    ) -> Self {
        Self {
            dungeon,
            ui,
            exit_requested,
            phase: TurnPhase::Begin,
        }
    }

    /// Run up to one action, or return the input that is already pending.
    pub(crate) fn advance(&mut self) -> TurnProgress {
        if self.should_stop() {
            return self.finish();
        }
        let remaining = match self.phase {
            TurnPhase::Begin => {
                let budget = if self.dungeon.player.has_flag(MonsterFlags::HASTE) {
                    2
                } else {
                    1
                };
                self.run_scheduled_effects(BEFORE);
                if self.should_stop() {
                    return self.finish();
                }
                budget
            }
            TurnPhase::PrepareAction { remaining } => remaining,
            TurnPhase::Waiting { count, .. } => return awaiting_input(count),
            TurnPhase::ThrowDirection { .. } => return TurnProgress::AwaitingThrowDirection,
            TurnPhase::ThrowItem { .. } => return TurnProgress::AwaitingThrowItem,
            TurnPhase::Application { request, .. } => return TurnProgress::AwaitingApplication(request),
            TurnPhase::Finished => return TurnProgress::Finished,
        } - 1;

        self.prepare_action();
        let state = &self.dungeon.command_state;
        if consume_cooldown(&state.no_command, || {
            self.dungeon.player.add_flag(MonsterFlags::RUN);
            output::msg_str_in(self.ui, "you can move again");
        }) {
            self.complete_action(remaining, None)
        } else if let Some(command) = state.automatic_command() {
            self.accept_command(remaining, None, command, false)
        } else if self.should_stop() {
            self.finish()
        } else {
            self.phase = TurnPhase::Waiting {
                remaining,
                count: None,
            };
            TurnProgress::AwaitingCommand
        }
    }

    /// Supply one command or prefix digit. Input outside a waiting phase is
    /// rejected without advancing the game.
    pub(crate) fn submit(&mut self, command: Command) -> Option<TurnProgress> {
        let TurnPhase::Waiting { remaining, count } = self.phase else {
            return None;
        };
        Some(self.accept_command(remaining, count, command, count.is_none()))
    }

    pub(crate) fn save_snapshot(&self) -> Option<crate::state::GameSnapshot> {
        if matches!(self.phase, TurnPhase::Application { request: ApplicationRequest::Save, .. }) {
            Some(crate::state::build_snapshot(self.dungeon, self.ui))
        } else {
            None
        }
    }

    pub(crate) fn resume_application(&mut self, result: ApplicationResult) -> Option<TurnProgress> {
        use ApplicationResult::*;
        let TurnPhase::Application { remaining, request } = self.phase else {
            return None;
        };
        if self.should_stop() {
            return Some(self.finish());
        }
        let progress = match (request, result) {
            (ApplicationRequest::Save, SaveCompleted { filename }) => {
                self.dungeon.set_file_name(filename);
                self.finish()
            }
            (ApplicationRequest::Quit, QuitConfirmed) => self.finish(),
            (ApplicationRequest::Quit, QuitCancelled) => {
                let state = &self.dungeon.command_state;
                state.count.store(0, Ordering::Relaxed);
                state.to_death.store(0, Ordering::Relaxed);
                self.complete_action(remaining, None)
            }
            (ApplicationRequest::Save, SaveCancelled | SaveFailed)
            | (ApplicationRequest::Shell, ShellReturned) => self.complete_action(remaining, None),
            _ => return None,
        };
        Some(progress)
    }

    pub(crate) fn submit_throw_direction(
        &mut self,
        input: ThrowDirectionInput,
    ) -> Option<TurnProgress> {
        let TurnPhase::ThrowDirection { remaining } = self.phase else {
            return None;
        };
        if self.should_stop() {
            return Some(self.finish());
        }
        Some(match input {
            ThrowDirectionInput::Choose(direction) if direction != Direction::None => {
                self.dungeon.command_state.last_dir.set(direction);
                self.begin_throw_item(remaining, direction)
            }
            ThrowDirectionInput::Choose(_) | ThrowDirectionInput::Invalid => {
                self.ui.set_mpos(0);
                self.prompt_for_throw_direction(remaining)
            }
            ThrowDirectionInput::Cancel => self.cancel_throw(remaining),
        })
    }

    pub(crate) fn submit_throw_item(&mut self, input: ThrowItemInput) -> Option<TurnProgress> {
        let TurnPhase::ThrowItem { remaining, choice } = self.phase else {
            return None;
        };
        if self.should_stop() {
            return Some(self.finish());
        }
        self.ui.set_mpos(0);
        Some(match input {
            ThrowItemInput::Cancel => self.cancel_throw(remaining),
            ThrowItemInput::List => TurnProgress::ShowThrowInventory,
            ThrowItemInput::Select(id) if self.is_carried(id) => {
                throw_item(self.dungeon, self.ui, id, choice.delta);
                self.complete_action(remaining, None)
            }
            ThrowItemInput::Select(_) => {
                output::msg_str_in(self.ui, "you are no longer carrying that item");
                TurnProgress::AwaitingThrowItem
            }
            ThrowItemInput::Invalid(letter) => {
                output::msg_str_in(
                    self.ui,
                    &format!("'{}' is not a valid item", output::format_key(letter)),
                );
                TurnProgress::AwaitingThrowItem
            }
        })
    }

    fn accept_command(
        &mut self,
        remaining: u8,
        count: Option<i32>,
        command: Command,
        fresh_input: bool,
    ) -> TurnProgress {
        let state = &self.dungeon.command_state;
        if fresh_input {
            state.move_on.set(false);
            if self.ui.get_mpos() != 0 {
                output::msg_str_in(self.ui, "");
            }
        }

        if count.is_none() {
            state.new_count.set(false);
        }
        if let Command::Digit(digit) = command {
            if count.is_none() {
                state.count.store(0, Ordering::Relaxed);
                state.new_count.set(true);
            }
            if self.should_stop() {
                return self.finish();
            }
            let count = (count.unwrap_or(0) * 10 + i32::from(digit)).min(255);
            self.phase = TurnPhase::Waiting {
                remaining,
                count: Some(count),
            };
            return TurnProgress::AwaitingRepeatCount;
        }

        if let Some(count) = count {
            state.repeat_command.set(command);
            let count = if command.is_repeatable() { count } else { 0 };
            state.count.store(count, Ordering::Relaxed);
        }
        if self.should_stop() {
            return self.finish();
        }
        match execute_command(self.dungeon, self.ui, command) {
            CommandResult::Complete { pickup } => self.complete_action(remaining, pickup),
            CommandResult::Save => self.request_application(remaining, ApplicationRequest::Save),
            CommandResult::Shell => self.request_application(remaining, ApplicationRequest::Shell),
            CommandResult::Quit => self.request_application(remaining, ApplicationRequest::Quit),
            CommandResult::Throw => {
                if let Some(direction) = state.repeated_direction() {
                    self.begin_throw_item(remaining, direction)
                } else {
                    self.prompt_for_throw_direction(remaining)
                }
            }
        }
    }

    fn request_application(&mut self, remaining: u8, request: ApplicationRequest) -> TurnProgress {
        self.phase = TurnPhase::Application { remaining, request };
        TurnProgress::AwaitingApplication(request)
    }

    fn prompt_for_throw_direction(&mut self, remaining: u8) -> TurnProgress {
        self.phase = TurnPhase::ThrowDirection { remaining };
        output::msg_str_in(self.ui, "which direction? ");
        TurnProgress::AwaitingThrowDirection
    }

    fn begin_throw_item(&mut self, remaining: u8, direction: Direction) -> TurnProgress {
        // Confusion changes the motion before item selection, including if
        // the player later cancels. Repeat history keeps the requested direction.
        let choice = choose_direction(self.dungeon, direction);
        self.ui.set_mpos(0);

        if self.dungeon.player.pack().is_empty() {
            output::msg_str_in(self.ui, "you aren't carrying anything");
            return self.complete_action(remaining, None);
        }
        let state = &self.dungeon.command_state;
        if state.again.load(Ordering::Relaxed) != 0 {
            if let Some(id) = state.last_pick.get().filter(|&id| self.is_carried(id)) {
                throw_item(self.dungeon, self.ui, id, choice.delta);
            } else {
                output::msg_str_in(self.ui, "you ran out");
            }
            return self.complete_action(remaining, None);
        }

        self.phase = TurnPhase::ThrowItem { remaining, choice };
        TurnProgress::AwaitingThrowItem
    }

    fn is_carried(&self, id: ThingId) -> bool {
        self.dungeon.player.pack().contains(&id)
            && self.dungeon.objects.with_object(id, |_| ()).is_some()
    }

    fn cancel_throw(&mut self, remaining: u8) -> TurnProgress {
        let state = &self.dungeon.command_state;
        state.restore_command_history();
        state.after.store(0, Ordering::Relaxed);
        self.ui.set_mpos(0);
        output::msg_str_in(self.ui, "");
        self.complete_action(remaining, None)
    }

    fn prepare_action(&self) {
        let dungeon = self.dungeon;
        let ui = self.ui;
        let state = &dungeon.command_state;
        state.again.store(0, Ordering::Relaxed);
        let update_level = || {
            let view = crate::draw::update_level_visibility(dungeon, &mut dungeon.random.lock().unwrap());
            crate::daemon::present_level_view(dungeon, ui, view);
        };
        // A level transition may retry this action before after-turn effects run.
        update_level();
        let look = |wakeup| {
            let view = crate::draw::update_visibility(
                dungeon,
                wakeup,
                &mut dungeon.random.lock().unwrap(),
                dungeon.see_floor_atomic(),
                dungeon.jump_atomic(),
                &state.firstmove,
                &state.door_stop,
                &state.runch,
                &dungeon.lamp_history,
            );
            view.show(ui);
        };
        if state.has_hit.load(Ordering::Relaxed) != 0 {
            look(0);
            output::endmsg_in(ui);
            state.has_hit.store(0, Ordering::Relaxed);
        }
        look(1);
        if state.running.load(Ordering::Relaxed) == 0 {
            state.door_stop.store(0, Ordering::Relaxed);
        }
        update_level();
        ui.move_cursor(dungeon.player.pos());
        if dungeon.jump_atomic().load(Ordering::Relaxed) == 0
            || (state.running.load(Ordering::Relaxed) == 0
                && state.count.load(Ordering::Relaxed) == 0)
        {
            output::refresh_in(ui);
        }
        state.after.store(1, Ordering::Relaxed);
    }

    fn complete_action(&mut self, mut remaining: u8, pickup: Option<u8>) -> TurnProgress {
        if self.should_stop() {
            return self.finish();
        }
        let dungeon = self.dungeon;
        let state = &dungeon.command_state;
        if let Some(code) = pickup {
            let arm_names = dungeon.arm_info.read().unwrap().clone();
            let pot_names = dungeon.pot_info.read().unwrap().clone();
            let ring_names = dungeon.ring_info.read().unwrap().clone();
            let scr_names = dungeon.scr_info.read().unwrap().clone();
            let weap_names = dungeon.weap_info.read().unwrap().clone();
            let ws_names = dungeon.ws_info.read().unwrap().clone();
            pick_up(
                code,
                dungeon,
                &dungeon.player.inpack,
                state.move_on.get(),
                &dungeon.player.pack_used,
                &dungeon.player.purse,
                terse,
                true,
                &arm_names,
                &pot_names,
                &ring_names,
                &scr_names,
                &weap_names,
                &ws_names,
            );
        }
        if state.running.load(Ordering::Relaxed) == 0 {
            state.door_stop.store(0, Ordering::Relaxed);
        }
        if state.after.load(Ordering::Relaxed) == 0 {
            remaining += 1;
        }
        if remaining != 0 {
            self.phase = TurnPhase::PrepareAction { remaining };
            TurnProgress::ActionComplete
        } else {
            self.run_scheduled_effects(AFTER);
            if self.should_stop() {
                return self.finish();
            }
            self.phase = TurnPhase::Begin;
            TurnProgress::TurnComplete
        }
    }

    fn run_scheduled_effects(&self, when: i32) {
        run_daemons_in(
            self.dungeon,
            self.ui,
            when,
            &mut self.dungeon.random.lock().unwrap(),
        );
        run_fuses_in(
            self.dungeon,
            self.ui,
            when,
            &mut self.dungeon.random.lock().unwrap(),
        );
    }

    fn should_stop(&self) -> bool {
        !self.dungeon.playing() || (self.exit_requested)()
    }

    fn finish(&mut self) -> TurnProgress {
        self.phase = TurnPhase::Finished;
        match self.dungeon.take_run_end() {
            Some(end) => TurnProgress::RunEnded(end),
            None => TurnProgress::Finished,
        }
    }
}

fn awaiting_input(count: Option<i32>) -> TurnProgress {
    if count.is_some() {
        TurnProgress::AwaitingRepeatCount
    } else {
        TurnProgress::AwaitingCommand
    }
}

fn consume_cooldown(counter: &AtomicI32, recover: impl FnOnce()) -> bool {
    if counter.load(Ordering::Relaxed) == 0 {
        return false;
    }
    counter.store(counter.load(Ordering::Relaxed) - 1, Ordering::Relaxed);
    if counter.load(Ordering::Relaxed) == 0 {
        recover();
    }
    // Recovery still uses the action, even if the callback changes the counter.
    true
}

#[cfg(test)]
mod tests {
    use std::cell::Cell;

    use glam::IVec2;

    use super::*;
    use crate::config::GameConfig;
    use crate::daemon::Daemon;
    use crate::direction::Direction;
    use crate::tile::Tile;
    use TurnProgress::*;

    fn prepared(seed: i32) -> Dungeon {
        let dungeon = Dungeon::new_game(seed);
        dungeon.monster_list.clear();
        dungeon.monster_map.clear();
        dungeon.player.set_pos(IVec2::new(10, 10));
        dungeon.player.set_room(None);
        dungeon.with_level_mut(|level| {
            for x in 9..=13 {
                level.map.set(IVec2::new(x, 10), Tile::Floor);
                let index = 10 * GameConfig::LEVEL_WIDTH + x as usize;
                level.flags.real[index] = true;
                level.flags.passage[index] = false;
            }
        });
        dungeon
    }

    fn play(turns: &mut TurnLoop<'_>, command: Command) {
        assert_eq!(turns.advance(), AwaitingCommand);
        assert_eq!(turns.submit(command), Some(TurnComplete));
    }

    fn fuse_time(dungeon: &Dungeon, phase: i32, daemon: Daemon) -> i32 {
        dungeon
            .scheduler
            .snapshot()
            .into_iter()
            .find(|slot| slot.d_type == phase && slot.d_func == Some(daemon))
            .unwrap()
            .d_time
    }

    #[test]
    fn waiting_and_retries_preserve_haste_budget_and_scheduled_effects() {
        let dungeon = prepared(111);
        let ui = UiState::new();
        dungeon.player.add_flag(MonsterFlags::HASTE);
        dungeon.scheduler.fuse(Daemon::Nohaste, 0, 1, BEFORE);
        let after_time = fuse_time(&dungeon, AFTER, Daemon::Swander);
        let mut turns = TurnLoop::new(&dungeon, &ui, &|| false);

        assert_eq!(turns.submit(Command::Rest), None);
        assert_eq!(turns.advance(), AwaitingCommand);
        assert!(!dungeon.player.has_flag(MonsterFlags::HASTE));
        // A new BEFORE fuse makes a duplicate effect observable while suspended.
        dungeon.scheduler.fuse(Daemon::Nohaste, 0, 3, BEFORE);
        assert_eq!(turns.advance(), AwaitingCommand);
        assert_eq!(turns.submit(Command::Space), Some(ActionComplete));
        assert_eq!(turns.advance(), AwaitingCommand);
        assert_eq!(turns.submit(Command::Rest), Some(ActionComplete));
        assert_eq!(turns.advance(), AwaitingCommand);
        assert_eq!(fuse_time(&dungeon, BEFORE, Daemon::Nohaste), 3);
        assert_eq!(fuse_time(&dungeon, AFTER, Daemon::Swander), after_time);
        assert_eq!(turns.submit(Command::Rest), Some(TurnComplete));
        assert_eq!(fuse_time(&dungeon, AFTER, Daemon::Swander), after_time - 1);
        assert_eq!(turns.advance(), AwaitingCommand);
        assert_eq!(fuse_time(&dungeon, BEFORE, Daemon::Nohaste), 2);
        assert_eq!(turns.submit(Command::Rest), Some(TurnComplete));
    }

    #[test]
    fn repeat_count_input_resumes_and_each_automatic_move_yields() {
        let dungeon = prepared(111);
        let ui = UiState::new();
        let mut turns = TurnLoop::new(&dungeon, &ui, &|| false);
        let state = &dungeon.command_state;
        let start = dungeon.player.pos();

        state.move_on.set(true);
        assert_eq!(turns.advance(), AwaitingCommand);
        assert!(state.move_on.get());
        assert_eq!(turns.submit(Command::Digit(0)), Some(AwaitingRepeatCount));
        assert!(!state.move_on.get());
        assert_eq!(turns.advance(), AwaitingRepeatCount);
        assert_eq!(turns.submit(Command::Digit(3)), Some(AwaitingRepeatCount));
        assert_eq!(dungeon.player.pos(), start);
        assert_eq!(
            turns.submit(Command::Move(Direction::East)),
            Some(TurnComplete)
        );
        assert_eq!(dungeon.player.pos(), start + IVec2::X);
        assert_eq!(state.count.load(Ordering::Relaxed), 2);

        state.move_on.set(true);
        assert_eq!(turns.submit(Command::Rest), None);
        assert_eq!(turns.advance(), TurnComplete);
        assert_eq!(dungeon.player.pos(), start + IVec2::new(2, 0));
        assert_eq!(turns.advance(), TurnComplete);
        assert_eq!(dungeon.player.pos(), start + IVec2::new(3, 0));
        assert_eq!(state.count.load(Ordering::Relaxed), 0);
        assert!(state.move_on.get());

        assert_eq!(turns.advance(), AwaitingCommand);
        for _ in 0..3 {
            assert_eq!(turns.submit(Command::Digit(9)), Some(AwaitingRepeatCount));
        }
        assert_eq!(turns.submit(Command::Rest), Some(TurnComplete));
        assert_eq!(state.count.load(Ordering::Relaxed), 254);
        assert!(!state.move_on.get());
    }

    #[test]
    fn run_and_cooldown_yield_without_reading_input() {
        let dungeon = prepared(111);
        let ui = UiState::new();
        let mut turns = TurnLoop::new(&dungeon, &ui, &|| false);
        let state = &dungeon.command_state;
        dungeon.player.remove_flag(MonsterFlags::RUN);
        state.no_command.store(2, Ordering::Relaxed);
        assert_eq!(turns.advance(), TurnComplete);
        assert!(!dungeon.player.has_flag(MonsterFlags::RUN));
        assert_eq!(turns.advance(), TurnComplete);
        assert!(dungeon.player.has_flag(MonsterFlags::RUN));

        assert_eq!(turns.advance(), AwaitingCommand);
        assert_eq!(
            turns.submit(Command::Run(Direction::East)),
            Some(ActionComplete)
        );
        assert_eq!(dungeon.player.pos(), IVec2::new(10, 10));
        assert_eq!(turns.advance(), TurnComplete);
        assert_eq!(dungeon.player.pos(), IVec2::new(11, 10));
        assert_eq!(turns.advance(), TurnComplete);
        assert_eq!(dungeon.player.pos(), IVec2::new(12, 10));
    }

    #[test]
    fn interleaved_movement_rest_and_cooldown_match_isolated_turns() {
        let first = prepared(111);
        let second = prepared(222);
        let control = prepared(111);
        let first_ui = UiState::new();
        let second_ui = UiState::new();
        let control_ui = UiState::new();
        let mut first_turns = TurnLoop::new(&first, &first_ui, &|| false);
        let mut second_turns = TurnLoop::new(&second, &second_ui, &|| false);
        let mut control_turns = TurnLoop::new(&control, &control_ui, &|| false);
        for command in [
            Command::Move(Direction::East),
            Command::Rest,
            Command::Move(Direction::East),
        ] {
            assert_eq!(first_turns.advance(), AwaitingCommand);
            play(&mut second_turns, Command::Rest);
            assert_eq!(first_turns.submit(command), Some(TurnComplete));
            play(&mut control_turns, command);
        }
        for dungeon in [&first, &control] {
            dungeon.command_state.no_command.store(1, Ordering::Relaxed);
            dungeon.player.remove_flag(MonsterFlags::RUN);
        }
        assert_eq!(first_turns.advance(), TurnComplete);
        play(&mut second_turns, Command::Rest);
        assert_eq!(control_turns.advance(), TurnComplete);

        assert_eq!(first.player.pos(), IVec2::new(12, 10));
        assert_eq!(first.player.pos(), control.player.pos());
        assert_eq!(second.player.pos(), IVec2::new(10, 10));
        assert_eq!(
            first.player.food_left.load(Ordering::Relaxed),
            control.player.food_left.load(Ordering::Relaxed)
        );
        assert_eq!(
            first.command_state.last_comm.get(),
            control.command_state.last_comm.get()
        );
        assert!(first.player.has_flag(MonsterFlags::RUN));
        assert_eq!(
            first.random.lock().unwrap().rnd(1000),
            control.random.lock().unwrap().rnd(1000)
        );
    }

    fn arrow_stack(dungeon: &Dungeon) -> ThingId {
        dungeon
            .player
            .pack()
            .into_iter()
            .find(|&id| {
                dungeon.objects.with_object(id, |o| {
                    matches!(o.o_type, crate::item::item_type::ItemType::Weapon(_)) && o.o_count > 1
                }) == Some(true)
            })
            .unwrap()
    }

    #[test]
    fn throw_waits_for_both_answers_and_repeats_from_a_stack() {
        let dungeon = prepared(111);
        let ui = UiState::new();
        let mut turns = TurnLoop::new(&dungeon, &ui, &|| false);
        let arrows = arrow_stack(&dungeon);
        let count = || dungeon.objects.with_object(arrows, |o| o.o_count).unwrap();
        let initial_count = count();
        let after_time = fuse_time(&dungeon, AFTER, Daemon::Swander);

        assert_eq!(turns.advance(), AwaitingCommand);
        assert_eq!(turns.submit(Command::Throw), Some(AwaitingThrowDirection));
        assert_eq!(
            turns.submit_throw_item(ThrowItemInput::Select(arrows)),
            None
        );
        assert_eq!(
            turns.submit_throw_direction(ThrowDirectionInput::Invalid),
            Some(AwaitingThrowDirection)
        );
        assert_eq!(turns.advance(), AwaitingThrowDirection);
        assert_eq!(
            turns.submit_throw_direction(ThrowDirectionInput::Choose(Direction::East)),
            Some(AwaitingThrowItem)
        );
        assert!(dungeon.random.try_lock().is_ok());
        assert_eq!(
            turns.submit_throw_item(ThrowItemInput::List),
            Some(ShowThrowInventory)
        );
        assert_eq!(turns.advance(), AwaitingThrowItem);
        assert_eq!(
            turns.submit_throw_item(ThrowItemInput::Invalid(b'z')),
            Some(AwaitingThrowItem)
        );
        let uncarried = dungeon.objects.new_item_id();
        assert_eq!(
            turns.submit_throw_item(ThrowItemInput::Select(uncarried)),
            Some(AwaitingThrowItem)
        );
        assert_eq!(count(), initial_count);
        assert_eq!(fuse_time(&dungeon, AFTER, Daemon::Swander), after_time);

        assert_eq!(
            turns.submit_throw_item(ThrowItemInput::Select(arrows)),
            Some(TurnComplete)
        );
        assert_eq!(count(), initial_count - 1);
        assert_eq!(fuse_time(&dungeon, AFTER, Daemon::Swander), after_time - 1);
        assert_eq!(dungeon.command_state.last_pick.get(), Some(arrows));

        assert_eq!(turns.advance(), AwaitingCommand);
        assert_eq!(turns.submit(Command::Again), Some(TurnComplete));
        assert_eq!(count(), initial_count - 2);
        assert_eq!(fuse_time(&dungeon, AFTER, Daemon::Swander), after_time - 2);
    }

    #[test]
    fn cancelling_either_throw_prompt_restores_history_without_spending_the_action() {
        let dungeon = prepared(111);
        let ui = UiState::new();
        let mut turns = TurnLoop::new(&dungeon, &ui, &|| false);
        play(&mut turns, Command::Rest);
        let pack = dungeon.player.pack();
        let after_time = fuse_time(&dungeon, AFTER, Daemon::Swander);

        assert_eq!(turns.advance(), AwaitingCommand);
        assert_eq!(turns.submit(Command::Throw), Some(AwaitingThrowDirection));
        assert_eq!(
            turns.submit_throw_direction(ThrowDirectionInput::Cancel),
            Some(ActionComplete)
        );
        assert_eq!(dungeon.command_state.last_comm.get(), Command::Rest);

        assert_eq!(turns.advance(), AwaitingCommand);
        assert_eq!(turns.submit(Command::Throw), Some(AwaitingThrowDirection));
        assert_eq!(
            turns.submit_throw_direction(ThrowDirectionInput::Choose(Direction::East)),
            Some(AwaitingThrowItem)
        );
        assert_eq!(
            turns.submit_throw_item(ThrowItemInput::Cancel),
            Some(ActionComplete)
        );
        assert_eq!(dungeon.command_state.last_comm.get(), Command::Rest);
        assert_eq!(dungeon.command_state.last_dir.get(), Direction::None);
        assert_eq!(dungeon.player.pack(), pack);
        assert_eq!(fuse_time(&dungeon, AFTER, Daemon::Swander), after_time);
        play(&mut turns, Command::Rest);
    }

    #[test]
    fn throw_applies_confusion_before_waiting_for_an_item() {
        let dungeon = prepared(111);
        let control = prepared(111);
        let ui = UiState::new();
        let mut turns = TurnLoop::new(&dungeon, &ui, &|| false);
        assert_eq!(turns.advance(), AwaitingCommand);
        assert_eq!(turns.submit(Command::Throw), Some(AwaitingThrowDirection));
        // Seed after the before-turn effects so the only subsequent RNG use
        // is direction adjustment on the supplied dungeon.
        for game in [&dungeon, &control] {
            game.player.add_flag(MonsterFlags::HUH);
            game.random.lock().unwrap().set_seed(12345);
        }
        let expected = choose_direction(&control, Direction::East);
        assert_eq!(
            turns.submit_throw_direction(ThrowDirectionInput::Choose(Direction::East)),
            Some(AwaitingThrowItem)
        );
        assert!(matches!(turns.phase, TurnPhase::ThrowItem { choice, .. } if choice == expected));
        assert_eq!(dungeon.command_state.last_dir.get(), Direction::East);
        assert_eq!(
            turns.submit_throw_item(ThrowItemInput::List),
            Some(ShowThrowInventory)
        );
        assert_eq!(turns.advance(), AwaitingThrowItem);
        assert_eq!(
            turns.submit_throw_item(ThrowItemInput::Cancel),
            Some(ActionComplete)
        );
        assert_eq!(
            dungeon.random.lock().unwrap().rnd(1000),
            control.random.lock().unwrap().rnd(1000)
        );
    }

    #[test]
    fn save_waits_for_application_and_failure_preserves_the_turn() {
        let dungeon = prepared(12345);
        dungeon.set_file_name("current.save".to_owned());
        let ui = UiState::new();
        dungeon.scheduler.fuse(Daemon::Nohaste, 0, 3, AFTER);
        let mut turns = TurnLoop::new(&dungeon, &ui, &|| false);

        assert_eq!(turns.advance(), AwaitingCommand);
        assert_eq!(turns.submit(Command::Save), Some(AwaitingApplication(ApplicationRequest::Save)));
        assert_eq!(turns.advance(), AwaitingApplication(ApplicationRequest::Save));
        assert!(turns.submit(Command::Rest).is_none());
        assert!(turns.resume_application(ApplicationResult::ShellReturned).is_none());
        assert_eq!(turns.save_snapshot().unwrap().file_name, "current.save");
        assert_eq!(turns.resume_application(ApplicationResult::SaveFailed), Some(ActionComplete));
        assert_eq!(dungeon.file_name(), "current.save");
        assert_eq!(fuse_time(&dungeon, AFTER, Daemon::Nohaste), 3);
        assert_eq!(turns.advance(), AwaitingCommand);
        assert_eq!(turns.submit(Command::Rest), Some(TurnComplete));
        assert_eq!(fuse_time(&dungeon, AFTER, Daemon::Nohaste), 2);

        assert_eq!(turns.advance(), AwaitingCommand);
        assert_eq!(turns.submit(Command::Save), Some(AwaitingApplication(ApplicationRequest::Save)));
        let result = ApplicationResult::SaveCompleted { filename: "new.save".to_owned() };
        assert_eq!(turns.resume_application(result), Some(Finished));
        assert_eq!(dungeon.file_name(), "new.save");
        assert_eq!(fuse_time(&dungeon, AFTER, Daemon::Nohaste), 2);
    }

    #[test]
    fn starvation_finishes_only_the_affected_run() {
        let dungeon = prepared(52);
        let other = prepared(53);
        let ui = UiState::new();
        dungeon.player.purse.store(100, Ordering::Relaxed);
        dungeon.player.food_left.store(-1000, Ordering::Relaxed);
        let mut turns = TurnLoop::new(&dungeon, &ui, &|| false);

        let first = turns.advance();
        let end = if first == AwaitingCommand {
            turns.submit(Command::Rest).unwrap()
        } else {
            first
        };
        assert_eq!(end, RunEnded(RunEnd::Death(b's')));
        assert_eq!(turns.advance(), Finished);
        assert_eq!(dungeon.player.purse.load(Ordering::Relaxed), 90);
        assert!(other.playing());
        assert!(other.take_run_end().is_none());
    }

    #[test]
    fn ascending_with_the_amulet_yields_victory_to_the_application() {
        let dungeon = prepared(51);
        let ui = UiState::new();
        let hero = dungeon.player.pos();
        dungeon.set_current_depth(1);
        dungeon.set_amulet(true);
        dungeon.with_level_mut(|level| level.map.set(hero, Tile::Stairs));
        let mut turns = TurnLoop::new(&dungeon, &ui, &|| false);
        assert_eq!(turns.advance(), AwaitingCommand);
        assert_eq!(turns.submit(Command::Ascend), Some(RunEnded(RunEnd::Victory)));
        assert_eq!(turns.advance(), Finished);
    }

    #[test]
    fn exit_while_waiting_does_not_execute_the_pending_command() {
        let dungeon = prepared(111);
        let ui = UiState::new();
        let exiting = Cell::new(false);
        let exit_requested = || exiting.get();
        let mut turns = TurnLoop::new(&dungeon, &ui, &exit_requested);
        assert_eq!(turns.advance(), AwaitingCommand);
        assert_eq!(turns.submit(Command::Digit(2)), Some(AwaitingRepeatCount));
        exiting.set(true);
        assert_eq!(turns.submit(Command::Move(Direction::East)), Some(Finished));
        assert_eq!(dungeon.player.pos(), IVec2::new(10, 10));
        assert_eq!(turns.advance(), Finished);

        dungeon.set_playing(false);
        let mut inactive = TurnLoop::new(&dungeon, &ui, &|| false);
        assert_eq!(inactive.advance(), Finished);
    }

    #[test]
    fn cooldown_recovery_preserves_callback_updates() {
        let counter = AtomicI32::new(1);
        assert!(consume_cooldown(&counter, || {
            assert_eq!(counter.load(Ordering::Relaxed), 0);
            counter.store(4, Ordering::Relaxed);
        }));
        assert_eq!(counter.load(Ordering::Relaxed), 4);
        counter.store(-1, Ordering::Relaxed);
        assert!(consume_cooldown(&counter, || panic!(
            "negative cooldown recovered"
        )));
        assert_eq!(counter.load(Ordering::Relaxed), -2);
    }

    #[test]
    fn cooldown_subtraction_retains_profile_overflow_behavior() {
        let counter = AtomicI32::new(i32::MIN);
        let result =
            std::panic::catch_unwind(|| consume_cooldown(&counter, || panic!("must not recover")));
        if cfg!(debug_assertions) {
            assert!(result.is_err());
            assert_eq!(counter.load(Ordering::Relaxed), i32::MIN);
        } else {
            assert!(result.unwrap());
            assert_eq!(counter.load(Ordering::Relaxed), i32::MAX);
        }
    }
}
