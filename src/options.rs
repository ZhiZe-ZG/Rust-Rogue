//! Runtime option handling and the option screen.
//!
//! Ported from `src/c/options.c` to Rust.

use crate::draw::{erase_lamp, look};
use crate::command_dispatch::CommandValue;
use crate::direction::Direction;
use crate::ui::input::{readchar, wait_for, ERASE_KEY, KILL_KEY};
use crate::ui::output;
use glam::IVec2;
use std::sync::atomic::{AtomicI32, AtomicU8, Ordering};
use std::sync::RwLock;
use crate::dungeon::LampHistory;

const ESCAPE: i32 = 27;
const NORM: i32 = 0;
const QUIT: i32 = 1;
const MINUS: i32 = 2;
const MAXSTR: usize = 1024;
const MAXINP: usize = 50;
const INV_OVER: i32 = 0;
const INV_SLOW: i32 = 1;
const INV_CLEAR: i32 = 2;
/// Number of `inv_t_name` entries (the inventory display styles).
const INV_T_NAME_LEN: usize = 3;

/// Identifies which owned string an option edits.
#[derive(Clone, Copy, PartialEq, Eq)]
enum StrTarget {
    None,
    Name,
    Fruit,
    File,
}

impl StrTarget {
    fn storage<'a>(self, name: &'a RwLock<String>, fruit: &'a RwLock<String>, file: &'a RwLock<String>) -> Option<&'a RwLock<String>> {
        match self {
            Self::None => None,
            Self::Name => Some(name),
            Self::Fruit => Some(fruit),
            Self::File => Some(file),
        }
    }
}

/// Selects one of the independently supplied owned boolean options.
#[derive(Clone, Copy)]
enum BoolFlag {
    FightFlush,
    Jump,
    SeeFloor,
    Passgo,
    Tombstone,
}

impl BoolFlag {
    /// Select an individual dependency; never consult the singleton here.
    #[inline]
    fn atomic<'a>(self, fight_flush: &'a AtomicU8, jump: &'a AtomicU8, see_floor: &'a AtomicU8, passgo: &'a AtomicU8, tombstone: &'a AtomicU8) -> &'a AtomicU8 {
        match self {
            BoolFlag::FightFlush => fight_flush,
            BoolFlag::Jump => jump,
            BoolFlag::SeeFloor => see_floor,
            BoolFlag::Passgo => passgo,
            BoolFlag::Tombstone => tombstone,
        }
    }

    /// Load at the consumption boundary, including after input callbacks.
    #[inline]
    fn get(flag: &AtomicU8) -> bool {
        flag.load(Ordering::Relaxed) != 0
    }

    fn set(flag: &AtomicU8, on: bool) {
        flag.store(on as u8, Ordering::Relaxed);
    }
}

/// Which owned setting an option edits, replacing type-erased raw pointers.
/// Boolean variants select independently supplied atomics.
#[derive(Clone, Copy)]
enum OptTarget {
    /// No numeric setting (string options edit via [`StrTarget`]).
    None,
    /// A boolean flag.
    Bool(BoolFlag),
    /// The inventory display style (`inv_type`).
    InvType,
}

impl OptTarget {
    /// The backing boolean flag, or `None` when this target is not boolean.
    #[inline]
    fn bool_flag(self) -> Option<BoolFlag> {
        match self {
            OptTarget::Bool(flag) => Some(flag),
            _ => None,
        }
    }
}

/// One configurable option: its prompt, the setting it edits, and the
/// callbacks that render and read it on the option screen.
pub struct OPTION {
    o_name: &'static str,
    o_prompt: &'static str,
    o_target: OptTarget,
    o_str: StrTarget,
    o_putfunc: unsafe fn(&OPTION, &AtomicI32, &AtomicU8, &AtomicU8, &AtomicU8, &LampHistory, Option<&RwLock<String>>),
    o_getfunc: unsafe fn(&OPTION, &AtomicI32, &AtomicU8, &AtomicU8, &AtomicU8, &AtomicU8, &CommandValue<Direction>, &LampHistory, Option<&RwLock<String>>) -> i32,
}


