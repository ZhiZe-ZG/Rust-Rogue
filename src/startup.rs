//! Process startup sequence, ported from `src/c/main.c`.

use std::error::Error;
use std::fmt;
use std::io::{self, Write};
use std::sync::atomic::{AtomicBool, AtomicI32, AtomicU8, Ordering};

use crate::command_dispatch::do_command;
use crate::command_line_parameter::CommandLineParameter;
use crate::config::GameConfig;
use crate::daemon::{fuse, start_daemon, Daemon};
use crate::dungeon::DUNGEON;
use crate::entity::chase::roomin;
use crate::entity::player::MonsterFlags;
use crate::init::{init_colors, init_materials, init_names, init_player, init_probs, init_stones};
use crate::machdep::{init_check, setup, SCOREFILE, SCOREFILE_ENABLED};
use crate::options::parse_opts;
use crate::rip::score;
use crate::save::{restore, RestoreError};
use crate::ui::input::{read_command, readchar, wait_for};
use crate::ui::output::{self, msg_str, status};
use crate::ui::terminal;
use crate::wizard::set_wizard_mode;
use glam::IVec2;
use std::time::{SystemTime, UNIX_EPOCH};

const AFTER: i32 = 2;
const WANDERTIME: i32 = 70;
const INV_CLEAR: i32 = 2;
static EXIT_ON_INTERRUPT: AtomicBool = AtomicBool::new(false);
static REQUESTED_EXIT: AtomicI32 = AtomicI32::new(-1);

pub(crate) fn request_exit(code: i32) {
    let _ = REQUESTED_EXIT.compare_exchange(-1, code, Ordering::Relaxed, Ordering::Relaxed);
}

pub(crate) fn exit_requested() -> bool {
    REQUESTED_EXIT.load(Ordering::Relaxed) >= 0
}

fn requested_exit_code() -> Option<i32> {
    match REQUESTED_EXIT.load(Ordering::Relaxed) {
        -1 => None,
        code => Some(code),
    }
}

#[derive(Debug)]
pub enum StartupError {
    PrivilegeDrop {
        operation: &'static str,
        source: io::Error,
    },
    SignalHandlers(io::Error),
    StartupOutput(io::Error),
    Restore(RestoreError),
    TerminalTooSmall {
        actual: IVec2,
        required: IVec2,
    },
}

impl fmt::Display for StartupError {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::PrivilegeDrop { operation, source } => {
                write!(formatter, "could not {operation}: {source}")
            }
            Self::SignalHandlers(source) => {
                write!(formatter, "could not install signal handlers: {source}")
            }
            Self::StartupOutput(source) => {
                write!(formatter, "could not flush startup message: {source}")
            }
            Self::Restore(source) => write!(formatter, "could not restore game: {source}"),
            Self::TerminalTooSmall { actual, required } => write!(
                formatter,
                "terminal is {}x{}; at least {}x{} is required",
                actual.x, actual.y, required.x, required.y
            ),
        }
    }
}

impl Error for StartupError {
    fn source(&self) -> Option<&(dyn Error + 'static)> {
        match self {
            Self::PrivilegeDrop { source, .. }
            | Self::SignalHandlers(source)
            | Self::StartupOutput(source) => Some(source),
            Self::Restore(source) => Some(source),
            Self::TerminalTooSmall { .. } => None,
        }
    }
}

// ─── Signal handling ──────────────────────────────────────────────────────────

fn install_signal_handlers() -> std::io::Result<()> {
    #[cfg(unix)]
    {
        use signal_hook::consts::{SIGINT, SIGTSTP};
        use signal_hook::iterator::Signals;

        let mut signals = Signals::new([SIGINT, SIGTSTP])?;
        std::thread::Builder::new()
            .name("rogue-signals".to_owned())
            .spawn(move || {
                for signal in signals.forever() {
                    match signal {
                        SIGTSTP => suspend_terminal(),
                        SIGINT if EXIT_ON_INTERRUPT.load(Ordering::Relaxed) => request_exit(0),
                        SIGINT => request_exit(128 + signal),
                        _ => {}
                    }
                }
            })?;
    }
    Ok(())
}

