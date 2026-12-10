//! Native process operations used by the terminal application.

use std::io;

pub(crate) struct PrivilegeDropError {
    pub(crate) operation: &'static str,
    pub(crate) source: io::Error,
}

pub(crate) fn drop_privileges() -> Result<(), PrivilegeDropError> {
    #[cfg(unix)]
    // SAFETY: These calls take scalar IDs. We use the process's real IDs and,
    // where supported, the documented sentinel for an unchanged ID.
    unsafe {
        let real_gid = libc::getgid();
        let real_uid = libc::getuid();

        #[cfg(any(target_os = "linux", target_os = "android"))]
        let group_result = libc::setresgid((-1i32) as libc::gid_t, real_gid, real_gid);
        #[cfg(not(any(target_os = "linux", target_os = "android")))]
        let group_result = libc::setregid(real_gid, real_gid);
        if group_result != 0 {
            return Err(PrivilegeDropError {
                operation: "drop setgid privileges",
                source: io::Error::last_os_error(),
            });
        }

        #[cfg(any(target_os = "linux", target_os = "android"))]
        let user_result = libc::setresuid((-1i32) as libc::uid_t, real_uid, real_uid);
        #[cfg(not(any(target_os = "linux", target_os = "android")))]
        let user_result = libc::setreuid(real_uid, real_uid);
        if user_result != 0 {
            return Err(PrivilegeDropError {
                operation: "drop setuid privileges",
                source: io::Error::last_os_error(),
            });
        }
    }
    Ok(())
}

pub(crate) fn reset_game_signals() {
    #[cfg(unix)]
    for signal in [
        libc::SIGHUP,
        libc::SIGQUIT,
        libc::SIGILL,
        libc::SIGTRAP,
        libc::SIGABRT,
        libc::SIGFPE,
        libc::SIGBUS,
        libc::SIGSEGV,
        libc::SIGSYS,
        libc::SIGTERM,
    ] {
        // SAFETY: Every signal is a platform constant and SIG_DFL is a valid disposition.
        unsafe { libc::signal(signal, libc::SIG_DFL) };
    }
}

pub(crate) fn ignore_signals_for_autosave() {
    #[cfg(unix)]
    for signal in 0..32 {
        // SAFETY: SIG_IGN is a valid disposition. The OS rejects unsupported signals.
        unsafe { libc::signal(signal, libc::SIG_IGN) };
    }
}

pub(crate) fn real_user_id() -> u32 {
    // SAFETY: getuid takes no arguments and returns the real user ID.
    unsafe { libc::getuid() }
}
