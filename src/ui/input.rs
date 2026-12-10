//! Keyboard input policy for the terminal UI.
//!
//! Crossterm decodes terminal escape sequences into [`KeyCode`] values. This
//! module keeps the small legacy integer adapter used by prompts and helpers,
//! while the command loop receives typed [`Command`] values.

use crossterm::event::{KeyCode, KeyEvent, KeyModifiers};

use crate::command::Command;
use crate::direction::Direction;
use crate::ui::terminal;

const ESCAPE: i32 = 27;
const ERR: i32 = -1;
const CTRL_C: i32 = 3;

const KEY_DOWN: i32 = 0o402;
const KEY_UP: i32 = 0o403;
const KEY_LEFT: i32 = 0o404;
const KEY_RIGHT: i32 = 0o405;
const KEY_HOME: i32 = 0o406;
const KEY_BACKSPACE: i32 = 0o407;
const KEY_NPAGE: i32 = 0o522;
const KEY_PPAGE: i32 = 0o523;
const KEY_END: i32 = 0o550;
pub(crate) const ERASE_KEY: u8 = 0x7f;
pub(crate) const KILL_KEY: u8 = 0x15;

fn curses_key_code(event: &KeyEvent) -> i32 {
    match event.code {
        KeyCode::Char(c) => {
            if event.modifiers.contains(KeyModifiers::CONTROL) {
                (c.to_ascii_lowercase() as u8 & 0x1f) as i32
            } else {
                c as u8 as i32
            }
        }
        KeyCode::Enter => b'\n' as i32,
        KeyCode::Esc => ESCAPE,
        KeyCode::Tab => b'\t' as i32,
        KeyCode::Backspace => KEY_BACKSPACE,
        KeyCode::Left => KEY_LEFT,
        KeyCode::Right => KEY_RIGHT,
        KeyCode::Up => KEY_UP,
        KeyCode::Down => KEY_DOWN,
        KeyCode::Home => KEY_HOME,
        KeyCode::End => KEY_END,
        KeyCode::PageUp => KEY_PPAGE,
        KeyCode::PageDown => KEY_NPAGE,
        _ => ERR,
    }
}

fn map_cooked_key(key: i32) -> i32 {
    match key {
        KEY_LEFT => b'h' as i32,
        KEY_DOWN => b'j' as i32,
        KEY_UP => b'k' as i32,
        KEY_RIGHT => b'l' as i32,
        KEY_HOME => b'y' as i32,
        KEY_PPAGE => b'u' as i32,
        KEY_END => b'b' as i32,
        KEY_NPAGE => b'n' as i32,
        _ => key & 0x7f,
    }
}

/// Read one command character for legacy prompt and helper call sites.
pub fn readchar() -> i32 {
    crate::ui::output::render_pending();
    let key = terminal::UI
        .get_key_event()
        .map_or(ERR, |event| curses_key_code(&event));
    if key == CTRL_C {
        crate::startup::quit(false);
        return ESCAPE;
    }
    if key == ERR {
        return ESCAPE;
    }
    map_cooked_key(key)
}

/// Wait until the requested character is entered.
///
/// Newline accepts either LF or CR to accommodate terminal conventions.
pub fn wait_for(ch: char) {
    if ch == '\n' {
        while !crate::startup::exit_requested() {
            let input = readchar();
            if input == '\n' as i32 || input == '\r' as i32 {
                break;
            }
        }
    } else {
        while !crate::startup::exit_requested() && readchar() != ch as i32 {}
    }
}

/// Read a player command from the terminal.
pub(crate) fn read_command() -> Command {
    decode_key_event(read_key_event())
}

pub(crate) fn read_throw_direction() -> crate::turn::ThrowDirectionInput {
    use crate::turn::ThrowDirectionInput;
    match read_command() {
        Command::Move(direction) | Command::Run(direction) | Command::RunPrefix(direction) => {
            ThrowDirectionInput::Choose(direction)
        }
        Command::Escape => ThrowDirectionInput::Cancel,
        _ => ThrowDirectionInput::Invalid,
    }
}

