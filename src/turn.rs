//! Resumable turn scheduling. Commands that open their own prompts still
//! delegate to the existing dispatcher.

use std::sync::atomic::{AtomicI32, Ordering};

use crate::command::Command;
use crate::command_dispatch::execute_command;
use crate::daemon::{run_daemons_in, run_fuses_in};
use crate::dungeon::Dungeon;
use crate::entity::player::MonsterFlags;
use crate::game::globals::terse;
use crate::item::pack::pick_up;
use crate::ui::{output, terminal::UiState};

const BEFORE: i32 = 1;
const AFTER: i32 = 2;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[must_use]
pub(crate) enum TurnProgress {
    AwaitingCommand,
    AwaitingRepeatCount,
    /// A command or cooldown was processed. This turn still has actions left.
    ActionComplete,
    /// The after-turn effects have run. The next advance starts a new turn.
    TurnComplete,
    Finished,
}

#[derive(Clone, Copy)]
enum TurnPhase {
    Begin,
    PrepareAction { remaining: u8 },
    Waiting { remaining: u8, count: Option<i32> },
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
        let pickup = execute_command(self.dungeon, self.ui, command);
        self.complete_action(remaining, pickup)
    }

    fn prepare_action(&self) {
        let dungeon = self.dungeon;
        let ui = self.ui;
        let state = &dungeon.command_state;
        state.again.store(0, Ordering::Relaxed);
        // A level transition may retry this action before after-turn effects run.
        crate::daemon::render_current_level_in(dungeon, ui, &mut dungeon.random.lock().unwrap());
        let look = |wakeup| {
            crate::draw::look_in(
                dungeon,
                ui,
                wakeup,
                &mut dungeon.random.lock().unwrap(),
                dungeon.see_floor_atomic(),
                dungeon.jump_atomic(),
                &state.firstmove,
                &state.door_stop,
                &state.runch,
                &dungeon.lamp_history,
            );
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
        crate::daemon::render_current_level_in(dungeon, ui, &mut dungeon.random.lock().unwrap());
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
        TurnProgress::Finished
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
