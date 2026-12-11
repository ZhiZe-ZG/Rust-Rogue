# Rust Rogue

This is a Rust rewrite of *Rogue: Exploring the Dungeons of Doom*, based on the original C code forked from <https://github.com/Davidslv/rogue>. The game library and executable are implemented in Rust. The separate [rogomatic/README.md](rogomatic/README.md) describes the retained C Rog-O-Matic sources, which are not part of the Cargo game build.

The Rust terminal UI uses `ratatui` with the `crossterm` backend, not ncurses. Dependencies are declared in [Cargo.toml](Cargo.toml). The Rust game has no ncurses crate dependency, and ncurses is not enabled in the current Nix development shell.

## Development environment

```bash
nix develop
```

The development shell in [flake.nix](flake.nix) provides Rust 1.98.0, including Rust sources and rust-analyzer. Alternatively, use a compatible installed Rust toolchain and Cargo from the repository root. The flake's package definition still references the old src/rust layout; the Cargo build below reflects the current root-level crate layout.

## Build & run

```bash
cargo build --release
./target/release/rogue          # play
./target/release/rogue --seed 12345 # start with an explicit RNG seed
./target/release/rogue FILE     # restore a saved game
./target/release/rogue --restore FILE # restore an explicit file
./target/release/rogue -r       # restore the default save file
./target/release/rogue --help   # show command-line options
cargo test --all-targets -- --test-threads=1
```

The CLI is defined in [src/command_line_parameter.rs](src/command_line_parameter.rs) using `clap`. The old `-d` and `-s` startup modes are not defined by the current CLI. Gameplay expects an interactive terminal; the rendering grid is 80 × 24.

## Turn loop

[The turn loop](src/turn.rs) requests typed commands and repeat-count digits from the caller. It keeps the current action budget across input waits and yields after each automatic action. The terminal and scripted tests use the same driver. Throw pauses for a direction and then a pack item. Listing inventory keeps the throw pending, and cancelling returns to command input without spending the action. Other commands still use the existing blocking prompts.

Turn preparation calculates visibility and captures map updates before the terminal applies them. Applying a captured map view requires neither the dungeon nor its random generator. Legacy command messages and pagination continue through the terminal adapter.

Save, shell escape, and quit pause the turn while the terminal application handles them. A cancelled or failed save resumes the current turn. The application publishes complete `ROGUE-RON 1` files and validates a restore before applying it to the target session. Death and victory return an outcome to the application, which owns the scoreboard file and terminal shutdown.

## Rust global variable inventory

This repository still has a number of process-wide Rust globals and singleton owners. They are the current refactor targets if the goal is to move away from legacy C-style global state and make state ownership more explicit.

### Explicit dependencies in item and entity code

Functions in [src/item/mod.rs](src/item/mod.rs) and [src/entity/mod.rs](src/entity/mod.rs) no longer directly access mutable process-wide globals. Each dependency is passed separately through function parameters; there is no aggregate context object. This changes how state is accessed, not where the remaining globals are stored.

- Dungeon, player, monster, and object storage is supplied through `&Dungeon` or `&ThingArena` parameters.
- Random draws use a supplied `&mut Random`, with the generator borrowed by their callers.
- Flags and counters such as `has_hit`, `running`, `count`, `inpack`, and `group`, and tables such as `monsters` and the item metadata arrays, are explicit parameters. UI-dependent item operations also receive their UI owner.
- Reentrant gameplay uses shared state and read-only metadata references. Callers copy metadata out of locks before invoking combat, input, or daemon callbacks.
- Message cursor and escape-flag dependencies are separate shared atomic references, supplied from `UiState`; no UI lock or exclusive borrow is retained across prompts.
- Inventory description flags are passed by value as booleans: ordinary output includes equipment annotations, while current-equipment output explicitly suppresses them. Inventory listing returns its entry count, and item selection returns an `ItemSelection` distinguishing selection, cancellation, empty choices, and exhausted repetition; there is no shared `n_objs` scratch counter.
- Movement returns an optional pickup tile code instead of writing `take`. Direction input receives command history explicitly and returns a `DirectionChoice`, keeping the requested direction separate from a confusion-adjusted vector. Monster projectile vectors are local rather than shared `delta` storage.
- Constants such as `terse` and immutable lookup tables remain available directly. The unused `nh` global and its `entity::player` re-export have been removed; external Rust callers using that legacy API must migrate.