pub(crate) fn read_throw_item(dungeon: &crate::dungeon::Dungeon) -> crate::turn::ThrowItemInput {
    use crate::turn::ThrowItemInput;
    crate::ui::output::msg_str("which object do you want to throw? (* for list): ");
    match readchar() {
        ESCAPE => ThrowItemInput::Cancel,
        ch if ch == b'*' as i32 => ThrowItemInput::List,
        ch => {
            let letter = ch as u8;
            crate::item::pack::pack_item_at(dungeon, letter)
                .map_or(ThrowItemInput::Invalid(letter), ThrowItemInput::Select)
        }
    }
}

pub(crate) fn show_throw_inventory(dungeon: &crate::dungeon::Dungeon) {
    use crate::item::item_type::{ItemFilter, ItemType};
    let arm_names = dungeon.arm_info.read().unwrap().clone();
    let pot_names = dungeon.pot_info.read().unwrap().clone();
    let ring_names = dungeon.ring_info.read().unwrap().clone();
    let scr_names = dungeon.scr_info.read().unwrap().clone();
    let weap_names = dungeon.weap_info.read().unwrap().clone();
    let ws_names = dungeon.ws_info.read().unwrap().clone();
    crate::item::pack::inventory(
        &dungeon.player.pack(), ItemFilter::Category(ItemType::WEAPON), dungeon,
        &terminal::UI.msg_esc, crate::game::globals::terse, true, &arm_names, &pot_names,
        &ring_names, &scr_names, &weap_names, &ws_names,
    );
}

fn read_key_event() -> KeyEvent {
    crate::ui::output::render_pending();
    let Some(event) = terminal::UI.get_key_event() else {
        return KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE);
    };

    if matches!(event.code, KeyCode::Char('c' | 'C'))
        && event.modifiers.contains(KeyModifiers::CONTROL)
    {
        crate::startup::quit(false);
        return KeyEvent::new(KeyCode::Esc, KeyModifiers::NONE);
    }

    event
}

