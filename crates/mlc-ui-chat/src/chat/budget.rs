//! The vertical budget of the chat: what each part of the column keeps when the pane is too short for all of them.
//!
//! From top to bottom the chat is the transcript, what waits for the owner (cards, permission requests, the workflow), what was
//! said about the last message (an error, the answer to a command, a hold, next steps) and the box with the files, the text
//! and the controls. While there is room, every part is as high as its content and the transcript takes the rest.
//!
//! In a shorter pane they give way in this order, each down to its floor: what waits and what was said ([`GIVES_WAY`]),
//! then the files and the text in the box. All of them scroll, so nothing gets out of reach. [`Floors::of`] hands the floors
//! out so that they never add up to more than the pane: that is what keeps the box, with its controls, inside it.

/// The floors where there is room for them. The transcript's is a share of the pane below 400 px.
const TRANSCRIPT: f32 = 120.;
const TRANSCRIPT_SHARE: f32 = 0.3;
/// A line of what was said. Every kind of it is higher than this.
const NOTES: f32 = 28.;
/// A row of file chips.
pub(super) const FILES: f32 = 34.;
/// In a pane without room for the floors above, each part keeps about a line.
const LINE: f32 = 22.;
const TRANSCRIPT_LINE: f32 = 30.;
/// How much sooner than the box the parts above it shrink (`flex_shrink`; the box has 1): in effect before it.
pub(super) const GIVES_WAY: f32 = 1000.;

/// The least height of each part of the column, in a pane of a given height.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(super) struct Floors {
    pub transcript: f32,
    pub waiting: f32,
    pub notes: f32,
    pub files: f32,
}

/// What the column holds besides the transcript and the text and controls of the box.
#[derive(Clone, Copy, Debug, Default, PartialEq)]
pub(super) struct Shown {
    /// The least height that says what waits, 0 when nothing does. Never more than what waits is high: a floor above the
    /// content would make the part higher than it is where there is room for all.
    pub waiting: f32,
    pub notes: bool,
    /// The files in the box, with this much space below them.
    pub files: Option<f32>,
}

impl Floors {
    /// The floors in a pane `height` px high whose box needs `card` px for its paddings, one line and the controls.
    pub(super) fn of(height: f32, card: f32, shown: Shown) -> Self {
        let room = (height - card - shown.files.unwrap_or(0.)).max(0.);
        let when = |shows: bool, floor: f32| if shows { floor } else { 0. };
        let wanted = Self {
            transcript: (height * TRANSCRIPT_SHARE).min(TRANSCRIPT),
            waiting: shown.waiting,
            notes: when(shown.notes, NOTES),
            files: when(shown.files.is_some(), FILES),
        };
        let least = Self {
            transcript: TRANSCRIPT_LINE.min(wanted.transcript),
            waiting: LINE.min(shown.waiting),
            notes: when(shown.notes, LINE),
            files: when(shown.files.is_some(), LINE),
        };
        let (most, line) = (wanted.sum(), least.sum());
        if room >= most {
            wanted
        } else if room >= line {
            // What is left after a line for each goes to those that want more, in proportion.
            let share = (room - line) / (most - line);
            least.zip(wanted, |least, wanted| least + (wanted - least) * share)
        } else {
            least.zip(least, |least, _| least * room / line)
        }
    }

    fn sum(&self) -> f32 { self.transcript + self.waiting + self.notes + self.files }

    fn zip(self, other: Self, f: impl Fn(f32, f32) -> f32) -> Self {
        Self {
            transcript: f(self.transcript, other.transcript),
            waiting: f(self.waiting, other.waiting),
            notes: f(self.notes, other.notes),
            files: f(self.files, other.files),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const ALL: Shown = Shown { waiting: 84., notes: true, files: Some(10.) };

    #[test]
    fn a_pane_with_room_keeps_every_floor_whole() {
        assert_eq!(Floors::of(700., 144., Shown::default()), Floors { transcript: 120., ..Default::default() });
        assert_eq!(Floors::of(700., 144., ALL), Floors { transcript: 120., waiting: 84., notes: NOTES, files: FILES });
        assert_eq!(Floors::of(400., 92., ALL).transcript, 120., "the transcript's own floor starts to shrink below 400 px");
        assert_eq!(Floors::of(300., 92., Shown::default()).transcript, 90.);
    }

    /// Whatever is shown, in a pane of any height: the floors and the box fit it, and nothing that is shown is left without
    /// a pixel while there is one to give.
    #[test]
    fn the_floors_always_fit_the_pane() {
        for height in (0..1000).map(|h| h as f32) {
            for card in [92., 144.] {
                for waiting in [0., 15., 40., 84.] {
                    for notes in [false, true] {
                        for files in [None, Some(10.)] {
                            let f = Floors::of(height, card, Shown { waiting, notes, files });
                            let room = (height - card - files.unwrap_or(0.)).max(0.);
                            assert!(f.sum() <= room + 0.01, "{height}: {f:?} in {room}");
                            assert!(room == 0. || f.transcript > 0. && (waiting == 0. || f.waiting > 0.) && (!notes || f.notes > 0.), "{height}: {f:?}");
                            assert!(f.transcript <= TRANSCRIPT && f.waiting <= waiting && f.notes <= NOTES && f.files <= FILES);
                        }
                    }
                }
            }
        }
    }

    #[test]
    fn a_short_pane_shares_what_the_box_leaves() {
        // The smallest pane of the dock (320 px with its header): the box and everything else at once.
        let f = Floors::of(270., 92., ALL);
        assert!((f.sum() - 168.).abs() < 0.01, "{f:?}");
        assert!(f.transcript > 50. && f.waiting > 50. && f.notes > 24. && f.files > 26., "{f:?}");
        // Lower than the dock ever makes it: still a line of each.
        let f = Floors::of(200., 92., ALL);
        assert!(f.transcript >= 30. && f.waiting >= 22. && f.notes >= 22. && f.files >= 22., "{f:?}");
    }
}
