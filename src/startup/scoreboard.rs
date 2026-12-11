//! Terminal application's open score file and score reporting.

use std::fs::File;
use std::path::Path;
use std::sync::Mutex;

use glam::IVec2;

use crate::dungeon::DUNGEON;
use crate::game::globals::{ALLSCORE, NUMNAME, NUMSCORES};
use crate::machdep::{lock_sc, open_score, SCOREFILE, SCOREFILE_ENABLED};
use crate::rip::{killname, scal_name};
use crate::score::{rd_score, wr_score, Score, MAXSTR};
use crate::ui::{output, terminal::UI};

static SCORE_FILE: Mutex<Option<File>> = Mutex::new(None);

pub(super) fn open() {
    open_score(
        &mut SCORE_FILE.lock().unwrap(),
        Path::new(SCOREFILE),
        SCOREFILE_ENABLED,
    );
}

fn with_score_file(io: impl FnOnce(&mut File)) {
    if let Some(file) = SCORE_FILE.lock().unwrap().as_mut() {
        io(file);
    }
}

pub fn score(amount: i32, flags: i32, monst: u8) {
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
        UI.write_text_at(IVec2::new(0, 23), "[Press return to continue]");
        output::refresh();
    }

    with_score_file(|file| rd_score(file, top_ten.as_mut_slice()));

    let mut sc2 = None;
    {
        let uid = crate::process::real_user_id();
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

            let name = DUNGEON.whoami();
            let bytes = &name.as_bytes()[..name.len().min(MAXSTR - 1)];
            let entry = &mut top_ten[insert_at];
            entry.sc_score = amount;
            entry.sc_flags = flags as u32;
            entry.sc_level = if flags == 2 {
                DUNGEON.max_depth()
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

    if sc2.is_some() {
        if let Some(_lock) = lock_sc() {
            with_score_file(|file| wr_score(file, top_ten.as_slice()));
        }
    }
}
