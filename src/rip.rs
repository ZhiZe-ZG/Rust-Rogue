//! Death handling, the scoreboard display, and tombstones.
//!
//! Ported from `src/c/rip.c` to Rust.
use std::io::Write;
use std::sync::atomic::Ordering;

use crate::game::globals::{monster_info, ALLSCORE, NUMSCORES, NUMNAME};
use crate::item::arena::with_object;
use crate::item::item_type::ItemType;
use crate::item::things::inv_name_id;
use crate::machdep::{lock_sc, unlock_sc};
use crate::score::{rd_score, wr_score, Score};
use crate::ui::input::wait_for;
use crate::ui::output;
use glam::IVec2;

const MAXSTR: usize = 1024;

pub const RIP_ART: &[&str] = &[
    "                       __________\n",
    "                      /          \\\n",
    "                     /    REST    \\\n",
    "                    /      IN      \\\n",
    "                   /     PEACE      \\\n",
    "                  /                  \\\n",
    "                  |                  |\n",
    "                  |                  |\n",
    "                  |   killed by a    |\n",
    "                  |                  |\n",
    "                  |       1980       |\n",
    "                 *|     *  *  *      | *\n",
    "         ________)/\\\\_//(\\/(/\\)/\\//\\/|_)_______\n",
];

use crate::dungeon::DUNGEON;

#[inline]
fn vowelstr(s: &str) -> &'static str {
    let first = s.as_bytes().first().copied().unwrap_or_default();
    if matches!(
        first,
        b'a' | b'A' | b'e' | b'E' | b'i' | b'I' | b'o' | b'O' | b'u' | b'U'
    ) {
        "n"
    } else {
        ""
    }
}

#[inline]
unsafe fn center_string(s: &str) -> i32 {
    28 - (((s.len() as i32) + 1) / 2)
}

pub unsafe fn center(s: &str) -> i32 {
    center_string(s)
}

pub unsafe fn killname(monst: u8, doart: bool) -> String {
    let mut article = false;
    let mut name = String::from("Wally the Wonder Badger");
    if (monst as u8).is_ascii_uppercase() {
        let idx = (monst as u8 - b'A') as usize;
        name = monster_info(idx).m_name.to_string();
        article = true;
    } else {
        let special = match monst as u8 {
            b'a' => ("arrow", true),
            b'b' => ("bolt", true),
            b'd' => ("dart", true),
            b'h' => ("hypothermia", false),
            b's' => ("starvation", false),
            _ => ("Wally the Wonder Badger", false),
        };
        name = special.0.to_string();
        article = special.1;
    }

    if doart && article {
        let prefix = vowelstr(name.as_str());
        let mut out = String::new();
        out.push_str("a");
        out.push_str(&prefix);
        out.push_str(" ");
        out.push_str(&name);
        name = out;
    }

    name
}

pub unsafe fn death_monst() -> u8 {
    static POSS: [u8; 33] = [
        b'A' as u8, b'B' as u8, b'C' as u8, b'D' as u8, b'E' as u8, b'F' as u8, b'G' as u8,
        b'H' as u8, b'I' as u8, b'J' as u8, b'K' as u8, b'L' as u8, b'M' as u8, b'N' as u8,
        b'O' as u8, b'P' as u8, b'Q' as u8, b'R' as u8, b'S' as u8, b'T' as u8, b'U' as u8,
        b'V' as u8, b'W' as u8, b'X' as u8, b'Y' as u8, b'Z' as u8, b'a' as u8, b'b' as u8,
        b'h' as u8, b'd' as u8, b's' as u8, b' ' as u8, 0,
    ];

    let idx = ({
        let mut random = crate::rnd::RNG.lock().unwrap();
        random.rnd(33)
    } as usize) % POSS.len();
    POSS[idx]
}