unsafe fn hero_pos() -> IVec2 {
    crate::dungeon::DUNGEON.player.pos()
}

unsafe fn proom_ptr() -> Option<usize> {
    crate::dungeon::DUNGEON.player.room()
}

unsafe fn option_list() -> [OPTION; 9] {
    [
        OPTION {
            o_name: "flush",
            o_prompt: "Flush typeahead during battle",
            o_target: OptTarget::Bool(BoolFlag::FightFlush),
            o_str: StrTarget::None,
            o_putfunc: put_bool,
            o_getfunc: get_bool,
        },
        OPTION {
            o_name: "jump",
            o_prompt: "Show position only at end of run",
            o_target: OptTarget::Bool(BoolFlag::Jump),
            o_str: StrTarget::None,
            o_putfunc: put_bool,
            o_getfunc: get_bool,
        },
        OPTION {
            o_name: "seefloor",
            o_prompt: "Show the lamp-illuminated floor",
            o_target: OptTarget::Bool(BoolFlag::SeeFloor),
            o_str: StrTarget::None,
            o_putfunc: put_bool,
            o_getfunc: get_sf,
        },
        OPTION {
            o_name: "passgo",
            o_prompt: "Follow turnings in passageways",
            o_target: OptTarget::Bool(BoolFlag::Passgo),
            o_str: StrTarget::None,
            o_putfunc: put_bool,
            o_getfunc: get_bool,
        },
        OPTION {
            o_name: "tombstone",
            o_prompt: "Print out tombstone when killed",
            o_target: OptTarget::Bool(BoolFlag::Tombstone),
            o_str: StrTarget::None,
            o_putfunc: put_bool,
            o_getfunc: get_bool,
        },
        OPTION {
            o_name: "inven",
            o_prompt: "Inventory style",
            o_target: OptTarget::InvType,
            o_str: StrTarget::None,
            o_putfunc: put_inv_t,
            o_getfunc: get_inv_t,
        },
        OPTION {
            o_name: "name",
            o_prompt: "Name",
            o_target: OptTarget::None,
            o_str: StrTarget::Name,
            o_putfunc: put_str,
            o_getfunc: get_str,
        },
        OPTION {
            o_name: "fruit",
            o_prompt: "Fruit",
            o_target: OptTarget::None,
            o_str: StrTarget::Fruit,
            o_putfunc: put_str,
            o_getfunc: get_str,
        },
        OPTION {
            o_name: "file",
            o_prompt: "Save file",
            o_target: OptTarget::None,
            o_str: StrTarget::File,
            o_putfunc: put_str,
            o_getfunc: get_str,
        },
    ]
}

unsafe fn paint(s: &str) {
    crate::ui::terminal::UI.write_text(s);
}

fn str_target_value(target: StrTarget, storage: Option<&RwLock<String>>) -> String {
    let Some(storage) = storage else { return String::new(); };
    if target == StrTarget::Fruit {
        let mut value = storage.write().unwrap_or_else(|p| p.into_inner());
        if value.is_empty() { *value = "slime-mold".to_owned(); }
        value.clone()
    } else {
        storage.read().unwrap_or_else(|p| p.into_inner()).clone()
    }
}

fn set_str_target(storage: Option<&RwLock<String>>, value: String) {
    if let Some(storage) = storage {
        *storage.write().unwrap_or_else(|p| p.into_inner()) = value;
    }
}

unsafe fn pr_optname_slot(op: &OPTION) {
    let out = format!("{} (\"{}\"): ", op.o_prompt, op.o_name);
    paint(&out);
}

pub unsafe fn option() {
    let state = &crate::dungeon::DUNGEON.command_state;
    option_with_run_control(&state.door_stop, &state.runch);
}