#[cfg(unix)]
fn suspend_terminal() {
    use signal_hook::consts::SIGTSTP;

    let old_cursor = terminal::UI.cursor_pos();
    output::flush_now();
    let _ = std::io::stdout().flush();
    let _ = signal_hook::low_level::emulate_default_handler(SIGTSTP);
    terminal::UI.raw();
    output::refresh();
    terminal::UI.move_cursor(old_cursor);
    let _ = std::io::stdout().flush();
}

// ─── Privilege handling ───────────────────────────────────────────────────────

fn drop_privileges() -> Result<(), StartupError> {
    #[cfg(unix)]
    unsafe {
        let real_gid = libc::getgid();
        let real_uid = libc::getuid();

        #[cfg(any(target_os = "linux", target_os = "android"))]
        let group_error = libc::setresgid((-1i32) as libc::gid_t, real_gid, real_gid) != 0;
        #[cfg(not(any(target_os = "linux", target_os = "android")))]
        let group_error = libc::setregid(real_gid, real_gid) != 0;
        if group_error {
            return Err(StartupError::PrivilegeDrop {
                operation: "drop setgid privileges",
                source: io::Error::last_os_error(),
            });
        }

        #[cfg(any(target_os = "linux", target_os = "android"))]
        let user_error = libc::setresuid((-1i32) as libc::uid_t, real_uid, real_uid) != 0;
        #[cfg(not(any(target_os = "linux", target_os = "android")))]
        let user_error = libc::setreuid(real_uid, real_uid) != 0;
        if user_error {
            return Err(StartupError::PrivilegeDrop {
                operation: "drop setuid privileges",
                source: io::Error::last_os_error(),
            });
        }
    }
    Ok(())
}

// ─── Startup helpers ──────────────────────────────────────────────────────────

/// Read and apply the `ROGUEOPTS` environment variable, if it is set.
///
/// Returns whether `ROGUEOPTS` was present, so callers can distinguish an
/// explicitly set (possibly empty) value from an unset one.
unsafe fn parse_rogueopts() -> bool {
    match std::env::var("ROGUEOPTS") {
        Ok(options) => {
            parse_opts(&options);
            true
        }
        Err(_) => false,
    }
}

/// Initialise the home directory and the default `"<home>rogue.save"` path.
fn init_home_and_save_path(dungeon: &crate::dungeon::Dungeon, mut home_dir: String) {
    if !home_dir.is_empty() && !home_dir.ends_with('/') {
        home_dir.push('/');
    }
    dungeon.set_home(home_dir.clone());
    dungeon.set_file_name(format!("{}rogue.save", home_dir));
}

/// Resolve the player name from the environment when it is not already known.
unsafe fn init_identity(had_options: bool) {
    if !had_options || crate::dungeon::DUNGEON.whoami().is_empty() {
        let username = std::env::var("USER")
            .or_else(|_| std::env::var("LOGNAME"))
            .or_else(|_| std::env::var("USERNAME"))
            .unwrap_or_else(|_| "nobody".to_owned());
        crate::dungeon::DUNGEON.set_whoami(crate::options::filter_printable(&username));
    }
}

/// Seed the RNG from the command line, or from the clock and process id.
fn init_seed(seed_arg: Option<i32>, dungeon: &crate::dungeon::Dungeon, random: &mut crate::rnd::Random) {
    let now_secs = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i32)
        .unwrap_or(0);
    let clock_seed = now_secs + std::process::id() as i32;
    let seed = seed_arg.unwrap_or(clock_seed);
    dungeon.set_seed_metadata(seed);
    random.set_seed(seed);
}

/// Build the object/trap/colour tables and the initial player.
unsafe fn init_game_tables(dungeon: &crate::dungeon::Dungeon) {
    init_probs(dungeon);
    init_player(dungeon);
    init_names(dungeon);
    init_colors(dungeon);
    init_stones(dungeon);
    init_materials(dungeon);
}

/// Schedule the recurring daemons that drive the running game.
unsafe fn start_game_daemons() {
    start_daemon(Daemon::Runners, 0, AFTER);
    start_daemon(Daemon::Doctor, 0, AFTER);
    fuse(Daemon::Swander, 0, WANDERTIME, AFTER);
    start_daemon(Daemon::Stomach, 0, AFTER);
    start_daemon(Daemon::RingEffects, 0, AFTER);
}

// ─── Main loop and in-game escapes ────────────────────────────────────────────