Callers outside these modules still obtain dependencies from the singleton owners and [src/game/globals.rs](src/game/globals.rs). External gameplay, rendering, message, and equipment helpers can still access globals internally, so passing a separate dungeon does not yet make the entire engine instance-independent or thread-safe. Parameterized `check_level()` and `chg_str()` implementations in [src/entity/player.rs](src/entity/player.rs) coexist with legacy singleton-backed versions in [src/misc.rs](src/misc.rs).

### Dungeon-owned state

`DUNGEON` in [src/dungeon/mod.rs](src/dungeon/mod.rs) owns:

- The current `Level`, accessed through scoped `with_level()` / `with_level_mut()` closures.
- The live `monster_list` and per-cell `monster_map`.
- `group`: an atomic stack-group identifier counter starting at `2`. Weapon initialization receives it as a separate shared atomic reference and allocates an identifier only for stackable weapons. The saved `group` field is unchanged and restores into its owning dungeon.
- `scheduler`: the `Scheduler` in [src/daemon.rs](src/daemon.rs), owning the 20 daemon/fuse slots and the wandering-monster `between` counter. Each callback runs after the scheduler lock is released; later slots are checked live so callbacks can cancel, extend, or schedule actions during a pass. Existing `daemons` and `between` save fields are unchanged; restoring a shorter table clears unused slots.
- `command_state`: command history, picked-item history, replay/count bookkeeping, and `move_on`. Move-on mode suppresses automatic pickup and persists through repeated/running commands; fresh keyboard input resets it. Pickup receives the mode by value, and the existing saved `move_on` field restores into this owner.
- `seed_metadata`: the saved seed value in an atomic counter, distinct from the live generator state. Startup supplies the selected seed explicitly to both the dungeon metadata and `Random::set_seed()`; restoration updates only metadata and leaves the live RNG stream untouched.
- `playing`: the atomic lifecycle flag, enabled by default and passed separately to the main-loop implementation. Restored `false` values remain inactive; entering the loop does not reset the flag.
- `home` and `save_file_name`: separately locked strings replacing `HOME` and `FILE_NAME`. Startup normalizes the home-directory separator and constructs the default save path. Option, save, and autosave helpers receive explicit string/path dependencies, copying values before prompts or file operations. Successful high-level restore retains the existing behavior of replacing the saved filename with the actual selected restore path after validation.
- `release`: separately locked version metadata replacing `RELEASE`. An empty value is lazily replaced with the historical `5.4.4` default on effective read; custom saved versions remain supported. `with_release()` invokes callbacks with a stable copy after releasing the lock. Existing global string/version accessor names remain compatibility wrappers delegating to `Dungeon`, not separate storage.
- `inventory_display_index`: the numeric `inven` option in a separate atomic counter, passed individually to option display/editing and parsing. The existing `inv_type` save field is preserved, including historical out-of-range values. This option currently does not drive inventory rendering; the refactor does not add display-mode behavior.
- `fight_flush`, `jump`, `passgo`, `see_floor`, and `tombstone`: five separately owned atomic options, defaulting to `0`, `0`, `0`, `1`, and `1`. Public boolean getters/setters expose their values; gameplay and option callbacks receive individual shared atomic references and load them at the original consumption points, including after callbacks. There is no aggregate option context or whole-turn boolean cache.
- `command_state.firstmove`: an atomic flag initially `0`, set by a non-blind `RunPrefix` and cleared at the original `do_move()` entry boundary. Running/drawing reads it live; it is not a freshly initialized per-turn local.
- `lamp_history`: the small `LampHistory` owner for the paired previous position and optional room. `get()` returns a matching copied pair and `set()` replaces both under a short, poison-recovering lock. Drawing erases with no history guard held, then updates only when the hero position changed. Movement reads history after relevant callbacks, not once at movement entry.
- `player`: the hero actor and its equipment, defined by `Player` in [src/game/player.rs](src/game/player.rs).
- `Player` also owns the atomic `purse`, `food_left`, `hungry_state`, and `quiet` counters, plus a separately locked `max_stats` snapshot. Maximum-stat locks are held only for short reads/updates, never across input or gameplay callbacks. Item/entity dependencies remain individual shared atomic or lock references; save field names and initial values are unchanged.
- Player inventory accounting is also owned by `Player`: atomic `inpack` preserves the legacy capacity rules (grouped missile stacks count as one), and mutex-protected `pack_used` allocates inventory letters. These are separate explicit dependencies, with no bitmap lock retained across callbacks. They are not derived from pack length, which would change stack behavior; existing snapshot fields remain unchanged.
- `objects`: the generational `ThingArena` in [src/item/arena.rs](src/item/arena.rs), shared by floor items, player inventory, monster packs, and equipment handles.
- `scroll_names`: randomly generated scroll labels behind an `RwLock`, accessed through `scroll_name()`, `scroll_names()`, and their setters. Each dungeon has independent names that persist across level changes and save/restore.
- `p_colors` and `r_stones`: randomized potion colors and ring stones in separate lock-protected arrays, accessed through snapshot getters and whole-table setters. Assignments are independent per dungeon and persist across levels and save/restore; their snapshot field names are unchanged.
- `ws_made` and `ws_type`: randomized wand/staff materials and kinds in separate lock-protected arrays, accessed through snapshot getters and whole-table setters. Assignments are independent per dungeon and persist across levels and save/restore; their snapshot field names are unchanged.
- `fruit`: the customizable fruit name behind an `RwLock`, accessed through `fruit()` and `set_fruit()`. It defaults to `slime-mold`, is configured by the `fruit` option, and is saved and restored per game.
- `whoami`: the player name behind an `RwLock`, accessed through `whoami()` and `set_whoami()`. It starts empty, is configured at startup or through the `name` option, and is saved and restored per game.