pub(crate) unsafe fn option_with_run_control(door_stop: &AtomicU8, runch: &CommandValue<Direction>) {
    let dungeon = &crate::dungeon::DUNGEON;
    let string_for = |item: &OPTION| item.o_str.storage(dungeon.whoami_storage(), dungeon.fruit_storage(), dungeon.file_name_storage());
    let flag_for = |item: &OPTION| item.o_target.bool_flag().unwrap_or(BoolFlag::Tombstone).atomic(
        dungeon.fight_flush_atomic(), dungeon.jump_atomic(), dungeon.see_floor_atomic(), dungeon.passgo_atomic(), dungeon.tombstone_atomic());
    let inventory_index = crate::dungeon::DUNGEON.inventory_display_index_atomic();
    let mut optlist = option_list();
    let mut retval: i32;

    crate::ui::terminal::UI.clear();
    for item in optlist.iter() {
        pr_optname_slot(item);
        (item.o_putfunc)(item, inventory_index, flag_for(item), dungeon.jump_atomic(), &dungeon.command_state.firstmove, &dungeon.lamp_history, string_for(item));
        crate::ui::terminal::UI.write_glyph('\n');
    }

    crate::ui::terminal::UI.move_cursor(IVec2::new(0, 0));
    for index in 0..optlist.len() {
        let item = &optlist[index];
        pr_optname_slot(item);
        retval = (item.o_getfunc)(item, inventory_index, flag_for(item), dungeon.jump_atomic(), &dungeon.command_state.firstmove, door_stop, runch, &dungeon.lamp_history, string_for(item));
        if retval == QUIT {
            break;
        }
        if retval == MINUS && index > 0 {
            crate::ui::terminal::UI.move_cursor(IVec2::new(0, (index as i32) - 1));
            let prev = index as isize - 2;
            if prev >= 0 {
                let _ = prev;
            }
        }
    }

    crate::ui::terminal::UI.move_cursor(IVec2::new(0, 23));
    paint("--Press space to continue--");
    output::refresh();
    wait_for(' ');
    dungeon.command_state.after.store(false as u8, Ordering::Relaxed);
}

unsafe fn put_bool(_op: &OPTION, _inventory_index: &AtomicI32, flag: &AtomicU8, _jump: &AtomicU8, _firstmove: &AtomicU8, _history: &LampHistory, _string: Option<&RwLock<String>>) {
    let on = BoolFlag::get(flag);
    crate::ui::terminal::UI.write_text(if on { "True" } else { "False" });
}

unsafe fn put_str(op: &OPTION, _inventory_index: &AtomicI32, _flag: &AtomicU8, _jump: &AtomicU8, _firstmove: &AtomicU8, _history: &LampHistory, string: Option<&RwLock<String>>) {
    let text = str_target_value(op.o_str, string);
    crate::ui::terminal::UI.write_text(&text);
}

unsafe fn put_inv_t(_op: &OPTION, inventory_index: &AtomicI32, _flag: &AtomicU8, _jump: &AtomicU8, _firstmove: &AtomicU8, _history: &LampHistory, _string: Option<&RwLock<String>>) {
    let idx = inventory_index.load(Ordering::Relaxed) as usize;
    if idx < INV_T_NAME_LEN {
        crate::ui::terminal::UI.write_text(&crate::game::globals::inv_t_name(idx));
    }
}

unsafe fn get_bool(op: &OPTION, _inventory_index: &AtomicI32, flag: &AtomicU8, _jump: &AtomicU8, _firstmove: &AtomicU8, _door_stop: &AtomicU8, _runch: &CommandValue<Direction>, _history: &LampHistory, _string: Option<&RwLock<String>>) -> i32 {
    let Some(_) = op.o_target.bool_flag() else {
        return NORM;
    };
    let mut bad = true;

    let origin = crate::ui::terminal::UI.cursor_pos();
    crate::ui::terminal::UI.write_text(if BoolFlag::get(flag) { "True" } else { "False" });
    while bad {
        crate::ui::terminal::UI.move_cursor(origin);
        output::refresh();
        match edit_bool(flag, readchar()) {
            Some(NORM) => bad = false,
            Some(status) => return status,
            None => {
                crate::ui::terminal::UI.move_cursor(IVec2::new(origin.x + 10, origin.y));
                crate::ui::terminal::UI.write_text("(T or F)");
            }
        }
    }
    crate::ui::terminal::UI.move_cursor(origin);
    crate::ui::terminal::UI.write_text(if BoolFlag::get(flag) { "True" } else { "False" });
    crate::ui::terminal::UI.write_glyph('\n');
    NORM
}

