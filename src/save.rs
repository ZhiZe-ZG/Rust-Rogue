//! Save-file handling for the terminal application.
//!
//! Ported from `src/c/save.c` to Rust. Save/restore files are read and written
//! with the Rust standard library (`std::fs`, `std::io`) rather than C stdio.
use crate::machdep::setup;
use crate::options::read_line;
use crate::startup::{main_loop_step, request_exit};
use crate::state::{apply_snapshot, build_snapshot, read_snapshot, write_snapshot, GameSnapshot};
use crate::ui::input::readchar;
use crate::ui::output::{self, msg_str};
use std::error::Error;
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::sync::atomic::{AtomicU64, Ordering};

use crate::dungeon::{Dungeon, DUNGEON};
use crate::turn::ApplicationResult;
use crate::ui::terminal::{UiState, UI};

use std::path::{Path, PathBuf};

const ESCAPE: i32 = 27;

/// Magic header that identifies a RON save file written by this version.
pub const RON_MAGIC: &[u8] = b"ROGUE-RON 1\n";

#[derive(Debug)]
pub enum RestoreError {
    Open { path: PathBuf, source: io::Error },
    ReadHeader { path: PathBuf, source: io::Error },
    InvalidHeader { path: PathBuf },
    ReadState { path: PathBuf, source: io::Error },
    RemoveFile { path: PathBuf, source: io::Error },
    DeadPlayer { path: PathBuf },
}

impl fmt::Display for RestoreError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Open { path, source } => {
                write!(
                    formatter,
                    "{}: could not open save file: {source}",
                    path.display()
                )
            }
            Self::ReadHeader { path, source } => {
                write!(
                    formatter,
                    "{}: could not read save header: {source}",
                    path.display()
                )
            }
            Self::InvalidHeader { path } => {
                write!(formatter, "{}: save file is out of date", path.display())
            }
            Self::ReadState { path, source } => {
                write!(
                    formatter,
                    "{}: could not restore save data: {source}",
                    path.display()
                )
            }
            Self::RemoveFile { path, source } => {
                write!(
                    formatter,
                    "{}: could not remove save file: {source}",
                    path.display()
                )
            }
            Self::DeadPlayer { path } => {
                write!(formatter, "{}: save contains a dead player", path.display())
            }
        }
    }
}

impl Error for RestoreError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::Open { source, .. }
            | Self::ReadHeader { source, .. }
            | Self::ReadState { source, .. }
            | Self::RemoveFile { source, .. } => Some(source),
            Self::InvalidHeader { .. } | Self::DeadPlayer { .. } => None,
        }
    }
}

use crate::game::globals::master_mode_enabled;

/// Compatibility entry point for the default terminal session.
pub fn save_game() {
    let snapshot = build_snapshot(&DUNGEON, &UI);
    if let ApplicationResult::SaveCompleted { filename } = prompt_save(snapshot) {
        DUNGEON.set_file_name(filename);
        request_exit(0);
    }
}

/// Ask for a destination, then report the outcome to the turn driver.
pub(crate) fn prompt_save(mut snapshot: GameSnapshot) -> ApplicationResult {
    let default = &snapshot.file_name;
    UI.set_mpos(0);
    'destination: loop {
        let filename = if !default.is_empty() {
            match confirm(&format!("save file ({default})? "), "please answer Y or N") {
                Some(true) => {
                    UI.write_text("Yes\n");
                    output::refresh();
                    Some(default.clone())
                }
                Some(false) => None,
                None => return ApplicationResult::SaveCancelled,
            }
        } else {
            None
        };
        let filename = match filename {
            Some(filename) => filename,
            None => loop {
                UI.set_mpos(0);
                msg_str("file name: ");
                match read_line("") {
                    Some(filename) if filename.is_empty() => continue,
                    Some(filename) => break filename,
                    None => {
                        msg_str("");
                        return ApplicationResult::SaveCancelled;
                    }
                }
            },
        };
        UI.set_mpos(0);

        let path = Path::new(&filename);
        let overwrite = match fs::symlink_metadata(path) {
            Ok(_) => match confirm(
                "File exists.  Do you wish to overwrite it?",
                "Please answer Y or N",
            ) {
                Some(true) => true,
                Some(false) => continue 'destination,
                None => return ApplicationResult::SaveCancelled,
            },
            Err(error) if error.kind() == io::ErrorKind::NotFound => false,
            Err(error) => {
                msg_str(&format!("could not save game: {error}"));
                return ApplicationResult::SaveFailed;
            }
        };
        snapshot.file_name = filename.clone();
        snapshot.mpos = UI.get_mpos();
        snapshot.huh = UI.huh_string();
        snapshot.prbuf = UI.prbuf();
        return match persist_snapshot(path, &snapshot, overwrite) {
            Ok(()) => ApplicationResult::SaveCompleted { filename },
            Err(error) => {
                msg_str(&format!("could not save game: {error}"));
                output::flush_now();
                ApplicationResult::SaveFailed
            }
        };
    }
}