It also owns atomic fields for `max_level` (deepest dungeon depth), `no_food` (food-generation counter), `ntraps`, `seenstairs`, and `amulet`. These are not standalone globals. Use methods such as `max_depth()`, `seen_stairs()`, `set_seen_stairs()`, and `has_amulet()`.

`Level` in [src/level/level.rs](src/level/level.rs) contains depth, generation identity, stairs position, rooms, passages, room graph, map, cell flags, passage links, and floor-item handles. There is no separate `dnum` global: `DUNGEON.current_depth()` reads `Level::depth`. **`seenstairs` currently belongs to `Dungeon`, not `Level`.**

The former `CURRENT_LEVEL`, `MONSTER_LIST`, `MONSTER_MAP`, `PLAYER`, and `OBJECTS` singleton storage is now owned by `DUNGEON`. Access the player and object arena through `DUNGEON.player` and `DUNGEON.objects`; there are no separate `PLAYER` or `OBJECTS` globals.

`Player` uses an `RwLock` for the lazily initialized hero and mutex-protected optional `ThingId` handles for equipment. Packs and floor-item lists also hold `ThingId` handles, not raw item pointers. `Dungeon::clear_items()` unlinks floor-item handles and removes those objects from its own arena without discarding unrelated inventory objects.

`Dungeon::empty()` creates independent level, counter, player, monster, and object storage. The engine is not yet fully instance-based: many gameplay helpers still use the `DUNGEON` singleton, including equipment helpers that resolve object handles through `DUNGEON.objects`. The locks do not make the entire legacy engine thread-safe.

### Core game globals

The remaining mutable game-state bucket is in [src/game/globals.rs](src/game/globals.rs). It supplies immutable defaults for the mutable item and monster tables owned by each dungeon.

#### Flags and combat state

- `ALLSCORE`: immutable constant enabling the standard all-scores display mode.
The turn and combat fields below belong to `Dungeon::command_state`.

- `after`: toggles the post-move/status phase used by the command loop.
- `has_hit`: tracks a pending abbreviated combat message so subsequent output can append to or finish it; it is not the attack-success result.
- `kamikaze`: enables the special kamikaze behavior.
- `running`: whether the player is in a running movement state.
- `terse`: immutable constant set to `0`; output is always verbose, not runtime-configurable.
- `to_death`: controls repeated fighting, not whether the player is dead.
- `master_mode_enabled`: immutable constant set to `1`, enabling the master-mode debugging gate.

