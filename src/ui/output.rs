//! Message, status, and overlay output policy for the terminal UI.

use std::sync::atomic::Ordering;

use crate::ui::terminal::{UiState, UI};
#[cfg(not(test))]
use crate::{
    config::GameConfig,
    dungeon::DUNGEON,
    ui::input::{readchar, wait_for},
};
#[cfg(not(test))]
use glam::IVec2;

#[cfg(not(test))]
const ESCAPE: i32 = 27;
#[cfg(not(test))]
const MAXMSG: usize = GameConfig::SCREEN_COLS as usize - 9;
#[cfg(not(test))]
const STATLINE: i32 = 23;

/// Result of displaying or flushing a message.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum MessageResult {
    Displayed,
    #[cfg(not(test))]
    Escaped,
}

#[cfg(not(test))]
fn split_message_at(text: &str, limit: usize) -> usize {
    if text.len() <= limit {
        return text.len();
    }

    text.char_indices()
        .map(|(idx, _)| idx)
        .take_while(|idx| *idx <= limit)
        .last()
        .filter(|idx| *idx > 0)
        .unwrap_or_else(|| text.chars().next().map_or(0, char::len_utf8))
}

/// Request that pending standard-screen changes be rendered at the next UI
/// daemon boundary, or before input blocks.
pub(crate) fn refresh() {
    refresh_in(&UI);
}

pub(crate) fn refresh_in(ui: &super::terminal::UiState) {
    ui.render_pending.store(true, Ordering::Release);
}

/// Render a pending frame, returning whether a frame was flushed.
pub(crate) fn render_pending() -> bool {
    render_pending_in(&UI)
}

pub(crate) fn render_pending_in(ui: &super::terminal::UiState) -> bool {
    if ui.render_pending.swap(false, Ordering::AcqRel) {
        ui.render();
        true
    } else {
        false
    }
}

/// Flush pending output before suspending the terminal or waiting for input.
pub(crate) fn flush_now() {
    UI.render_pending.store(true, Ordering::Release);
    render_pending();
}

/// Render a key byte in printable caret notation.
pub(crate) fn format_key(key: u8) -> String {
    match key {
        0x00..=0x1f => format!("^{}", (key + b'@') as char),
        0x7f => "^?".to_owned(),
        0x80..=0xff => {
            let low = key & 0x7f;
            if low < 0x20 {
                format!("M-^{}", (low + b'@') as char)
            } else {
                format!("M-{}", low as char)
            }
        }
        _ => (key as char).to_string(),
    }
}

pub(crate) fn msg_str(text: &str) -> MessageResult {
    msg_str_in(&UI, text)
}

pub(crate) fn addmsg_str(text: &str) {
    addmsg_str_in(&UI, text);
}

pub(crate) fn endmsg() -> MessageResult {
    endmsg_in(&UI)
}

#[cfg(not(test))]
fn append_message(ui: &UiState, text: &str) {
    let mut remaining = text;
    while !remaining.is_empty() {
        let available = {
            let state = ui.message.lock().unwrap_or_else(|lock| lock.into_inner());
            MAXMSG.saturating_sub(state.pending.len())
        };

        if available == 0 {
            endmsg_in(ui);
            continue;
        }

        let split = split_message_at(remaining, available);
        let (chunk, rest) = remaining.split_at(split);
        {
            let mut state = ui.message.lock().unwrap_or_else(|lock| lock.into_inner());
            state.pending.push_str(chunk);
            state.next_position = state.pending.len() as i32;
        }

        remaining = rest;
        if !remaining.is_empty() {
            endmsg_in(ui);
        }
    }
}

#[cfg(not(test))]
fn display_message(ui: &UiState, text: &str) -> MessageResult {
    if text.is_empty() {
        ui.move_cursor(IVec2::new(0, 0));
        ui.clear_to_end_of_line();
        ui.set_mpos(0);
        return MessageResult::Displayed;
    }

    append_message(ui, text);
    endmsg_in(ui)
}