fn confirm(prompt: &str, retry: &str) -> Option<bool> {
    loop {
        msg_str(prompt);
        let ch = readchar();
        UI.set_mpos(0);
        match ch {
            ESCAPE | -1 => {
                msg_str("");
                return None;
            }
            ch if ch == i32::from(b'y') || ch == i32::from(b'Y') => return Some(true),
            ch if ch == i32::from(b'n') || ch == i32::from(b'N') => return Some(false),
            _ => {
                msg_str(retry);
                UI.set_mpos(0);
            }
        }
    }
}

/// Writes the existing header and snapshot to a file opened by the caller.
pub fn save_file(savef: &mut File) -> io::Result<()> {
    write_save_data(savef, &build_snapshot(&DUNGEON, &UI))?;
    savef.set_permissions(read_only_save_permissions())
}

fn write_save_data(savef: &mut dyn Write, snapshot: &GameSnapshot) -> io::Result<()> {
    savef.write_all(RON_MAGIC)?;
    write_snapshot(savef, snapshot)?;
    savef.flush()
}

#[cfg(unix)]
fn read_only_save_permissions() -> fs::Permissions {
    use std::os::unix::fs::PermissionsExt;
    fs::Permissions::from_mode(0o400)
}

/// Publish a complete save from the same directory. Exclusive creation keeps
/// unconfirmed destinations intact, including files created after the prompt.
fn persist_snapshot(path: &Path, snapshot: &GameSnapshot, overwrite: bool) -> io::Result<()> {
    use std::os::unix::fs::OpenOptionsExt;

    static NEXT_FILE: AtomicU64 = AtomicU64::new(0);
    if path.file_name().is_none() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "missing save filename",
        ));
    }
    let parent = path.parent().unwrap_or_else(|| Path::new("."));
    let (temporary, mut file) = loop {
        let sequence = NEXT_FILE.fetch_add(1, Ordering::Relaxed);
        let temporary = parent.join(format!(".rogue-save-{}-{sequence}", std::process::id()));
        if temporary == path {
            continue;
        }
        match OpenOptions::new()
            .write(true)
            .create_new(true)
            .mode(0o600)
            .open(&temporary)
        {
            Ok(file) => break (temporary, file),
            Err(error) if error.kind() == io::ErrorKind::AlreadyExists => continue,
            Err(error) => return Err(error),
        }
    };

    let result = (|| {
        write_save_data(&mut file, snapshot)?;
        file.set_permissions(read_only_save_permissions())?;
        file.sync_all()?;
        drop(file);
        if overwrite {
            fs::rename(&temporary, path)
        } else {
            fs::hard_link(&temporary, path)
        }
    })();
    // Once the destination is published, failure to clean up the extra name
    // does not invalidate the save.
    if !overwrite || result.is_err() {
        let _ = fs::remove_file(temporary);
    }
    result
}

/// Restores the default terminal session and resumes its application loop.
pub fn restore(file: &str) -> Result<(), RestoreError> {
    restore_into(file, &DUNGEON, &UI)?;
    setup();
    msg_str(&format!("file name: {}", DUNGEON.file_name()));
    main_loop_step();
    Ok(())
}

pub(crate) fn restore_into(
    file: &str,
    dungeon: &Dungeon,
    ui: &UiState,
) -> Result<(), RestoreError> {
    let file_name = if file == "-r" {
        dungeon.file_name()
    } else {
        file.to_owned()
    };
    let path = PathBuf::from(&file_name);
    let mut source = File::open(&path).map_err(|source| RestoreError::Open {
        path: path.clone(),
        source,
    })?;

    let mut magic = [0u8; RON_MAGIC.len()];
    source
        .read_exact(&mut magic)
        .map_err(|source| RestoreError::ReadHeader {
            path: path.clone(),
            source,
        })?;
    if magic != RON_MAGIC {
        return Err(RestoreError::InvalidHeader { path });
    }

    let mut snapshot = read_snapshot(&mut source).map_err(|source| RestoreError::ReadState {
        path: path.clone(),
        source,
    })?;
    if snapshot.player.t_stats.hit_points <= 0 {
        return Err(RestoreError::DeadPlayer { path });
    }
    if master_mode_enabled == 0 || snapshot.wizard == 0 {
        fs::remove_file(&path).map_err(|source| RestoreError::RemoveFile {
            path: path.clone(),
            source,
        })?;
    }
    snapshot.file_name = file_name;
    apply_snapshot(dungeon, ui, snapshot);
    ui.set_mpos(0);
    Ok(())
}