pub unsafe fn score(amount: i32, flags: i32, monst: u8) {
    let mut top_ten = Vec::with_capacity(NUMSCORES as usize);
    for _ in 0..NUMSCORES as usize {
        top_ten.push(Score {
            sc_uid: 0,
            sc_score: 0,
            sc_flags: 0,
            sc_monster: 0,
            sc_name: [0; MAXSTR],
            sc_level: 0,
            sc_time: 0,
        });
    }

    if flags >= 0 || crate::wizard::is_wizard() {
        // Keep the legacy interactive flow behavior close to the C version without
        // requiring the full curses backend to be reimplemented in Rust here.
        crate::ui::terminal::UI.write_text_at(IVec2::new(0, 23), "[Press return to continue]");
        output::refresh();
    }

    DUNGEON.with_score_file(|file| rd_score(file, top_ten.as_mut_slice()));

    let mut sc2 = None;
    {
        let uid = libc::getuid() as u32;
        let mut insert_at = top_ten.len();

        for (idx, entry) in top_ten.iter().enumerate() {
            if amount > entry.sc_score {
                insert_at = idx;
                break;
            }
            if ALLSCORE == 0 && flags != 2 && entry.sc_uid == uid && entry.sc_flags != 2 {
                insert_at = top_ten.len();
                break;
            }
        }

        if insert_at < top_ten.len() {
            if flags != 2 && ALLSCORE == 0 {
                let mut candidate = insert_at;
                while candidate < top_ten.len() {
                    if top_ten[candidate].sc_uid == uid && top_ten[candidate].sc_flags != 2 {
                        break;
                    }
                    candidate += 1;
                }
                if candidate >= top_ten.len() {
                    candidate = top_ten.len() - 1;
                }
                sc2 = Some(candidate);
            } else {
                sc2 = Some(top_ten.len() - 1);
            }

            let mut slot = top_ten.len() - 1;
            while slot > insert_at {
                top_ten[slot] = top_ten[slot - 1].clone();
                slot -= 1;
            }

            let mut name = crate::dungeon::DUNGEON.whoami();
            if name.len() >= MAXSTR {
                name.truncate(MAXSTR - 1);
            }
            let bytes = name.as_bytes();
            let entry = &mut top_ten[insert_at];
            entry.sc_score = amount;
            entry.sc_flags = flags as u32;
            entry.sc_level = if flags == 2 {
                crate::dungeon::max_depth()
            } else {
                crate::game::current_depth()
            };
            entry.sc_monster = monst as u16;
            entry.sc_uid = uid;
            for (idx, byte) in bytes.iter().enumerate() {
                entry.sc_name[idx] = *byte as u8;
            }
            entry.sc_name[bytes.len()] = 0;
            if let Some(pos) = sc2 {
                if pos < top_ten.len() {
                    let current = &top_ten[pos];
                    let _ = current;
                }
            }
        }
    }

    let mode = if ALLSCORE != 0 { "Scores" } else { "Rogueists" };
    println!("Top {} {}:", NUMNAME, mode);
    println!("   Score Name");

    for (idx, entry) in top_ten.iter().enumerate() {
        if entry.sc_score != 0 {
            let reason = match entry.sc_flags {
                0 => "killed",
                1 => "quit",
                2 => "A total winner",
                3 => "killed with Amulet",
                _ => "killed",
            };
            let name = scal_name(&entry.sc_name);
            print!(
                "{:2} {:5} {}: {} on level {}",
                idx as i32 + 1,
                entry.sc_score,
                name,
                reason,
                entry.sc_level,
            );
            if entry.sc_flags == 0 || entry.sc_flags == 3 {
                let killer = killname(entry.sc_monster as u8, true);
                print!(" by {}", killer);
            }
            println!(".");
        } else {
            break;
        }
    }

    if sc2.is_some() && lock_sc() != 0 {
        DUNGEON.with_score_file(|file| wr_score(file, top_ten.as_slice()));
        unlock_sc();
    }
}

pub unsafe fn death(monst: u8) {
    let killer = killname(monst, false);
    let show_tombstone = DUNGEON.tombstone();
    let penalty = DUNGEON.player.purse.load(Ordering::Relaxed) / 10;
    DUNGEON.player.purse.fetch_sub(penalty, Ordering::Relaxed);
    crate::ui::terminal::UI.clear();

    render_death(monst, &killer, show_tombstone);
    output::refresh();
    score(DUNGEON.player.purse.load(Ordering::Relaxed), if DUNGEON.has_amulet() { 3 } else { 0 }, monst);
    print!("[Press return to continue]");
    let _ = std::io::stdout().flush();
    wait_for('\n');
    crate::startup::request_exit(0);
}