#### Player / inventory / progress state

- `NUMSCORES`: immutable maximum number of retained scores; `NUMNAME` is its display label.
- `max_hit`: maximum hit value used by combat calculations.
- `a_class`: constant armor class table used by the game.
- `vf_hit`: venus-flytrap hit counter state.
- `e_levels`: constant experience thresholds per level.

#### Runtime tables and arrays

Chase targets read room gold coordinates from the owning level. Saves still carry the legacy `room_gold` field.
- `monsters`: monster prototype table used for monster metadata and stats.
- `things`: top-level object category metadata.
- `arm_info`: armor item metadata and state.
- `pot_info`: potion metadata and state.
- `ring_info`: ring metadata and state.
- `scr_info`: scroll metadata and state.
- `weap_info`: weapon metadata and state.
- `ws_info`: wand/staff metadata and state.

#### Immutable string tables

- `INV_T_NAMES`: constant inventory display style names (`Overwrite`, `Slow`, `Clear`), available without initialization.

### Other singleton owners and local state

The current owners and other module-local statics outside the main globals module include:

- `DUNGEON`: current level, dungeon counters, live monsters, occupancy map, player, and object arena.
- Each `Dungeon` owns its live generator and wizard mode. Score updates hold the lock-file handle for the duration of the write.
- `UI`: the `UiState` owner in [src/ui/terminal.rs](src/ui/terminal.rs), containing the grid, cursor, reverse-video mode, timeout, shutdown state, terminal backend, pending-render flag, message buffer, and status caches. Former standalone terminal/message/cache globals are fields of this owner.

`UiState` also owns the atomic pagination cursor `mpos` and message flags `msg_esc` (allow pagination escape), `save_msg` (remember messages, enabled by default), `lower_msg` (suppress initial capitalization), and `stat_msg` (show status in the message area). Its mutex-protected `huh` history and `prbuf` compatibility scratch buffer replace `HUH` and `PRBUF`. String accessors return copies and release locks before input or output callbacks. Existing snapshot fields remain unchanged and restore into this UI-owned state.
- Exit-request atomics remain in [src/startup.rs](src/startup.rs). The rendered-level cache belongs to `UiState`.

`CommandState` in [src/command_dispatch.rs](src/command_dispatch.rs) belongs to `Dungeon` and is passed into dispatch and direction input. It owns `again`, `firstmove`, `door_stop`, `runch`, `count`, `last_comm`, `last_dir`, `last_pick`, their `l_last_*` history, and `move_on`. Its repeat/run command fields and new-count flag replace the old `COUNTCH`, `DIRECTION`, and `NEWCOUNT` statics. `CommandValue` locks are released after each read/write, never retained across callbacks. The `Command` and `Direction` enums replace untyped command/direction bytes in gameplay state. Quit handling receives its command-versus-interrupt origin explicitly rather than using `q_comm`.

`CommandState` also owns the independent `AtomicI32` counters `no_move` and `no_command`, both initially zero. Movement, trap, teleport, sleep, hunger, haste, and freezing helpers receive individual shared counter references. `no_move` blocks movement only; `no_command` suppresses dispatch, including the final recovery turn that restores the player’s `RUN` flag and announces recovery. Effects add to live counter values, including after message callbacks; teleport clears `no_move` at its existing late reset boundary. Ordinary signed arithmetic retains checked-debug and wrapping-release behavior rather than introducing saturation or always-wrapping atomic updates. Existing snapshot fields remain live signed integers with unchanged names, types, and save header, including negative values. Neither counter has separate global storage; this does not make the legacy engine concurrently independent.

Run-control helpers receive `door_stop` as an individual shared atomic and `runch` as a shared `CommandValue<Direction>`, not raw pointers or a new context object. Drawing reads these values live at the original run-stop checks. Corridor turning updates the active direction before redrawing and releases its lock first; the active direction remains distinct from remembered commands and direction history. Run-prefix blind behavior and look-before-reset ordering are unchanged. The existing `door_stop: bool` and `runch: Direction` snapshot fields remain live, with unchanged names, types, and save header. Only their storage owner has changed; the former mutable-static Rust APIs are removed.