unsafe fn get_sf(op: &OPTION, inventory_index: &AtomicI32, flag: &AtomicU8, jump: &AtomicU8, firstmove: &AtomicU8, door_stop: &AtomicU8, runch: &CommandValue<Direction>, history: &LampHistory, string: Option<&RwLock<String>>) -> i32 {
    let Some(_) = op.o_target.bool_flag() else {
        return NORM;
    };
    edit_floor_visibility(flag,
        || get_bool(op, inventory_index, flag, jump, firstmove, door_stop, runch, history, string),
        |was_sf| erase_lamp(hero_pos(), proom_ptr(), was_sf),
        || look(false as u8, &mut crate::dungeon::DUNGEON.random.lock().unwrap(), flag, jump, firstmove, door_stop, runch, history))
}

/// Input callbacks run without any owner lock; visibility stays off while erasing.
fn edit_floor_visibility(flag: &AtomicU8, edit: impl FnOnce() -> i32,
    erase: impl FnOnce(bool), redraw: impl FnOnce()) -> i32 {
    let was_sf = BoolFlag::get(flag);
    let retval = edit();
    if retval == QUIT {
        return QUIT;
    }
    if was_sf != BoolFlag::get(flag) {
        if !BoolFlag::get(flag) {
            erase(was_sf);
        } else {
            redraw();
        }
    }
    // Preserve get_sf's existing navigation contract: only QUIT propagates;
    // MINUS is normalized here, unlike the ordinary boolean editor.
    NORM
}

/// Terminal-independent transition used by the boolean option editor.
fn edit_bool(flag: &AtomicU8, key: i32) -> Option<i32> {
    match key {
        ch if ch == 't' as i32 || ch == 'T' as i32 => BoolFlag::set(flag, true),
        ch if ch == 'f' as i32 || ch == 'F' as i32 => BoolFlag::set(flag, false),
        ch if ch == '\n' as i32 || ch == '\r' as i32 => return Some(NORM),
        ESCAPE => return Some(QUIT),
        ch if ch == '-' as i32 => return Some(MINUS),
        _ => return None,
    }
    Some(NORM)
}

/// Reads a line of text starting from `initial`. Returns the
/// edited text on success, or `None` if the user pressed ESCAPE.
pub unsafe fn read_line(initial: &str) -> Option<String> {
    let mut buf: Vec<u8> = initial.as_bytes().to_vec();

    let origin = crate::ui::terminal::UI.cursor_pos();
    output::refresh();
    let mut c: i32;
    loop {
        c = readchar();
        if c == '\n' as i32 || c == '\r' as i32 || c == ESCAPE {
            break;
        }
        if c == -1 {
            continue;
        }
        if c == ERASE_KEY as i32 {
            buf.pop();
            continue;
        }
        if c == KILL_KEY as i32 {
            buf.clear();
            crate::ui::terminal::UI.move_cursor(origin);
            continue;
        }
        let printable = c as u8;
        if buf.len() >= MAXINP || !(printable.is_ascii_graphic() || printable == b' ') {
            continue;
        }
        buf.push(printable);
        crate::ui::terminal::UI.write_text(&output::format_key(printable));
    }

    let text = String::from_utf8_lossy(&buf).into_owned();

    let out = format!("{}\n", text);
    crate::ui::terminal::UI.move_cursor(origin);
    paint(&out);
    output::refresh();
    crate::ui::terminal::UI.mpos.fetch_add(buf.len() as i32, Ordering::Relaxed);

    if c == ESCAPE {
        None
    } else {
        Some(text)
    }
}

/// Read a line of text and store it in the option's
/// target. Returns the legacy `get_str` status code.
pub unsafe fn get_str(op: &OPTION, _inventory_index: &AtomicI32, _flag: &AtomicU8, _jump: &AtomicU8, _firstmove: &AtomicU8, _door_stop: &AtomicU8, _runch: &CommandValue<Direction>, _history: &LampHistory, string: Option<&RwLock<String>>) -> i32 {
    edit_string(op.o_str, string, |initial| read_line(initial))
}

