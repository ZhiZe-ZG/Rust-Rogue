//! Dungeon-level lifecycle orchestration.
//!
//! [`Dungeon::new_level`] resets the current level, generates its rooms and
//! passages, and populates it. The UI render daemon observes the updated current
//! level and redraws it. [`Dungeon::door_open`] wakes monsters in a room when it
//! becomes visible.

use glam::IVec2;

use crate::config::GameConfig;
use crate::draw::winat_in;
use crate::entity::monsters::wake_monster_in;
use crate::entity::player::MonsterFlags;
use crate::rnd::Random;
use crate::structure::Room;

use super::Dungeon;

impl Dungeon {
    /// Reset the live level in preparation for a fresh generation pass.
    fn reset_level(&self) {
        let depth = self.with_level_mut(|current| current.reset_for_new_level());

        self.player.remove_flag(MonsterFlags::HELD);
        self.record_max_depth(depth);

        self.monster_map.clear();
    }

    /// Free the monsters and floor items of the previous level.
    fn clear_previous_level_items(&self) {
        for id in self.monster_list.ids() {
            crate::entity::player::free_pack_id(id, self);
        }
        self.monster_list.clear();
        self.clear_items();
    }

    /// Wake monsters in a room when it becomes visible.
    pub fn door_open(&self, room: Option<usize>, random: &mut Random) {
        self.wake_room(room, random, |message| {
            crate::ui::output::msg_str(&message);
        });
    }

    pub(crate) fn wake_room(
        &self, room: Option<usize>, random: &mut Random, mut message: impl FnMut(String),
    ) {
        if self.with_level(|level| level.room_gone(room)) {
            return;
        }

        let (pos, size) = match self.with_level(|level| level.room_bounds(room)) {
            Some(b) => b,
            None => return,
        };
        let y_end = pos.y + size.y;
        let x_end = pos.x + size.x;
        for y in pos.y..y_end {
            for x in pos.x..x_end {
                if winat_in(self, y, x).is_ascii_uppercase() {
                    wake_monster_in(
                        y,
                        x,
                        random,
                        self,
                        &self.monster_info,
                        &mut message,
                    );
                }
            }
        }
    }

    /// Build and populate a fresh dungeon level at the current depth.
    pub fn new_level(&self) {
        self.new_level_with_random(&mut self.random.lock().unwrap());
    }

    pub(crate) fn new_level_with_random(&self, random: &mut Random) {
        self.reset_level();
        self.clear_previous_level_items();

        // Lay out and dig the rooms and passages for this level. A single
        // mutable borrow covers both passes (see `rebuild_rooms_and_passages`).
        let rooms = std::array::from_fn(|_| Room::new(IVec2::ZERO, IVec2::ZERO));
        let room_size = IVec2::new(GameConfig::SCREEN_COLS / 3, GameConfig::SCREEN_LINES / 3);
        self.with_level_mut(|current| {
            let _ = current.rebuild_rooms_and_passages(rooms, room_size, random);
        });

        self.bump_no_food();
        self.populate_level(random);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reset_level_clears_only_the_owning_players_held_flag() {
        let first = Dungeon::empty();
        let second = Dungeon::empty();
        first.player.add_flag(MonsterFlags::HELD);
        first.player.add_flag(MonsterFlags::BLIND);
        second.player.add_flag(MonsterFlags::HELD);

        first.reset_level();

        assert!(!first.player.has_flag(MonsterFlags::HELD));
        assert!(first.player.has_flag(MonsterFlags::BLIND));
        assert!(second.player.has_flag(MonsterFlags::HELD));
    }
}