/// Display a Rust-formatted message. Returns the message result (useful for
/// `--More--` escape detection).
#[inline]
pub(crate) fn msg_str_in(ui: &UiState, text: &str) -> MessageResult {
    #[cfg(not(test))]
    {
        display_message(ui, text)
    }
    #[cfg(test)]
    {
        let _ = (ui, text);
        MessageResult::Displayed
    }
}

/// Append a Rust-formatted message segment.
#[inline]
pub(crate) fn addmsg_str_in(ui: &UiState, text: &str) {
    #[cfg(not(test))]
    {
        append_message(ui, text);
    }
    #[cfg(test)]
    {
        let _ = (ui, text);
    }
}

/// Flush the pending message and handle pagination.
#[cfg(not(test))]
pub(crate) fn endmsg_in(ui: &UiState) -> MessageResult {
    let (mut pending, next_position) = {
        let mut state = ui.message.lock().unwrap_or_else(|lock| lock.into_inner());
        (std::mem::take(&mut state.pending), state.next_position)
    };

    if ui.save_msg_enabled() {
        ui.set_huh_string(&pending);
    }

    let mpos = ui.get_mpos();
    if mpos != 0 && std::ptr::eq(ui, &UI) {
        ui.write_text_at(IVec2::new(mpos, 0), "--More--");
        refresh_in(ui);

        if !ui.msg_esc_enabled() {
            wait_for(' ');
        } else {
            loop {
                let ch = readchar();
                if ch == ' ' as i32 {
                    break;
                }
                if ch == ESCAPE {
                    pending.clear();
                    ui.set_mpos(0);
                    let mut state = ui.message.lock().unwrap_or_else(|lock| lock.into_inner());
                    state.next_position = 0;
                    return MessageResult::Escaped;
                }
            }
        }
    }

    if !ui.lower_msg_enabled() && pending.len() > 1 {
        if let Some(first) = pending.get_mut(0..1) {
            first.make_ascii_uppercase();
        }
    }

    ui.write_text_at(IVec2::new(0, 0), &pending);
    ui.clear_to_end_of_line();
    ui.set_mpos(next_position);
    let mut state = ui.message.lock().unwrap_or_else(|lock| lock.into_inner());
    state.next_position = 0;
    refresh_in(ui);
    MessageResult::Displayed
}

// ─── Status line cache (single-threaded; atomics avoid `static mut`) ─────────

#[cfg(not(test))]
const STATE_NAMES: [&str; 4] = ["", "Hungry", "Weak", "Faint"];

#[cfg(not(test))]
pub(crate) fn status() {
    status_in(&DUNGEON, &UI);
}

#[cfg(not(test))]
pub(crate) fn status_in(dungeon: &crate::dungeon::Dungeon, ui: &super::terminal::UiState) {
    render_status(StatusView::capture(dungeon), ui);
}

#[cfg(not(test))]
struct StatusView {
    stats: crate::entity::player::Stats,
    depth: i32,
    armor: i32,
    hunger: i32,
    gold: i32,
    max_strength: u32,
}

#[cfg(not(test))]
impl StatusView {
    fn capture(dungeon: &crate::dungeon::Dungeon) -> Self {
        let stats = dungeon.player.stats();
        Self {
            depth: dungeon.current_depth(),
            armor: dungeon.player.armor_value().unwrap_or(stats.armor),
            hunger: dungeon.player.hungry_state.load(Ordering::Relaxed),
            gold: dungeon.player.purse.load(Ordering::Relaxed),
            max_strength: dungeon.player.max_stats().strength,
            stats,
        }
    }
}