fn edit_string(target: StrTarget, string: Option<&RwLock<String>>, read: impl FnOnce(&str) -> Option<String>) -> i32 {
    let initial = str_target_value(target, string);
    match read(&initial) {
        None => QUIT,
        Some(text) => {
            set_str_target(string, text);
            NORM
        }
    }
}

unsafe fn get_inv_t(_op: &OPTION, inventory_index: &AtomicI32, _flag: &AtomicU8, _jump: &AtomicU8, _firstmove: &AtomicU8, _door_stop: &AtomicU8, _runch: &CommandValue<Direction>, _history: &LampHistory, _string: Option<&RwLock<String>>) -> i32 {
    let mut bad = true;

    let origin = crate::ui::terminal::UI.cursor_pos();
    let inv_type = inventory_index.load(Ordering::Relaxed);
    if inv_type >= 0 && inv_type < INV_T_NAME_LEN as i32 {
        crate::ui::terminal::UI.write_text(&crate::game::globals::inv_t_name(inv_type as usize));
    }
    while bad {
        crate::ui::terminal::UI.move_cursor(origin);
        output::refresh();
        match edit_inventory_index(inventory_index, readchar()) {
            Some(NORM) => bad = false,
            Some(status) => return status,
            None => {
                crate::ui::terminal::UI.move_cursor(IVec2::new(origin.x + 15, origin.y));
                crate::ui::terminal::UI.write_text("(O, S, or C)");
            }
        }
    }
    let inv_type = inventory_index.load(Ordering::Relaxed);
    if inv_type >= 0 && inv_type < INV_T_NAME_LEN as i32 {
        let name = crate::game::globals::inv_t_name(inv_type as usize);
        let out = format!("{}\n", name);
        crate::ui::terminal::UI.move_cursor(origin);
        paint(&out);
    }
    NORM
}

/// Pure option state transition, independent of the singleton and terminal.
fn edit_inventory_index(index: &AtomicI32, key: i32) -> Option<i32> {
    let value = match key {
        ch if ch == 'o' as i32 || ch == 'O' as i32 => INV_OVER,
        ch if ch == 's' as i32 || ch == 'S' as i32 => INV_SLOW,
        ch if ch == 'c' as i32 || ch == 'C' as i32 => INV_CLEAR,
        ch if ch == '\n' as i32 || ch == '\r' as i32 => return Some(NORM),
        ESCAPE => return Some(QUIT),
        ch if ch == '-' as i32 => return Some(MINUS),
        _ => return None,
    };
    index.store(value, Ordering::Relaxed);
    Some(NORM)
}

/// Parse a `ROGUEOPTS`-style string, applying each recognised option. The
/// string is processed as Rust `&str`; no C string calls are used.
pub unsafe fn parse_opts(s: &str) {
    let dungeon = &crate::dungeon::DUNGEON;
    parse_opts_with_inventory_index(s, dungeon.inventory_display_index_atomic(), dungeon.fight_flush_atomic(), dungeon.jump_atomic(), dungeon.see_floor_atomic(), dungeon.passgo_atomic(), dungeon.tombstone_atomic(), dungeon.home_storage(), dungeon.file_name_storage(), dungeon.whoami_storage(), dungeon.fruit_storage());
}