/// Writes the default session to its current filename for callers that autosave.
pub fn auto_save() -> io::Result<()> {
    let filename = DUNGEON.file_name();
    if !filename.is_empty() {
        let mut snapshot = build_snapshot(&DUNGEON, &UI);
        snapshot.file_name = filename.clone();
        persist_snapshot(Path::new(&filename), &snapshot, true)?;
    }
    request_exit(0);
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    struct FailingWriter;

    impl Write for FailingWriter {
        fn write(&mut self, _buffer: &[u8]) -> io::Result<usize> {
            Err(io::ErrorKind::BrokenPipe.into())
        }

        fn flush(&mut self) -> io::Result<()> {
            Ok(())
        }
    }

    fn test_path(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!("rogue-{name}-{}", std::process::id()))
    }

    #[test]
    fn restore_returns_open_error_with_path() {
        let path = test_path("missing-save");
        let _ = std::fs::remove_file(&path);

        let error =
            restore_into(path.to_str().unwrap(), &Dungeon::empty(), &UiState::new()).unwrap_err();
        assert!(matches!(error, RestoreError::Open { .. }));
        assert!(error.to_string().contains(&path.display().to_string()));
    }

    #[test]
    fn restore_returns_read_error_for_truncated_header() {
        let path = test_path("truncated-save");
        std::fs::write(&path, []).unwrap();

        let error =
            restore_into(path.to_str().unwrap(), &Dungeon::empty(), &UiState::new()).unwrap_err();
        assert!(matches!(error, RestoreError::ReadHeader { .. }));
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn restore_returns_invalid_header_error() {
        let path = test_path("invalid-save");
        std::fs::write(&path, b"INVALID HEADER\n").unwrap();

        let error =
            restore_into(path.to_str().unwrap(), &Dungeon::empty(), &UiState::new()).unwrap_err();
        assert!(matches!(error, RestoreError::InvalidHeader { .. }));
        std::fs::remove_file(path).unwrap();
    }

    #[test]
    fn save_returns_writer_errors() {
        let error = write_save_data(
            &mut FailingWriter,
            &build_snapshot(&Dungeon::empty(), &UiState::new()),
        )
        .unwrap_err();
        assert_eq!(error.kind(), io::ErrorKind::BrokenPipe);
    }

    #[test]
    fn restore_legacy_file_into_only_the_selected_session() {
        let path = test_path("legacy-save");
        let saved = Dungeon::new_game(532);
        let saved_ui = UiState::new();
        let other = Dungeon::new_game(334);
        let other_ui = UiState::new();
        let restored = Dungeon::new_game(842);
        let restored_ui = UiState::new();
        let old_item = restored.player.pack()[0];
        restored.set_file_name(path.to_str().unwrap().to_owned());
        saved.set_max_depth(12);
        saved.set_no_food(4);
        saved_ui.set_huh_string("saved message");
        other.set_max_depth(9);
        other.set_no_food(2);
        other_ui.set_huh_string("other message");
        let before = ron::to_string(&build_snapshot(&other, &other_ui)).unwrap();

        let mut original = Vec::new();
        write_save_data(&mut original, &build_snapshot(&saved, &saved_ui)).unwrap();
        let legacy = String::from_utf8(original)
            .unwrap()
            .lines()
            .filter(|line| !line.trim_start().starts_with("repeat_command:"))
            .collect::<Vec<_>>()
            .join("\n");
        fs::write(&path, legacy).unwrap();

        restore_into("-r", &restored, &restored_ui).unwrap();
        assert!(!path.exists());
        assert_eq!(restored.file_name(), path.to_str().unwrap());
        assert_eq!(restored.max_depth(), 12);
        assert_eq!(restored.no_food(), 4);
        assert_eq!(restored.player.pos(), saved.player.pos());
        assert_eq!(restored.player.stats(), saved.player.stats());
        assert!(!restored.objects.contains(old_item));
        assert_eq!(restored_ui.huh_string(), "saved message");
        assert_eq!(
            ron::to_string(&build_snapshot(&other, &other_ui)).unwrap(),
            before
        );
    }

    #[test]
    fn dead_save_is_rejected_before_touching_live_state_or_file() {
        let path = test_path("dead-save");
        let dungeon = Dungeon::new_game(989);
        let ui = UiState::new();
        let before = build_snapshot(&dungeon, &ui);
        let mut dead = before.clone();
        dead.player.t_stats.hit_points = 0;
        persist_snapshot(&path, &dead, true).unwrap();

        let result = restore_into(path.to_str().unwrap(), &dungeon, &ui);
        assert!(matches!(result, Err(RestoreError::DeadPlayer { .. })));
        assert_eq!(
            dungeon.player.stats().hit_points,
            before.player.t_stats.hit_points
        );
        assert_eq!(dungeon.file_name(), before.file_name);
        assert!(path.exists());
        fs::remove_file(path).unwrap();
    }

    #[test]
    fn save_only_replaces_a_destination_when_confirmed() {
        use std::os::unix::fs::PermissionsExt;

        let path = test_path("overwrite-save");
        let snapshot = build_snapshot(&Dungeon::new_game(532), &UiState::new());
        fs::write(&path, b"existing save").unwrap();

        let result = persist_snapshot(&path, &snapshot, false);
        assert_eq!(result.unwrap_err().kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read(&path).unwrap(), b"existing save");
        persist_snapshot(&path, &snapshot, true).unwrap();
        assert!(fs::read(&path).unwrap().starts_with(RON_MAGIC));
        assert_eq!(
            fs::metadata(&path).unwrap().permissions().mode() & 0o777,
            0o400
        );
        fs::remove_file(path).unwrap();
    }
}
