//! Runtime option handling and the option screen.
//!
//! Ported from `src/c/options.c` to Rust.

use crate::draw::{erase_lamp, look};
use crate::ui::input::{readchar, wait_for, ERASE_KEY, KILL_KEY};
use crate::ui::output;
use glam::IVec2;
use std::sync::atomic::{AtomicI32, Ordering};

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

/// Identifies a boolean global an option edits.
#[derive(Clone, Copy)]
enum BoolFlag {
    FightFlush,
    Jump,
    SeeFloor,
    Passgo,
    Tombstone,
}

impl BoolFlag {
    /// The current value of the flag.
    #[inline]
    unsafe fn get(self) -> bool {
        match self {
            BoolFlag::FightFlush => fight_flush != 0,
            BoolFlag::Jump => jump != 0,
            BoolFlag::SeeFloor => see_floor != 0,
            BoolFlag::Passgo => passgo != 0,
            BoolFlag::Tombstone => tombstone != 0,
        }
    }

    /// Set the flag.
    #[inline]
    unsafe fn set(self, on: bool) {
        let value = on as u8;
        match self {
            BoolFlag::FightFlush => fight_flush = value,
            BoolFlag::Jump => jump = value,
            BoolFlag::SeeFloor => see_floor = value,
            BoolFlag::Passgo => passgo = value,
            BoolFlag::Tombstone => tombstone = value,
        }
    }
}