/// Parse options with the inventory setting supplied as an individual dependency.
unsafe fn parse_opts_with_inventory_index(s: &str, inventory_index: &AtomicI32, fight_flush: &AtomicU8, jump: &AtomicU8, see_floor: &AtomicU8, passgo: &AtomicU8, tombstone: &AtomicU8, home: &RwLock<String>, file: &RwLock<String>, name_storage: &RwLock<String>, fruit: &RwLock<String>) {
    let bytes = s.as_bytes();
    let mut i = 0usize;
    let option_list = option_list();

    while i < bytes.len() {
        // Skip to the next alphabetic character.
        while i < bytes.len() && !bytes[i].is_ascii_alphabetic() {
            i += 1;
        }
        if i >= bytes.len() {
            break;
        }
        let start = i;
        while i < bytes.len() && bytes[i].is_ascii_alphabetic() {
            i += 1;
        }
        let name = &s[start..i];

        let mut matched = false;
        for op in option_list.iter() {
            if op.o_name == name {
                if op.o_str == StrTarget::None && op.o_name != "inven" {
                    // Boolean option: set it true.
                    if let OptTarget::Bool(flag) = op.o_target {
                        BoolFlag::set(flag.atomic(fight_flush, jump, see_floor, passgo, tombstone), true);
                    }
                } else if op.o_name == "inven" {
                    // Inventory style: skip '=' then a single letter.
                    while i < bytes.len() && bytes[i] == b'=' {
                        i += 1;
                    }
                    if i < bytes.len() {
                        let mut letter = bytes[i];
                        i += 1;
                        if letter.is_ascii_lowercase() {
                            letter = letter.to_ascii_uppercase();
                        }
                        // Advance to the end of the value token.
                        while i < bytes.len() && bytes[i] != b',' {
                            i += 1;
                        }
                        let start_idx = i.saturating_sub(1);
                        let value = &s[start_idx..start_idx + 1];
                        for idx in 0..INV_T_NAME_LEN {
                            if value
                                == &crate::game::globals::inv_t_name(idx)
                                    [..1.min(crate::game::globals::inv_t_name(idx).len())]
                            {
                                inventory_index.store(idx as i32, Ordering::Relaxed);
                                break;
                            }
                        }
                        let _ = letter;
                    }
                } else {
                    // String option: skip '=' then copy until ','.
                    while i < bytes.len() && bytes[i] == b'=' {
                        i += 1;
                    }
                    let mut value_start = i;
                    // `~` expands to the home directory.
                    let mut prefix = String::new();
                    if i < bytes.len() && bytes[i] == b'~' {
                        prefix = home.read().unwrap_or_else(|p| p.into_inner()).clone();
                        value_start = i + 1;
                    }
                    let mut end = value_start;
                    while end < bytes.len() && bytes[end] != b',' {
                        end += 1;
                    }
                    let raw = &s[value_start..end];
                    let filtered: String = raw
                        .chars()
                        .filter(|ch| ch.is_ascii_graphic() || *ch == ' ')
                        .collect();
                    let new_value = format!("{}{}", prefix, filtered);
                    set_str_target(op.o_str.storage(name_storage, fruit, file), new_value);
                    i = end;
                }
                matched = true;
                break;
            }
        }

        if !matched {
            // Skip this unrecognised word's value.
            while i < bytes.len() && bytes[i] != b',' {
                i += 1;
            }
        }
        // Skip the trailing comma.
        if i < bytes.len() && bytes[i] == b',' {
            i += 1;
        }
    }
}

/// Filter `src` down to printable characters and spaces, capped at `MAXINP`.
pub fn filter_printable(src: &str) -> String {
    src.chars()
        .take(MAXINP)
        .filter(|ch| ch.is_ascii_graphic() || *ch == ' ')
        .collect()
}

#[cfg(test)]
mod tests {
    #[test]
    fn tilde_expansion_and_string_parsing_use_independent_dependencies() {
        use super::*;
        let dungeon = crate::dungeon::Dungeon::empty();
        let other = crate::dungeon::Dungeon::empty();
        dungeon.set_home("/test-home/".to_owned());
        unsafe {
            parse_opts_with_inventory_index("file=~chosen.save", dungeon.inventory_display_index_atomic(),
                dungeon.fight_flush_atomic(), dungeon.jump_atomic(), dungeon.see_floor_atomic(),
                dungeon.passgo_atomic(), dungeon.tombstone_atomic(), dungeon.home_storage(),
                dungeon.file_name_storage(), dungeon.whoami_storage(), dungeon.fruit_storage());
        }
        assert_eq!(dungeon.file_name(), "/test-home/chosen.save");
        assert_eq!(other.file_name(), "");
        assert!(dungeon.home_storage().try_write().is_ok());
        assert!(dungeon.file_name_storage().try_write().is_ok());
    }
    #[test]
    fn string_edit_callbacks_receive_copies_and_commit_only_accepted_input() {
        use super::*;
        let file = RwLock::new("initial.save".to_owned());
        assert_eq!(edit_string(StrTarget::File, Some(&file), |initial| {
            assert_eq!(initial, "initial.save");
            assert!(file.try_write().is_ok());
            *file.write().unwrap() = "callback.save".to_owned();
            None
        }), QUIT);
        assert_eq!(&*file.read().unwrap(), "callback.save");
        assert_eq!(edit_string(StrTarget::File, Some(&file), |initial| {
            assert_eq!(initial, "callback.save");
            assert!(file.try_write().is_ok());
            Some("accepted.save".to_owned())
        }), NORM);
        assert_eq!(&*file.read().unwrap(), "accepted.save");
    }
    use super::*;