/// playit:
/// The main loop of the program.  Loop until the game is over,
/// refreshing things and looking at the proper times.
///
/// Initializes lamp history and inventory options, preserving restored playing state.
pub unsafe fn main_loop_step() {
    main_loop_step_impl(DUNGEON.playing_atomic());
}

unsafe fn main_loop_step_impl(playing: &AtomicU8) {
    DUNGEON.set_inventory_display_index(INV_CLEAR);

    /*
     * parse environment declaration of options
     */
    parse_rogueopts();

    let hero_pos = DUNGEON.player.pos();
    DUNGEON.lamp_history.set(hero_pos, roomin(hero_pos, &DUNGEON));
    start_daemon(Daemon::UiRender, 0, AFTER);
    Daemon::UiRender.run(0, &mut DUNGEON.random.lock().unwrap());
    run_playing_loop(playing, exit_requested, || {
        do_command(&DUNGEON.command_state, read_command)
    });
}

fn run_playing_loop(playing: &AtomicU8, exit: impl Fn() -> bool, mut command: impl FnMut()) {
    while playing.load(Ordering::Relaxed) != 0 && !exit() {
        command();
    }
}

#[cfg(test)]
mod lifecycle_tests {
    use super::*;

    #[test]
    fn seeded_initialization_is_independent_of_other_dungeons() {
        use crate::dungeon::Dungeon;
        let initialize = |dungeon: &Dungeon, seed| unsafe {
            init_seed(Some(seed), dungeon, &mut dungeon.random.lock().unwrap());
            init_game_tables(dungeon);
            dungeon.new_level();
        };
        let first = Dungeon::empty();
        let second = Dungeon::empty();
        let control = Dungeon::empty();
        initialize(&first, 12345);
        initialize(&second, 54321);
        initialize(&control, 12345);

        assert_eq!(first.player.pos(), control.player.pos());
        assert_eq!(first.scroll_names(), control.scroll_names());
        assert_eq!(first.r_stones(), control.r_stones());
        assert_eq!(first.player.pack().len(), control.player.pack().len());
        assert_eq!(first.random.lock().unwrap().rnd(1000), control.random.lock().unwrap().rnd(1000));
        first.pot_info.write().unwrap()[0].oi_know = true;
        first.monster_info.write().unwrap()[0].m_stats.level += 1;
        assert!(!second.pot_info.read().unwrap()[0].oi_know);
        assert_eq!(second.monster_info.read().unwrap()[0].m_stats.level,
            control.monster_info.read().unwrap()[0].m_stats.level);
    }

    #[test]
    fn loop_preserves_inactive_state_and_reloads_callback_updates() {
        let playing = AtomicU8::new(0);
        run_playing_loop(&playing, || false, || panic!("inactive game dispatched"));
        assert_eq!(playing.load(Ordering::Relaxed), 0);
        playing.store(1, Ordering::Relaxed);
        let mut count = 0;
        run_playing_loop(&playing, || false, || {
            count += 1;
            playing.store(0, Ordering::Relaxed);
        });
        assert_eq!(count, 1);
        playing.store(1, Ordering::Relaxed);
        run_playing_loop(&playing, || true, || panic!("exit request ignored"));
    }

    #[test]
    fn home_normalization_and_default_save_path_match_startup() {
        for (input, home, file) in [("", "", "rogue.save"),
            ("/tmp", "/tmp/", "/tmp/rogue.save"),
            ("/tmp/", "/tmp/", "/tmp/rogue.save")] {
            let dungeon = crate::dungeon::Dungeon::empty();
            init_home_and_save_path(&dungeon, input.to_owned());
            assert_eq!(dungeon.home(), home);
            assert_eq!(dungeon.file_name(), file);
        }
    }
}

