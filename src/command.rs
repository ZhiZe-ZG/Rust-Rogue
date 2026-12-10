//! Player command vocabulary and repeat rules.
//!
//! Ported from `src/c/command.c` to Rust.
//!
//! Rogue: Exploring the Dungeons of Doom
//! Copyright (C) 1980-1983, 1985, 1999 Michael Toy, Ken Arnold and Glenn Wichman
//! All rights reserved.
//!
//! See the file LICENSE.TXT for full copyright and licensing information.

use crate::direction::Direction;

/// A command key interpreted by the main dispatcher.
#[derive(Clone, Copy, Debug, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum Command {
    Digit(u8),
    Pickup,
    Shell,
    Move(Direction),
    Run(Direction),
    RunPrefix(Direction),
    Fire,
    FireKamikaze,
    Throw,
    Again,
    Quaff,
    Quit,
    Inventory,
    InventorySelect,
    Drop,
    ReadScroll,
    Eat,
    Wield,
    Wear,
    TakeOff,
    RingOn,
    RingOff,
    Options,
    Call,
    Descend,
    Ascend,
    Help,
    Identify,
    Search,
    Zap,
    Discover,
    MessageHistory,
    Refresh,
    Version,
    Save,
    Rest,
    FindTrap,
    WizardToggle,
    Escape,
    MoveOn,
    CurrentWeapon,
    CurrentArmor,
    CurrentRings,
    Status,
    WizardPosition,
    WizardCreate,
    WizardInpack,
    WizardInventory,
    WizardIdentify,
    WizardDown,
    WizardUp,
    WizardMap,
    WizardTeleport,
    WizardFood,
    WizardAddPassage,
    WizardToggleSee,
    WizardCharge,
    WizardGear,
    WizardList,
    Space,
    UnknownKey,
}

impl Command {
    /// Capture a decimal repeat-count prefix and return its terminating command.
    pub(crate) fn capture_count_prefix(
        first_digit: u8,
        mut next_command: impl FnMut() -> Self,
    ) -> (Self, i32) {
        let mut count = 0;
        let mut digit = first_digit;
        let command = loop {
            count = (count * 10 + digit as i32).min(255);
            match next_command() {
                Self::Digit(next_digit) => digit = next_digit,
                command => break command,
            }
        };
        (command, count)
    }

    pub(crate) fn illegal_command_name(self) -> String {
        format!("{self:?}")
    }

    pub const fn is_repeatable(self) -> bool {
        matches!(
            self,
            Self::RunPrefix(_)
                | Self::Move(_)
                | Self::Run(_)
                | Self::MoveOn
                | Self::Quaff
                | Self::ReadScroll
                | Self::Search
                | Self::Throw
                | Self::Zap
                | Self::Rest
                | Self::Again
                | Self::InventorySelect
                | Self::WizardCreate
                | Self::WizardDown
                | Self::WizardUp
        )
    }
}

#[cfg(test)]
mod command_type_tests {
    use super::Command;
    use crate::direction::Direction;
    use glam::IVec2;

    #[test]
    fn illegal_command_label_uses_command_name() {
        assert_eq!(Command::WizardMap.illegal_command_name(), "WizardMap");
        assert_eq!(Command::UnknownKey.illegal_command_name(), "UnknownKey");
    }

    #[test]
    fn count_prefix_preserves_terminating_command() {
        let mut commands = [Command::Digit(7), Command::Move(Direction::East)].into_iter();
        let (command, count) = Command::capture_count_prefix(2, || commands.next().unwrap());

        assert_eq!(command, Command::Move(Direction::East));
        assert_eq!(count, 27);
    }

    #[test]
    fn count_prefix_saturates_at_255() {
        let mut commands = [Command::Digit(9), Command::Digit(9), Command::Search].into_iter();
        let (command, count) = Command::capture_count_prefix(9, || commands.next().unwrap());

        assert_eq!(command, Command::Search);
        assert_eq!(count, 255);
    }

    #[test]
    fn count_prefix_can_terminate_with_unknown_key() {
        let (command, count) = Command::capture_count_prefix(0, || Command::UnknownKey);

        assert_eq!(command, Command::UnknownKey);
        assert_eq!(count, 0);
    }

    #[test]
    fn direction_has_expected_movement_deltas() {
        let cases = [
            (Direction::West, IVec2::new(-1, 0)),
            (Direction::South, IVec2::new(0, 1)),
            (Direction::North, IVec2::new(0, -1)),
            (Direction::East, IVec2::new(1, 0)),
            (Direction::NorthWest, IVec2::new(-1, -1)),
            (Direction::NorthEast, IVec2::new(1, -1)),
            (Direction::SouthWest, IVec2::new(-1, 1)),
            (Direction::SouthEast, IVec2::new(1, 1)),
        ];

        for (direction, delta) in cases {
            assert_eq!(direction.delta(), delta);
        }
    }

    #[test]
    fn repeatability_matches_supported_legacy_prefix_commands() {
        for command in [
            Command::RunPrefix(Direction::West),
            Command::RunPrefix(Direction::SouthEast),
            Command::Move(Direction::NorthWest),
            Command::Run(Direction::East),
            Command::MoveOn,
            Command::Quaff,
            Command::ReadScroll,
            Command::Search,
            Command::Throw,
            Command::Zap,
            Command::Rest,
            Command::Again,
            Command::InventorySelect,
            Command::WizardCreate,
            Command::WizardDown,
            Command::WizardUp,
        ] {
            assert!(command.is_repeatable(), "{command:?}");
        }
        for command in [
            Command::Quit,
            Command::Inventory,
            Command::Drop,
            Command::FireKamikaze,
            Command::Shell,
            Command::WizardGear,
        ] {
            assert!(!command.is_repeatable(), "{command:?}");
        }
    }
}