    #[test]
    fn all_five_options_get_edit_and_parse_only_explicit_dependencies() {
        let first = crate::dungeon::Dungeon::empty();
        let second = crate::dungeon::Dungeon::empty();
        let index = AtomicI32::new(0);
        for (name, kind) in [("flush", BoolFlag::FightFlush), ("jump", BoolFlag::Jump),
            ("seefloor", BoolFlag::SeeFloor), ("passgo", BoolFlag::Passgo),
            ("tombstone", BoolFlag::Tombstone)] {
            let flag = kind.atomic(first.fight_flush_atomic(), first.jump_atomic(),
                first.see_floor_atomic(), first.passgo_atomic(), first.tombstone_atomic());
            let other = kind.atomic(second.fight_flush_atomic(), second.jump_atomic(),
                second.see_floor_atomic(), second.passgo_atomic(), second.tombstone_atomic());
            let other_value = BoolFlag::get(other);
            for (key, expected) in [('T', true), ('f', false), ('t', true), ('F', false)] {
                assert_eq!(edit_bool(flag, key as i32), Some(NORM));
                assert_eq!(BoolFlag::get(flag), expected);
            }
            for (key, result) in [('\n' as i32, Some(NORM)), ('\r' as i32, Some(NORM)),
                (ESCAPE, Some(QUIT)), ('-' as i32, Some(MINUS)), ('?' as i32, None)] {
                assert_eq!(edit_bool(flag, key), result);
                assert!(!BoolFlag::get(flag), "cancel/accept without change: {name}");
            }
            unsafe { parse_opts_with_inventory_index(name, &index, first.fight_flush_atomic(),
                first.jump_atomic(), first.see_floor_atomic(), first.passgo_atomic(), first.tombstone_atomic(), first.home_storage(), first.file_name_storage(), first.whoami_storage(), first.fruit_storage()); }
            assert!(BoolFlag::get(flag));
            assert_eq!(BoolFlag::get(other), other_value);
        }
    }

    #[test]
    fn boolean_get_observes_callback_updates_live() {
        let flag = AtomicU8::new(0);
        assert!(!BoolFlag::get(&flag));
        let callback = || { assert_eq!(edit_bool(&flag, 'T' as i32), Some(NORM)); };
        callback();
        assert!(BoolFlag::get(&flag));
        assert_eq!(edit_bool(&flag, ESCAPE), Some(QUIT));
        assert!(BoolFlag::get(&flag));
    }

    #[test]
    fn option_display_callbacks_observe_live_individual_flags() {
        let dungeon = crate::dungeon::Dungeon::empty();
        let index = AtomicI32::new(0);
        let options = unsafe { option_list() };
        for op in options.iter().take(5) {
            let flag = op.o_target.bool_flag().unwrap().atomic(dungeon.fight_flush_atomic(),
                dungeon.jump_atomic(), dungeon.see_floor_atomic(), dungeon.passgo_atomic(), dungeon.tombstone_atomic());
            BoolFlag::set(flag, false);
            crate::ui::terminal::UI.move_cursor(IVec2::ZERO);
            unsafe { (op.o_putfunc)(op, &index, flag, dungeon.jump_atomic(), &dungeon.command_state.firstmove, &dungeon.lamp_history, None); }
            assert_eq!(crate::draw::screen_glyph_at(IVec2::ZERO), 'F');
            let callback = || BoolFlag::set(flag, true);
            callback();
            crate::ui::terminal::UI.move_cursor(IVec2::ZERO);
            unsafe { (op.o_putfunc)(op, &index, flag, dungeon.jump_atomic(), &dungeon.command_state.firstmove, &dungeon.lamp_history, None); }
            assert_eq!(crate::draw::screen_glyph_at(IVec2::ZERO), 'T');
        }
        crate::ui::terminal::UI.clear();
    }