/// quit:
/// Have player make certain, then exit.
///
/// Uses dungeon-owned purse/repeat state, to_death, and UI message position.
pub unsafe fn quit(from_command: bool) {
    /*
     * Reset the signal in case we got here via an interrupt
     */
    if !from_command {
        crate::ui::terminal::UI.set_mpos(0);
    }
    let old_cursor = crate::ui::terminal::UI.cursor_pos();
    msg_str("really quit?");
    if readchar() == b'y' as i32 {
        crate::ui::terminal::UI.clear();
        let line = format!("You quit with {} gold pieces", DUNGEON.player.purse.load(Ordering::Relaxed));
        crate::ui::terminal::UI.write_text_at(IVec2::new(0, GameConfig::SCREEN_LINES - 2), &line);
        crate::ui::terminal::UI.move_cursor(IVec2::new(0, GameConfig::SCREEN_LINES - 1));
        output::refresh();
        EXIT_ON_INTERRUPT.store(true, Ordering::Relaxed);
        score(DUNGEON.player.purse.load(Ordering::Relaxed), 1, 0);
        request_exit(0);
    } else {
        crate::ui::terminal::UI.move_cursor(IVec2::new(0, 0));
        crate::ui::terminal::UI.clear_to_end_of_line();
        status();
        crate::ui::terminal::UI.move_cursor(old_cursor);
        output::refresh();
        crate::ui::terminal::UI.set_mpos(0);
        DUNGEON.command_state.count.store(0, Ordering::Relaxed);
        DUNGEON.command_state.to_death.store(0, Ordering::Relaxed);
    }
}

/// shell:
/// Let them escape for a while.
///
/// Uses globals: after.
pub unsafe fn shell() {
    /*
     * Set the terminal back to original mode
     */
    crate::ui::terminal::UI.move_cursor(IVec2::new(0, GameConfig::SCREEN_LINES - 1));
    output::refresh();
    output::flush_now();
    let _ = std::io::stdout().write_all(b"\n");
    DUNGEON.command_state.after.store(0, Ordering::Relaxed);
    let _ = std::io::stdout().flush();
    /*
     * Fork and do a shell
     */
    #[cfg(unix)]
    {
        let shell = std::env::var("SHELL").unwrap_or_else(|_| "/bin/sh".to_owned());
        let _ = std::process::Command::new(shell).arg("-i").status();
    }

    print!("\n[Press return to continue]");
    let _ = std::io::stdout().flush();
    terminal::UI.raw();
    wait_for('\n');
}

// ─── Entry point ──────────────────────────────────────────────────────────────

/// The game entry point. `args` mirrors the process `argv` (including the
/// program name at index 0); `src/bin/rogue.rs` calls this with
/// `std::env::args()`.
pub unsafe fn rogue_main(parameter: CommandLineParameter) -> ! {
    let exit_code = match run_startup(parameter) {
        Ok(exit_code) => exit_code,
        Err(error) => {
            eprintln!("rogue: {error}");
            1
        }
    };
    terminal::UI.deinit_terminal();
    let _ = std::io::stdout().flush();
    let _ = std::io::stderr().flush();
    std::process::exit(exit_code);
}

unsafe fn run_startup(parameter: CommandLineParameter) -> Result<i32, StartupError> {
    // Init terminal
    terminal::UI.init_terminal();

    let seed_arg = parameter.seed;
    let mut restore_target = parameter.restore.or(parameter.save_file);
    if restore_target.as_deref() == Some("") {
        set_wizard_mode(1);
        DUNGEON.player.add_flag(MonsterFlags::SEEMONST);
        restore_target = None;
    }

    init_home_and_save_path(&DUNGEON, std::env::var("HOME").unwrap_or_default());

    let had_options = parse_rogueopts();
    init_identity(had_options);
    init_seed(seed_arg, &DUNGEON, &mut DUNGEON.random.lock().unwrap());

    DUNGEON.open_score(std::path::Path::new(SCOREFILE), SCOREFILE_ENABLED);
    drop_privileges()?;
    install_signal_handlers().map_err(StartupError::SignalHandlers)?;

    init_check();
    if let Some(save_file) = restore_target {
        restore(&save_file).map_err(StartupError::Restore)?;
        return Ok(requested_exit_code().unwrap_or(0));
    }

    std::io::stdout()
        .flush()
        .map_err(StartupError::StartupOutput)?;
    // Reject terminals smaller than the fixed game grid. The physical size is
    // unavailable on some backends; in that case keep the legacy permissive
    // behaviour and continue.
    if let Some(size) = terminal::UI.physical_size() {
        if size.y < GameConfig::SCREEN_LINES || size.x < GameConfig::SCREEN_COLS {
            output::flush_now();
            return Err(StartupError::TerminalTooSmall {
                actual: size,
                required: IVec2::new(GameConfig::SCREEN_COLS, GameConfig::SCREEN_LINES),
            });
        }
    }

    init_game_tables(&DUNGEON);
    setup();
    DUNGEON.new_level();
    start_game_daemons();
    main_loop_step();
    Ok(requested_exit_code().unwrap_or(0))
}