/// Map a terminal key and its modifiers to a player command.
pub fn decode_key_event(event: KeyEvent) -> Command {
    match event.code {
        KeyCode::Char(character) => {
            if event.modifiers.contains(KeyModifiers::CONTROL) {
                return match character.to_ascii_lowercase() {
                    'a' => Command::WizardUp,
                    'b' => Command::RunPrefix(Direction::SouthWest),
                    'c' => Command::UnknownKey,
                    'd' => Command::WizardDown,
                    'e' => Command::WizardFood,
                    'f' => Command::WizardMap,
                    'g' => Command::WizardInventory,
                    'h' => Command::RunPrefix(Direction::West),
                    'i' => Command::WizardGear,
                    'j' => Command::RunPrefix(Direction::South),
                    'k' => Command::RunPrefix(Direction::North),
                    'l' => Command::RunPrefix(Direction::East),
                    'n' => Command::RunPrefix(Direction::SouthEast),
                    'p' => Command::MessageHistory,
                    'r' => Command::Refresh,
                    't' => Command::WizardTeleport,
                    'u' => Command::RunPrefix(Direction::NorthEast),
                    'w' => Command::WizardIdentify,
                    'x' => Command::WizardToggleSee,
                    'y' => Command::RunPrefix(Direction::NorthWest),
                    '~' => Command::WizardCharge,
                    _ => Command::UnknownKey,
                };
            }
            if event
                .modifiers
                .intersects(KeyModifiers::ALT | KeyModifiers::SUPER)
            {
                return Command::UnknownKey;
            }
            let shifted =
                event.modifiers.contains(KeyModifiers::SHIFT) || character.is_ascii_uppercase();
            match character.to_ascii_lowercase() {
                '0'..='9' => Command::Digit(character as u8 - b'0'),
                ',' => Command::Pickup,
                '!' => Command::Shell,
                'h' => movement(Direction::West, shifted),
                'j' => movement(Direction::South, shifted),
                'k' => movement(Direction::North, shifted),
                'l' => movement(Direction::East, shifted),
                'y' => movement(Direction::NorthWest, shifted),
                'u' => movement(Direction::NorthEast, shifted),
                'b' => movement(Direction::SouthWest, shifted),
                'n' => movement(Direction::SouthEast, shifted),
                'f' => {
                    if shifted {
                        Command::FireKamikaze
                    } else {
                        Command::Fire
                    }
                }
                't' => {
                    if shifted {
                        Command::TakeOff
                    } else {
                        Command::Throw
                    }
                }
                'a' => Command::Again,
                'q' => {
                    if shifted {
                        Command::Quit
                    } else {
                        Command::Quaff
                    }
                }
                'i' => {
                    if shifted {
                        Command::InventorySelect
                    } else {
                        Command::Inventory
                    }
                }
                'd' => {
                    if shifted {
                        Command::Discover
                    } else {
                        Command::Drop
                    }
                }
                'r' => {
                    if shifted {
                        Command::RingOff
                    } else {
                        Command::ReadScroll
                    }
                }
                'e' => Command::Eat,
                'w' => {
                    if shifted {
                        Command::Wear
                    } else {
                        Command::Wield
                    }
                }
                'p' => {
                    if shifted {
                        Command::RingOn
                    } else {
                        Command::UnknownKey
                    }
                }
                'o' => Command::Options,
                'c' => {
                    if shifted {
                        Command::WizardCreate
                    } else {
                        Command::Call
                    }
                }
                '>' => Command::Descend,
                '<' => Command::Ascend,
                '?' => Command::Help,
                '/' => Command::Identify,
                's' => {
                    if shifted {
                        Command::Save
                    } else {
                        Command::Search
                    }
                }
                'z' => Command::Zap,
                'v' => Command::Version,
                '.' => Command::Rest,
                ' ' => Command::Space,
                '^' => Command::FindTrap,
                '+' => Command::WizardToggle,
                'm' => Command::MoveOn,
                ')' => Command::CurrentWeapon,
                ']' => Command::CurrentArmor,
                '=' => Command::CurrentRings,
                '@' => Command::Status,
                '|' => Command::WizardPosition,
                '$' => Command::WizardInpack,
                '*' => Command::WizardList,
                _ if character.is_ascii() => Command::UnknownKey,
                _ => Command::UnknownKey,
            }
        }
        KeyCode::Left => navigation_command(Direction::West, event.modifiers),
        KeyCode::Down => navigation_command(Direction::South, event.modifiers),
        KeyCode::Up => navigation_command(Direction::North, event.modifiers),
        KeyCode::Right => navigation_command(Direction::East, event.modifiers),
        KeyCode::Home => navigation_command(Direction::NorthWest, event.modifiers),
        KeyCode::PageUp => navigation_command(Direction::NorthEast, event.modifiers),
        KeyCode::End => navigation_command(Direction::SouthWest, event.modifiers),
        KeyCode::PageDown => navigation_command(Direction::SouthEast, event.modifiers),
        KeyCode::Esc => Command::Escape,
        KeyCode::Tab => Command::WizardGear,
        _ => Command::UnknownKey,
    }
}

const fn movement(direction: Direction, run: bool) -> Command {
    if run {
        Command::Run(direction)
    } else {
        Command::Move(direction)
    }
}

fn navigation_command(direction: Direction, modifiers: KeyModifiers) -> Command {
    if modifiers.intersects(KeyModifiers::SHIFT | KeyModifiers::CONTROL) {
        Command::RunPrefix(direction)
    } else {
        Command::Move(direction)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn key_events_map_to_commands_with_modifiers() {
        let event = |code, modifiers| KeyEvent::new(code, modifiers);

        assert_eq!(
            decode_key_event(event(KeyCode::Char('h'), KeyModifiers::NONE)),
            Command::Move(Direction::West)
        );
        assert_eq!(
            decode_key_event(event(KeyCode::Char('H'), KeyModifiers::SHIFT)),
            Command::Run(Direction::West)
        );
        assert_eq!(
            decode_key_event(event(KeyCode::Char('j'), KeyModifiers::CONTROL)),
            Command::RunPrefix(Direction::South)
        );
        assert_eq!(
            decode_key_event(event(KeyCode::Char('q'), KeyModifiers::SHIFT)),
            Command::Quit
        );
        assert_eq!(
            decode_key_event(event(KeyCode::Left, KeyModifiers::NONE)),
            Command::Move(Direction::West)
        );
        assert_eq!(
            decode_key_event(event(KeyCode::Left, KeyModifiers::SHIFT)),
            Command::RunPrefix(Direction::West)
        );
        assert_eq!(
            decode_key_event(event(KeyCode::F(1), KeyModifiers::NONE)),
            Command::UnknownKey
        );
    }
}
