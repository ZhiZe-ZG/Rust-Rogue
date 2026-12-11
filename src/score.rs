//! Scoreboard file I/O.
//!
//! Ported from `src/c/score.c` to Rust; reads and writes the legacy on-disk
//! top-ten score-file format.
use crate::game::globals::NUMSCORES;
use std::fs::File;
use std::io::{Read, Seek, SeekFrom, Write};

pub(crate) const MAXSTR: usize = 1024;
const SCORELINE_LEN: usize = 100;

/// A single scoreboard entry.
#[derive(Clone)]
pub struct Score {
    pub sc_uid: u32,
    pub sc_score: i32,
    pub sc_flags: u32,
    pub sc_monster: u16,
    pub sc_name: [u8; MAXSTR],
    pub sc_level: i32,
    pub sc_time: u32,
}

/// Parses a legacy scoreline (`" uid score flags monster level time "`) into
/// the six numeric fields. Missing fields keep their previous value.
fn parse_scoreline(line: &[u8]) -> Option<(u32, i32, u32, u16, i32, u32)> {
    let text = String::from_utf8_lossy(line);
    let mut it = text.split_whitespace();
    let uid = it.next()?.parse::<u32>().ok()?;
    let score = it.next()?.parse::<i32>().ok()?;
    let flags = it.next()?.parse::<u32>().ok()?;
    let monster = it.next()?.parse::<u16>().ok()?;
    let level = it.next()?.parse::<i32>().ok()?;
    let time = u32::from_str_radix(it.next()?, 16).ok()?;
    Some((uid, score, flags, monster, level, time))
}

/// Reads the on-disk scoreboard into the caller-provided score slice using the legacy file format.
pub fn rd_score(file: &mut File, top_ten: &mut [Score]) {
    let mut scoreline = [0u8; SCORELINE_LEN];

    let _ = file.seek(SeekFrom::Start(0));

    for entry in top_ten.iter_mut().take(NUMSCORES as usize) {
        let _ = file.read_exact(&mut entry.sc_name);
        let _ = file.read_exact(&mut scoreline);
        if let Some((uid, score, flags, monster, level, time)) = parse_scoreline(&scoreline) {
            entry.sc_uid = uid;
            entry.sc_score = score;
            entry.sc_flags = flags;
            entry.sc_monster = monster;
            entry.sc_level = level;
            entry.sc_time = time;
        }
    }

    let _ = file.seek(SeekFrom::Start(0));
}

/// Serializes the caller-provided score slice back into the legacy scoreboard file format.
pub fn wr_score(file: &mut File, top_ten: &[Score]) {
    let mut scoreline = [0u8; SCORELINE_LEN];

    let _ = file.seek(SeekFrom::Start(0));

    for entry in top_ten.iter().take(NUMSCORES as usize) {
        scoreline.fill(0);

        let _ = file.write_all(&entry.sc_name);
        let text = format!(
            " {} {} {} {} {} {:x} \n",
            entry.sc_uid,
            entry.sc_score,
            entry.sc_flags,
            entry.sc_monster,
            entry.sc_level,
            entry.sc_time,
        );
        let bytes = text.as_bytes();
        let copy_len = bytes.len().min(SCORELINE_LEN);
        scoreline[..copy_len].copy_from_slice(&bytes[..copy_len]);

        let _ = file.write_all(&scoreline);
    }

    let _ = file.flush();
    let _ = file.seek(SeekFrom::Start(0));
}

// Keep the `u8` import meaningful for platforms where it is only used in
// the struct's sibling types above.
#[allow(dead_code)]
type Char = u8;

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(value: i32) -> Score {
        let mut name = [0; MAXSTR];
        name[0] = b'A' + value as u8;
        Score {
            sc_uid: value as u32 + 10,
            sc_score: value * 100,
            sc_flags: value as u32,
            sc_monster: value as u16 + 20,
            sc_name: name,
            sc_level: value + 1,
            sc_time: 0x1234 + value as u32,
        }
    }

    #[test]
    fn explicit_file_io_preserves_fixed_width_records_and_rewinds() {
        let path = std::env::temp_dir().join(format!("rogue-score-io-{}-{}.dat",
            std::process::id(), std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_nanos()));
        let mut file = std::fs::OpenOptions::new().read(true).write(true)
            .create_new(true).open(&path).unwrap();
        let records = [entry(1), entry(2)];
        wr_score(&mut file, &records);
        assert_eq!(file.stream_position().unwrap(), 0);
        assert_eq!(file.metadata().unwrap().len(), (2 * (MAXSTR + SCORELINE_LEN)) as u64);
        file.seek(SeekFrom::End(0)).unwrap();
        let mut loaded = [entry(0), entry(0)];
        rd_score(&mut file, &mut loaded);
        assert_eq!(file.stream_position().unwrap(), 0);
        for (expected, actual) in records.iter().zip(&loaded) {
            assert_eq!(actual.sc_name, expected.sc_name);
            assert_eq!(actual.sc_uid, expected.sc_uid);
            assert_eq!(actual.sc_score, expected.sc_score);
            assert_eq!(actual.sc_flags, expected.sc_flags);
            assert_eq!(actual.sc_monster, expected.sc_monster);
            assert_eq!(actual.sc_level, expected.sc_level);
            assert_eq!(actual.sc_time, expected.sc_time);
        }
        drop(file);
        std::fs::remove_file(path).unwrap();
    }
}
