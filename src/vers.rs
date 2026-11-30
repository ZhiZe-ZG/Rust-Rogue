//! Version and identity strings, ported from `src/c/vers.c`.
//!
//! Rogue: Exploring the Dungeons of Doom
//! Copyright (C) 1980-1983, 1985, 1999 Michael Toy, Ken Arnold and Glenn Wichman
//! All rights reserved.
//!
//! See the file LICENSE.TXT for full copyright and licensing information.
//!
//! The C original declared these in `vers.c` to force them to be loaded
//! before the version number, and therefore not to be written in saved
//! games.  The Rust equivalents use plain `u8` byte arrays so the legacy
//! save-file format and the version string used by the `?v` command remain
//! byte-for-byte identical.

/// Immutable fallback for an empty dungeon-owned release string.
pub const DEFAULT_RELEASE: &str = "5.4.4";

/// The release version string (defaults to `"5.4.4"` until set).
pub fn release() -> String {
    crate::dungeon::DUNGEON.release()
}

/// Run `operation` on a local copy, without retaining any owner lock.
pub fn with_release<R>(operation: impl FnOnce(&str) -> R) -> R {
    crate::dungeon::DUNGEON.with_release(operation)
}

/// Replace the release version string (used by save-file restore).
pub fn set_release(value: String) {
    crate::dungeon::DUNGEON.set_release(value);
}

/// Status-list obfuscation bytes (`char statlist[]` in vers.c).  Bytes match
/// the C octal escapes exactly.
///
/// Immutable: this is a constant obfuscation table, never written at runtime.
pub const STATLIST: [u8; 38] = [
    0xED, b'k', b'l', b'{', b'+', 0x84, 0xAD, 0xCB, b'i', b'd', b'J', 0xF1, 0x8C, b'=', b'4', b':',
    0xC9, 0xB9, 0xE1, b'w', b'K', b'<', 0xCA, 0xD1, 0x8B, b',', b',', b'7', 0xB9, b'/', b'R', b'k',
    b'%', 0x08, 0xCA, 0x0C, 0xA6, 0,
];

/// The version banner (`char version[]` in vers.c), written as the header
/// of saved games and shown by the `?v` command.
///
/// Immutable: this is a fixed banner, never written at runtime.
pub const VERSION: [u8; 28] = *b"rogue (rogueforge) 09/05/07\0";