/// Which backing global an option edits, replacing the former type-erased
/// `*mut u8`/`*mut i32`. Each variant names the global, so the option screen
/// reads and writes it through typed accessors instead of a raw pointer.
#[derive(Clone, Copy)]
enum OptTarget {
    /// No backing global (string options edit via [`StrTarget`]).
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

/// One configurable option: its prompt, the global it edits, and the
/// callbacks that render and read it on the option screen.
pub struct OPTION {
    o_name: &'static str,
    o_prompt: &'static str,
    o_target: OptTarget,
    o_str: StrTarget,
    o_putfunc: unsafe fn(&OPTION, &AtomicI32),
    o_getfunc: unsafe fn(&OPTION, &AtomicI32) -> i32,
}

use crate::game::globals::{
    after, fight_flush, jump, passgo, see_floor, tombstone,
};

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

unsafe fn str_target_value(target: StrTarget) -> String {
    match target {
        StrTarget::Name => crate::dungeon::DUNGEON.whoami(),
        StrTarget::Fruit => crate::dungeon::DUNGEON.fruit(),
        StrTarget::File => crate::game::globals::file_name(),
        StrTarget::None => String::new(),
    }
}

unsafe fn set_str_target(target: StrTarget, value: String) {
    match target {
        StrTarget::Name => crate::dungeon::DUNGEON.set_whoami(value),
        StrTarget::Fruit => crate::dungeon::DUNGEON.set_fruit(value),
        StrTarget::File => crate::game::globals::set_file_name(value),
        StrTarget::None => {}
    }
}

unsafe fn pr_optname_slot(op: &OPTION) {
    let out = format!("{} (\"{}\"): ", op.o_prompt, op.o_name);
    paint(&out);
}

pub unsafe fn option() {
    let inventory_index = crate::dungeon::DUNGEON.inventory_display_index_atomic();
    let mut optlist = option_list();
    let mut retval: i32;

    crate::ui::terminal::UI.clear();
    for item in optlist.iter() {
        pr_optname_slot(item);
        (item.o_putfunc)(item, inventory_index);
        crate::ui::terminal::UI.write_glyph('\n');
    }

    crate::ui::terminal::UI.move_cursor(IVec2::new(0, 0));
    for index in 0..optlist.len() {
        let item = &optlist[index];
        pr_optname_slot(item);
        retval = (item.o_getfunc)(item, inventory_index);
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
    after = false as u8;
}

unsafe fn put_bool(op: &OPTION, _inventory_index: &AtomicI32) {
    let on = match op.o_target.bool_flag() {
        Some(flag) => flag.get(),
        None => false,
    };
    crate::ui::terminal::UI.write_text(if on { "True" } else { "False" });
}

unsafe fn put_str(op: &OPTION, _inventory_index: &AtomicI32) {
    let text = str_target_value(op.o_str);
    crate::ui::terminal::UI.write_text(&text);
}

unsafe fn put_inv_t(_op: &OPTION, inventory_index: &AtomicI32) {
    let idx = inventory_index.load(Ordering::Relaxed) as usize;
    if idx < INV_T_NAME_LEN {
        crate::ui::terminal::UI.write_text(&crate::game::globals::inv_t_name(idx));
    }
}

unsafe fn get_bool(op: &OPTION, _inventory_index: &AtomicI32) -> i32 {
    let Some(flag) = op.o_target.bool_flag() else {
        return NORM;
    };
    let mut bad = true;

    let origin = crate::ui::terminal::UI.cursor_pos();
    crate::ui::terminal::UI.write_text(if flag.get() { "True" } else { "False" });
    while bad {
        crate::ui::terminal::UI.move_cursor(origin);
        output::refresh();
        match readchar() {
            ch if ch == 't' as i32 || ch == 'T' as i32 => {
                flag.set(true);
                bad = false;
            }
            ch if ch == 'f' as i32 || ch == 'F' as i32 => {
                flag.set(false);
                bad = false;
            }
            ch if ch == '\n' as i32 || ch == '\r' as i32 => {
                bad = false;
            }
            ESCAPE => return QUIT,
            ch if ch == '-' as i32 => return MINUS,
            _ => {
                crate::ui::terminal::UI.move_cursor(IVec2::new(origin.x + 10, origin.y));
                crate::ui::terminal::UI.write_text("(T or F)");
            }
        }
    }
    crate::ui::terminal::UI.move_cursor(origin);
    crate::ui::terminal::UI.write_text(if flag.get() { "True" } else { "False" });
    crate::ui::terminal::UI.write_glyph('\n');
    NORM
}

unsafe fn get_sf(op: &OPTION, inventory_index: &AtomicI32) -> i32 {
    let Some(flag) = op.o_target.bool_flag() else {
        return NORM;
    };
    let was_sf = flag.get();
    let retval = get_bool(op, inventory_index);
    if retval == QUIT {
        return QUIT;
    }
    if was_sf != flag.get() {
        if !flag.get() {
            let hero = hero_pos();
            see_floor = true as u8;
            erase_lamp(hero, proom_ptr());
            see_floor = false as u8;
        } else {
            look(false as u8, &mut crate::rnd::RNG.lock().unwrap());
        }
    }
    NORM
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
    crate::ui::terminal::UI.mpos.fetch_add(buf.len() as i32, std::sync::atomic::Ordering::Relaxed);

    if c == ESCAPE {
        None
    } else {
        Some(text)
    }
}

/// Read a line of text and store it in the option's
/// target. Returns the legacy `get_str` status code.
pub unsafe fn get_str(op: &OPTION, _inventory_index: &AtomicI32) -> i32 {
    let initial = str_target_value(op.o_str);
    match read_line(&initial) {
        None => QUIT,
        Some(text) => {
            set_str_target(op.o_str, text);
            NORM
        }
    }
}

unsafe fn get_inv_t(_op: &OPTION, inventory_index: &AtomicI32) -> i32 {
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
    parse_opts_with_inventory_index(s, crate::dungeon::DUNGEON.inventory_display_index_atomic());
}

/// Parse options with the inventory setting supplied as an individual dependency.
unsafe fn parse_opts_with_inventory_index(s: &str, inventory_index: &AtomicI32) {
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
                        flag.set(true);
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
                        prefix = crate::game::globals::get_home();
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
                    set_str_target(op.o_str, new_value);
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
    use super::*;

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
        for (text, value) in [("inven=O", INV_OVER), ("inven=S", INV_SLOW), ("inven=C", INV_CLEAR)] {
            unsafe { parse_opts_with_inventory_index(text, &index); }
            assert_eq!(index.load(Ordering::Relaxed), value);
        }
        unsafe { parse_opts_with_inventory_index("inven=X", &index); }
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