Former chase-coordinate, name-buffer, random-move return, and material-use scratch globals are no longer separate process-wide owners. `STATLIST` and `VERSION` in [src/vers.rs](src/vers.rs) and the weapon initializer table `INIT_DAM` in [src/item/weapons.rs](src/item/weapons.rs) are immutable constants, not mutable globals.

### Randomness and runtime options

`Random` owns a plain `StdRng`; the owning dungeon supplies the lock. `rnd()`, `roll()`, and `set_seed()` are methods taking `&mut self`. Level/maze generation, item generation, random colors, trap messages, and item/entity gameplay effects receive `&mut Random` explicitly. Callers at the application boundary borrow the owning dungeon’s generator and pass it onward.

The runtime options in [src/options.rs](src/options.rs) are `flush`, `jump`, `seefloor`, `passgo`, `tombstone`, `inven`, `name`, `fruit`, and `file`. `terse` is no longer an option.

Boolean selection, display/edit callbacks, and parsing use explicit individual dependencies. Disabling `seefloor` supplies the previous visibility to `erase_lamp()` while leaving the current owner disabled; enabling it redraws with the supplied live dependencies. Escape, minus, and unchanged-value behavior are preserved. Death copies `tombstone` only at the death boundary and supplies that decision to the render helper, not through combat callers.

## Layout

- [Cargo.toml](Cargo.toml): crate definition for the `rogue_rust` library and native `rogue` binary.
- [src/bin/rogue.rs](src/bin/rogue.rs): parse arguments with `clap` and call `startup::rogue_main`.
- [src/lib.rs](src/lib.rs): Rust module root.
- [src/command_line_parameter.rs](src/command_line_parameter.rs): CLI definitions.
- [src/startup.rs](src/startup.rs): initialization, main loop, signals, exit requests, quit, and shell escape.
- [src/command.rs](src/command.rs), [src/direction.rs](src/direction.rs): command and direction vocabulary.
- [src/command_dispatch.rs](src/command_dispatch.rs): runtime command execution and command-local bookkeeping.
- [src/game/mod.rs](src/game/mod.rs): shared game API and owner re-exports.
- [src/game/globals.rs](src/game/globals.rs): remaining shared scalars, tables, and strings.
- [src/game/player.rs](src/game/player.rs): dungeon-owned `Player` and `Equipment` types.
- [src/dungeon/mod.rs](src/dungeon/mod.rs): dungeon owner, including player/object storage, and level lifecycle.
- [src/dungeon/generation.rs](src/dungeon/generation.rs), [src/dungeon/presence.rs](src/dungeon/presence.rs): level generation and population.
- [src/dungeon/monster_list.rs](src/dungeon/monster_list.rs), [src/dungeon/monster_map.rs](src/dungeon/monster_map.rs): monster storage and occupancy.
- [src/level/level.rs](src/level/level.rs), [src/level/passages.rs](src/level/passages.rs), [src/level/roomgraph.rs](src/level/roomgraph.rs): level model, corridor generation, and room connectivity.
- [src/structure/mod.rs](src/structure/mod.rs), [src/tile/mod.rs](src/tile/mod.rs): spatial containers, rooms, passages, tiles, and traps.
- [src/entity/mod.rs](src/entity/mod.rs): actor types, stats, movement, chase, combat, and monsters.
- [src/item/mod.rs](src/item/mod.rs): item arena, inventory, armor, weapons, potions, rings, scrolls, and sticks.
- [src/ui/mod.rs](src/ui/mod.rs): terminal input, message/status output, and rendering.
- [src/save.rs](src/save.rs), [src/state.rs](src/state.rs): save-file envelope, restoration, and serialized snapshots.
- [src/rip.rs](src/rip.rs), [src/score.rs](src/score.rs): end-of-run handling, tombstone art, and score persistence.
- [src/daemon.rs](src/daemon.rs), [src/daemons.rs](src/daemons.rs): scheduled actions and timed gameplay effects.
- [src/init.rs](src/init.rs), [src/options.rs](src/options.rs), [src/config.rs](src/config.rs): initialization tables, options, and configuration.
- [src/machdep.rs](src/machdep.rs): platform and terminal-control helpers.
- [src/rnd.rs](src/rnd.rs), [src/vers.rs](src/vers.rs): randomness and version information.
- [src/wizard.rs](src/wizard.rs): wizard-mode accessors and debug helpers.