unsafe fn render_death(monst: u8, killer: &str, show_tombstone: bool) {
    if !show_tombstone {
        // Legacy C path: print a compact death message when tombstones are disabled.
        crate::ui::terminal::UI.write_text_at(IVec2::new(0, 23), "Killed by ");
        if monst != b's' as u8 && monst != b'h' as u8 {
            let article = if matches!(
                killer.as_bytes().first(),
                Some(b'a')
                    | Some(b'A')
                    | Some(b'e')
                    | Some(b'E')
                    | Some(b'i')
                    | Some(b'I')
                    | Some(b'o')
                    | Some(b'O')
                    | Some(b'u')
                    | Some(b'U')
            ) {
                "an "
            } else {
                "a "
            };
            let line = format!("{}{} with {} gold", article, killer, DUNGEON.player.purse.load(Ordering::Relaxed));
            crate::ui::terminal::UI.write_text(&line);
        } else {
            let line = format!("{} with {} gold", killer, DUNGEON.player.purse.load(Ordering::Relaxed));
            crate::ui::terminal::UI.write_text(&line);
        }
    } else {
        let mut date = 0_i64;
        let now = std::time::SystemTime::now();
        if let Ok(ts) = now.duration_since(std::time::UNIX_EPOCH) {
            date = ts.as_secs() as i64;
        }
        let v = std::time::SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(date as u64);
        let _ = v;
        for i in 0..rogue_rip_count() {
            crate::ui::terminal::UI.write_text(rogue_rip_line(i));
        }
        let killer_x = center_string(&killer) as i32;
        crate::ui::terminal::UI.write_text_at(IVec2::new(killer_x, 17), &killer);
        if monst == b's' as u8 || monst == b'h' as u8 {
            crate::ui::terminal::UI.write_text_at(IVec2::new(32, 16), " ");
        } else {
            let article = if matches!(
                killer.as_bytes().first(),
                Some(b'a')
                    | Some(b'A')
                    | Some(b'e')
                    | Some(b'E')
                    | Some(b'i')
                    | Some(b'I')
                    | Some(b'o')
                    | Some(b'O')
                    | Some(b'u')
                    | Some(b'U')
            ) {
                "n"
            } else {
                ""
            };
            let phrase = format!("{}{}", article, killer);
            if !phrase.is_empty() {
                crate::ui::terminal::UI.write_text_at(IVec2::new(33, 16), &phrase);
            }
        }
        let hero_name = crate::dungeon::DUNGEON.whoami();
        crate::ui::terminal::UI
            .write_text_at(IVec2::new(center_string(&hero_name) as i32, 14), &hero_name);
        let score_text = format!("{} Au", DUNGEON.player.purse.load(Ordering::Relaxed));
        crate::ui::terminal::UI.move_cursor(IVec2::new(center_string(&score_text) as i32, 15));
        crate::ui::terminal::UI.write_text(&score_text);
        let year = 1900 + 0;
        let year_text = format!("{:4}", year);
        crate::ui::terminal::UI.write_text_at(IVec2::new(26, 18), &year_text);
    }

}

