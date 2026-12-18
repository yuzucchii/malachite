//! Session-only navigation between recently selected channels and posts.
use super::MalachiteRoot;
use gpui::{App, Context, Window};
use mlc_protocol::Room;

const LIMIT: usize = 50;

#[derive(Default)]
pub(super) struct History {
    rooms: Vec<Room>,
    cursor: usize,
}

impl History {
    pub(super) fn visit(&mut self, room: Room) {
        if self.rooms.get(self.cursor) == Some(&room) {
            return;
        }
        self.rooms.truncate(self.cursor + 1);
        if self.rooms.len() == LIMIT {
            self.rooms.remove(0);
        }
        self.cursor = self.rooms.len();
        self.rooms.push(room);
    }

    fn find(&self, forward: bool, valid: impl Fn(Room) -> bool) -> Option<(usize, Room)> {
        let current = self.rooms.get(self.cursor)?;
        let eligible = |&(_, r): &(usize, &Room)| r != current && valid(*r);
        let mut entries = self.rooms.iter().enumerate();
        let (index, room) = if forward {
            entries.skip(self.cursor + 1).find(eligible)
        } else {
            entries.by_ref().take(self.cursor).rev().find(eligible)
        }?;
        Some((index, *room))
    }
}

impl MalachiteRoot {
    /// The room Back (`forward == false`) or Forward would select, skipping
    /// channels and posts deleted since.
    pub(super) fn destination(&self, forward: bool, cx: &App) -> Option<(usize, Room)> {
        let s = self.store.read(cx);
        self.history.find(forward, |room| {
            s.channel(room.channel).is_some() && room.thread.is_none_or(|id| s.thread(room.channel, id).is_some())
        })
    }

    /// Go back or forward in the room history. Selecting another room emits
    /// `SelectionChanged`, whose subscriber (`MalachiteRoot::new`) reveals it
    /// and calls `visit`, which ignores the room the cursor is already on. A
    /// room that is already selected emits nothing, so it is revealed here.
    pub fn navigate(&mut self, forward: bool, window: &mut Window, cx: &mut Context<Self>) {
        if let Some((index, room)) = self.destination(forward, cx) {
            self.history.cursor = index;
            let already_selected = self.store.read(cx).selected_room == Some(room);
            if already_selected {
                self.reveal_room(room, window, cx);
            } else {
                self.store.update(cx, |s, cx| s.select_room(Some(room), cx));
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    fn room() -> Room {
        Room::channel(mlc_protocol::ChannelId::new())
    }
    #[test]
    fn skips_deleted_posts_and_discards_forward_branch_on_new_visit() {
        let mut h = History::default();
        let [a, b, c, d] = [room(), room(), room(), room()];
        for r in [a, b, c, c] {
            h.visit(r)
        }
        assert_eq!(h.rooms.len(), 3);
        h.cursor = h.find(false, |r| r != b).unwrap().0;
        h.visit(a);
        assert_eq!(h.find(true, |r| r != b), Some((2, c)));
        h.visit(d);
        assert_eq!(h.rooms, vec![a, d]);
        assert_eq!(h.find(true, |_| true), None);
    }
    #[test]
    fn navigation_is_bounded() {
        let mut h = History::default();
        let first = room();
        h.visit(first);
        for _ in 0..LIMIT {
            h.visit(room())
        }
        assert_eq!(h.rooms.len(), LIMIT);
        assert!(!h.rooms.contains(&first));
        assert_eq!(h.cursor, LIMIT - 1);
    }
}