## Save format and legacy interfaces

[src/save.rs](src/save.rs) writes the header `ROGUE-RON 1\n`, followed by a Serde/RON `GameSnapshot` defined in [src/state.rs](src/state.rs). This is a Rust snapshot format, not the original C binary save format. Item references and chase targets are encoded as indices or explicit reference variants rather than serialized memory addresses.

The snapshot adapts runtime ownership to saved fields: `seenstairs`, `amulet`, `ntraps`, `max_level`, and `no_food` are saved from `DUNGEON`, while depth is stored in the level snapshot. Daemons and the `between`/`group` counters are also persisted, as are command history, repeat bookkeeping, and `move_on`. Terminal resources, rendering caches, open file handles, and per-iteration pickup results are not restored. Some output-related fields, including message flags and `mpos`, are persisted; not all UI-related state is transient.

The eight existing fields `fight_flush`, `jump`, `passgo`, `see_floor`, `tombstone`, `firstmove`, `oldpos`, and `oldrp` remain live saved state with unchanged names/types and the same header. The five options restore to their individual dungeon atomics, `firstmove` to `CommandState`, and `oldpos`/`oldrp` to one paired history record. Capture and restore access the pair once; these fields are not ignored compatibility scratch. The eight former standalone mutable statics and targeted raw option-pointer contracts are removed; unrelated mutable raw-pointer interfaces and globals are unchanged.

The `trap_names` snapshot field is retained for compatibility and written with the fixed trap names. Older saved names are accepted but ignored during restoration; customized trap names in old saves no longer override `TRAP_NAMES`. A missing `trap_names` field is also accepted.

The `a_class`, `e_levels`, and `inv_t_names` snapshot fields are likewise retained and written with their constant values. Older saved overrides are accepted but ignored during restoration, and missing fields are accepted. Armor classes, experience thresholds, and inventory style labels are fixed game rules rather than mutable save state.

The hero, pack, and equipment are read from `DUNGEON.player`, and item records are read from `DUNGEON.objects`. Restoration allocates fresh arena handles and reconnects saved item references. The snapshot retains a `terse` field for format compatibility, but restoring it does not change the fixed verbose output mode. The saved `seed` field is not a serialized copy of the live `StdRng` state.

The `inv_describe`, `take`, `q_comm`, `n_objs`, `dir_ch`, and `delta` snapshot fields are compatibility-only: older values are accepted but ignored, and missing fields are accepted. New snapshots write detailed-description mode and empty scratch values. Ordinary descriptions always include equipment annotations regardless of an older saved `inv_describe` override. `move_on` remains live saved command state, not a compatibility-only field; the save header/version is unchanged.

The removed `got_ltc`, `orig_dsusp`, `nh`, `lastscore`, and `in_shell` globals also retain defaulted compatibility-only snapshot fields. Old overrides are accepted but ignored; new snapshots write `false`, `0`, a zero vector, `-1`, and `false`, respectively. The `seed` and `inv_type` fields remain live saved metadata/options sourced from `Dungeon`. Restore no longer replaces the live RNG with a process-id seed and does not reseed it from saved metadata; this preserves the current stream, not the original saved RNG position.

The `playing`, `home`, `file_name`, and `release` fields remain live saved values with unchanged names and types. Low-level snapshot restoration preserves the saved filename; successful high-level restore subsequently commits the actual input path for future saves/autosaves. Snapshot capture uses the effective release string, including the lazy default for an empty stored version. These ownership changes do not alter the save header/version.

Score recording is no longer suppressed by wizard-mode use. The former score-suppression field is omitted from new snapshots; its presence in older saves is ignored during deserialization.

Actor and item references use arena handles or explicit reference variants. The library denies `unsafe` code outside [src/process.rs](src/process.rs), which wraps OS calls for signal dispositions, user identity, and privilege changes. The engine still has gameplay paths coupled to the default terminal session.