#[cfg(not(test))]
fn render_status(view: StatusView, ui: &UiState) {
    let StatusView { stats: pstats, depth: level, armor: temp, hunger: hungry_state,
        gold: purse, max_strength } = view;
    let max_hp = pstats.max_hit_points;
    let stat_msg = ui.stat_msg_enabled();

    if ui.status_hp.load(Ordering::Relaxed) == pstats.hit_points
        && ui.status_experience.load(Ordering::Relaxed) == pstats.experience
        && ui.status_purse.load(Ordering::Relaxed) == purse
        && ui.status_armor.load(Ordering::Relaxed) == temp
        && ui.status_strength.load(Ordering::Relaxed) == pstats.strength
        && ui.status_level.load(Ordering::Relaxed) == level
        && ui.status_hungry.load(Ordering::Relaxed) == hungry_state
        && !stat_msg
    {
        return;
    }

    ui.status_armor.store(temp, Ordering::Relaxed);
    let old_cursor = ui.cursor_pos();
    if ui.status_hp.load(Ordering::Relaxed) != max_hp {
        let mut temp_hp = max_hp;
        ui.status_hp.store(max_hp, Ordering::Relaxed);
        let mut hpwidth = 0;
        while temp_hp != 0 {
            hpwidth += 1;
            temp_hp /= 10;
        }
        ui.hp_width.store(hpwidth, Ordering::Relaxed);
    }

    ui.status_level.store(level, Ordering::Relaxed);
    ui.status_purse.store(purse, Ordering::Relaxed);
    ui.status_hp.store(pstats.hit_points, Ordering::Relaxed);
    ui.status_strength.store(pstats.strength, Ordering::Relaxed);
    ui.status_experience
        .store(pstats.experience, Ordering::Relaxed);
    ui.status_hungry.store(hungry_state, Ordering::Relaxed);

    let hpwidth = ui.hp_width.load(Ordering::Relaxed);
    let s_arm = ui.status_armor.load(Ordering::Relaxed);
    let state_name = STATE_NAMES
        .get(hungry_state.max(0) as usize)
        .copied()
        .unwrap_or("");

    if stat_msg {
        ui.move_cursor(IVec2::new(0, 0));
        msg_str_in(ui, &format!(
            "Level: {}  Gold: {:<5}  Hp: {:>w$}({:>w$})  Str: {:>2}({})  Arm: {:<2}  Exp: {}/{}  {}",
            level,
            purse,
            pstats.hit_points,
            max_hp,
            pstats.strength,
            max_strength,
            10 - s_arm,
            pstats.level,
            pstats.experience,
            state_name,
            w = hpwidth as usize,
        ));
    } else {
        ui.move_cursor(IVec2::new(0, STATLINE));
        let line = format!(
            "Level: {}  Gold: {:<5}  Hp: {:>w$}({:>w$})  Str: {:>2}({})  Arm: {:<2}  Exp: {}/{}  {}",
            level,
            purse,
            pstats.hit_points,
            max_hp,
            pstats.strength,
            max_strength,
            10 - s_arm,
            pstats.level,
            pstats.experience,
            state_name,
            w = hpwidth as usize,
        );
        ui.write_text(&line);
    }

    ui.clear_to_end_of_line();
    ui.move_cursor(old_cursor);
}

#[cfg(not(test))]
pub(crate) fn show_win(message: &str) {
    UI.move_cursor(IVec2::new(0, 0));
    UI.write_text(message);
    let hero = DUNGEON.player.pos();
    UI.move_cursor(IVec2::new(hero.x, hero.y));
    refresh();
    wait_for(' ');
}

#[cfg(test)]
pub(crate) fn endmsg_in(_ui: &UiState) -> MessageResult {
    MessageResult::Displayed
}

#[cfg(test)]
pub(crate) fn status() {}

#[cfg(test)]
pub(crate) fn status_in(_dungeon: &crate::dungeon::Dungeon, _ui: &super::terminal::UiState) {}

#[cfg(test)]
pub(crate) fn show_win(_message: &str) {}

#[cfg(test)]
mod tests {
    use super::{format_key, refresh, render_pending};

    #[test]
    fn formats_control_and_meta_keys() {
        assert_eq!(format_key(b'a'), "a");
        assert_eq!(format_key(0x01), "^A");
        assert_eq!(format_key(0x7f), "^?");
        assert_eq!(format_key(0x81), "M-^A");
    }

    #[test]
    fn refresh_requests_coalesce_until_rendered() {
        refresh();
        refresh();

        assert!(render_pending());
        assert!(!render_pending());
    }
}