    #[test]
    fn floor_edit_erases_old_visibility_without_reenabling_and_redraws_on_enable() {
        let flag = AtomicU8::new(1);
        let erased = std::cell::Cell::new(false);
        let redrawn = std::cell::Cell::new(false);
        assert_eq!(edit_floor_visibility(&flag,
            || edit_bool(&flag, 'F' as i32).unwrap(),
            |old_visibility| {
                assert!(old_visibility);
                assert!(!BoolFlag::get(&flag));
                erased.set(true);
            }, || panic!("disabling must not redraw")), NORM);
        assert!(erased.get());
        assert!(!BoolFlag::get(&flag));
        assert_eq!(edit_floor_visibility(&flag,
            || edit_bool(&flag, 'T' as i32).unwrap(),
            |_| panic!("enabling must not erase"),
            || { assert!(BoolFlag::get(&flag)); redrawn.set(true); }), NORM);
        assert!(redrawn.get());
        for (key, result) in [(ESCAPE, QUIT), ('-' as i32, NORM), ('\n' as i32, NORM)] {
            assert_eq!(edit_floor_visibility(&flag,
                || edit_bool(&flag, key).unwrap(), |_| panic!("unchanged floor erased"),
                || panic!("unchanged floor redrawn")), result);
            assert!(BoolFlag::get(&flag));
        }
    }

    #[test]
    fn inventory_option_edits_only_the_supplied_index() {
        let index = AtomicI32::new(-99);
        let other = AtomicI32::new(INV_CLEAR);
        for (key, value) in [('o', INV_OVER), ('O', INV_OVER), ('s', INV_SLOW),
            ('S', INV_SLOW), ('c', INV_CLEAR), ('C', INV_CLEAR)] {
            assert_eq!(edit_inventory_index(&index, key as i32), Some(NORM));
            assert_eq!(index.load(Ordering::Relaxed), value);
        }
        index.store(-99, Ordering::Relaxed);
        for (key, result) in [('\n' as i32, Some(NORM)), ('\r' as i32, Some(NORM)),
            (ESCAPE, Some(QUIT)), ('-' as i32, Some(MINUS)), ('?' as i32, None)] {
            assert_eq!(edit_inventory_index(&index, key), result);
            assert_eq!(index.load(Ordering::Relaxed), -99);
        }
        assert_eq!(other.load(Ordering::Relaxed), INV_CLEAR);
    }

    #[test]
    fn inventory_option_parser_uses_the_supplied_dependency() {
        let index = AtomicI32::new(-99);
        let dungeon = crate::dungeon::Dungeon::empty();
        for (text, value) in [("inven=O", INV_OVER), ("inven=S", INV_SLOW), ("inven=C", INV_CLEAR)] {
            unsafe { parse_opts_with_inventory_index(text, &index, dungeon.fight_flush_atomic(), dungeon.jump_atomic(), dungeon.see_floor_atomic(), dungeon.passgo_atomic(), dungeon.tombstone_atomic(), dungeon.home_storage(), dungeon.file_name_storage(), dungeon.whoami_storage(), dungeon.fruit_storage()); }
            assert_eq!(index.load(Ordering::Relaxed), value);
        }
        unsafe { parse_opts_with_inventory_index("inven=X", &index, dungeon.fight_flush_atomic(), dungeon.jump_atomic(), dungeon.see_floor_atomic(), dungeon.passgo_atomic(), dungeon.tombstone_atomic(), dungeon.home_storage(), dungeon.file_name_storage(), dungeon.whoami_storage(), dungeon.fruit_storage()); }
        assert_eq!(index.load(Ordering::Relaxed), INV_CLEAR);
    }

    #[test]
    fn terse_is_not_a_runtime_option() {
        let options = unsafe { option_list() };
        assert_eq!(options.len(), 9);
        assert!(options.iter().all(|option| option.o_name != "terse"));
        unsafe { parse_opts("terse") };
        const VERBOSE: bool = crate::game::globals::terse == 0;
        assert!(VERBOSE);
    }
}