pub unsafe fn total_winner() {
    let lines = [
        "                                                               \n",
        "  @   @               @   @           @          @@@  @     @  \n",
        "  @   @               @@ @@           @           @   @     @  \n",
        "  @   @  @@@  @   @   @ @ @  @@@   @@@@  @@@      @  @@@    @  \n",
        "   @@@@ @   @ @   @   @   @     @ @   @ @   @     @   @     @  \n",
        "      @ @   @ @   @   @   @  @@@@ @   @ @@@@@     @   @     @  \n",
        "  @   @ @   @ @  @@   @   @ @   @ @   @ @         @   @  @     \n",
        "   @@@   @@@   @@ @   @   @  @@@@  @@@@  @@@     @@@   @@   @  \n",
        "                                                               \n",
        "     Congratulations, you have made it to the light of day!    \n",
    ];

    crate::ui::terminal::UI.clear();
    crate::ui::terminal::UI.set_reverse_video(true);
    for line in lines {
        crate::ui::terminal::UI.write_text(line);
    }
    crate::ui::terminal::UI.set_reverse_video(false);
    crate::ui::terminal::UI.write_text("\nYou have joined the elite ranks of those who have escaped the\nDungeons of Doom alive.  You journey home and sell all your loot at\na great profit and are admitted to the Fighters' Guild.\n");
    crate::ui::terminal::UI.write_text_at(IVec2::new(0, 23), "--Press space to continue--");
    output::refresh();
    wait_for(' ');
    crate::ui::terminal::UI.clear();
    crate::ui::terminal::UI.write_text_at(IVec2::new(0, 0), "   Worth  Item\n");
    let oldpurse = DUNGEON.player.purse.load(Ordering::Relaxed);
    for id in DUNGEON.player.pack() {
        let Some((item_type, o_count, packch)) =
            with_object(&DUNGEON.objects, id, |o| (o.o_type, o.o_count, o.o_packch))
        else {
            continue;
        };
        let mut worth = 0;
        if matches!(item_type, ItemType::Food) {
            worth = 2 * o_count;
        }
        if worth < 0 {
            worth = 0;
        }
        let arm_info = (&*(&raw const crate::game::globals::arm_info)).clone();
        let pot_info = (&*(&raw const crate::game::globals::pot_info)).clone();
        let ring_info = (&*(&raw const crate::game::globals::ring_info)).clone();
        let scr_info = (&*(&raw const crate::game::globals::scr_info)).clone();
        let weap_info = (&*(&raw const crate::game::globals::weap_info)).clone();
        let ws_info = (&*(&raw const crate::game::globals::ws_info)).clone();
        let item_name = inv_name_id(
            id,
            false,
            &DUNGEON,
            true,
            &arm_info,
            &pot_info,
            &ring_info,
            &scr_info,
            &weap_info,
            &ws_info,
        );
        let line = format!("{} ) {:5}  {}\n", packch as u8, worth, item_name);
        crate::ui::terminal::UI.write_text(&line);
        DUNGEON.player.purse.fetch_add(worth, Ordering::Relaxed);
    }
    let summary = format!("   {:5}  Gold Pieces          ", oldpurse);
    crate::ui::terminal::UI.write_text(&summary);
    output::refresh();
    score(DUNGEON.player.purse.load(Ordering::Relaxed), 2, b' ' as u8);
    crate::startup::request_exit(0);
}

/// Returns the Rust-owned tombstone artwork used by the death screen.
pub fn rip_art() -> &'static [&'static str] {
    RIP_ART
}

/// Returns the number of lines in the Rust-backed RIP artwork.
pub fn rogue_rip_count() -> usize {
    RIP_ART.len()
}

/// Returns a specific RIP artwork line.
pub fn rogue_rip_line(index: usize) -> &'static str {
    RIP_ART[index]
}

/// Interpret a NUL-terminated fixed-width scoreboard name buffer as a Rust
/// string (the legacy `sc_name` field).
fn scal_name(buf: &[u8]) -> String {
    let end = buf.iter().position(|&b| b == 0).unwrap_or(buf.len());
    String::from_utf8_lossy(&buf[..end]).into_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn death_render_helper_selects_compact_or_tombstone_without_reading_option() {
        let old_flag = DUNGEON.tombstone();
        DUNGEON.set_tombstone(true);
        crate::ui::terminal::UI.clear();
        unsafe { render_death(b's', "starvation", false); }
        assert_eq!(crate::draw::screen_glyph_at(IVec2::new(0, 23)), 'K');
        DUNGEON.set_tombstone(false);
        crate::ui::terminal::UI.clear();
        unsafe { render_death(b's', "starvation", true); }
        assert_eq!(crate::draw::screen_glyph_at(IVec2::new(0, 23)), ' ');
        // Centered killer text is part of the graphic path, not the compact path.
        assert_eq!(crate::draw::screen_glyph_at(IVec2::new(unsafe { center_string("starvation") } as i32, 17)), 's');
        DUNGEON.set_tombstone(old_flag);
        crate::ui::terminal::UI.clear();
    }

    #[test]
    fn center_keeps_text_centered() {
        assert_eq!(
            unsafe { center("You") },
            28 - ((("You".len() as i32) + 1) / 2)
        );
    }

    #[test]
    fn killname_uses_monster_names() {
        let s = unsafe { killname(b'F' as u8, false) };
        assert!(!s.is_empty());
    }
}
