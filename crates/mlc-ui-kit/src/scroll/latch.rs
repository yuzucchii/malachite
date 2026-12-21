//! The pure half of scroll arbitration: which container owns the scroll gesture that is under way.
//!
//! No GPUI in here. Time is a [`Duration`] on any monotonic clock (the wiring uses the executor clock, so tests
//! drive it with the virtual one), a container is identified by a key `K`, and every fact the decision needs is
//! passed in as a plain value. That keeps the rules testable without a window, including a property test over
//! random event sequences ([`tests`]).
//!
//! # The rules
//!
//! One wheel / trackpad event reaches the containers under the pointer from the innermost to the outermost.
//! Each of them is asked, in that order, through [`ScrollLatch::arbitrate`], and answers [`Verdict::Consume`]
//! (the event stops here), [`Verdict::Pass`] (the next container out is asked) or [`Verdict::Refuse`]:
//!
//! 1. a container that moved for this very event consumes it, and becomes the *owner* of the gesture;
//! 2. the owner keeps consuming the events that follow, even when it cannot move any more (it is at its limit),
//!    as long as the pointer is still over it. This is what keeps the momentum of a trackpad flick from leaking
//!    into the parent when the inner container hits its end ("scroll latching");
//! 3. everything else passes the event outward (an inner container that cannot move chains to its parent);
//! 4. a container that moves while another one owns the gesture **and the pointer has not moved** is refused: the
//!    page scrolled and the container now happens to be under the pointer, which is not the user retargeting the
//!    gesture. It must not take the rest of a flick away from the page, so its move is undone (when it can be) and
//!    the event goes on to the owner. A pointer that did move (more than [`POINTER_SLACK`]) hands the gesture over.
//!
//! The latch is released:
//!
//! * (a) after [`LATCH_GAP`] without an event handled by the owner ([`ScrollLatch::arbitrate`] and
//!   [`ScrollLatch::begin`] both check it from the clock they are given);
//! * (b) when a new gesture starts ([`GesturePhase::Started`]) or one is cancelled
//!   ([`GesturePhase::Cancelled`], no momentum follows a cancel);
//! * (c) when an event arrives that is not over the owner any more (the owner is asked, finds the pointer
//!   elsewhere and lets go).
//!
//! It is **not** released by [`GesturePhase::Ended`]: macOS delivers the momentum events after the `Ended` of the
//! finger, and those are exactly the events that must not leak.
//!
//! # The invariant: a latch never outlives [`LATCH_GAP`] of silence
//!
//! A latch that sticks is a scroll trap: the page would stop scrolling under the pointer with no way out. So the
//! machine never trusts its own state without the clock: every decision first drops an owner whose last handled
//! event is [`LATCH_GAP`] or more in the past. There is no timer and no other way in which a latch can survive, so
//! the invariant holds by construction, and `tests::no_latch_survives_a_silence_of_latch_gap` checks it over
//! hundreds of thousands of random events.

use std::time::Duration;

/// How long the owner of a scroll gesture keeps swallowing scroll events after the last one it handled.
///
/// Why 180 ms (typical figures; nothing here could be measured on a real trackpad, so this is the constant to tune
/// first if scrolling feels wrong):
///
/// * Everything that belongs to one gesture arrives much faster. A trackpad (and its momentum) delivers an
///   event per display frame (8-17 ms), a freely spun wheel one every 5-30 ms, and macOS starts the momentum
///   within a few tens of milliseconds after the finger lifts. 180 ms is more than ten display frames, so a
///   frame that takes long (a busy layout) does not cut a gesture in two.
/// * A deliberate wheel click, one notch at a time, comes 150-400 ms apart. Those are separate gestures and
///   must chain to the parent at the limit: the latch must not hold the parent hostage between two clicks.
/// * Browsers hold the target of a wheel gesture for much longer (several hundred milliseconds, up to over a
///   second, from memory: not measured here) and get complaints for it ("the page stops scrolling when I reach an
///   embedded box"). A short gap errs on the side of never trapping.
///
/// A new trackpad gesture does not wait for the gap at all: its `Started` phase releases the latch at once.
pub const LATCH_GAP: Duration = Duration::from_millis(180);

/// How far the pointer may drift between two events of one gesture and still count as parked, in pixels. A mouse
/// held still by hand jitters by a pixel or two; a deliberate move onto something else is far more.
pub const POINTER_SLACK: f32 = 4.0;

/// Where the pointer was, in window pixels.
pub type Pointer = (f32, f32);

/// The phase of a scroll gesture, as far as the latch cares. Mirrors `gpui::TouchPhase`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum GesturePhase {
    /// The first event of a new gesture (fingers down on the trackpad, a touch pan beginning).
    Started,
    /// Any event inside a gesture, including momentum events and every event of a notched mouse wheel.
    Moved,
    /// The fingers lifted. Momentum events may follow: this does **not** release the latch.
    Ended,
    /// The platform took the gesture away. No momentum follows.
    Cancelled,
}

/// What a container does with the event it was asked about.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Verdict {
    /// The event ends here: no container further out may see it.
    Consume,
    /// This container does not want the event: ask the next one out.
    Pass,
    /// This container moved, but the gesture belongs to another one and the pointer has not moved: undo the move
    /// if it can be undone, and ask the next one out (the owner).
    Refuse,
}

#[derive(Clone, Debug)]
struct Owner<K> {
    key: K,
    /// When the owner last handled (consumed or swallowed) an event.
    last: Duration,
    /// Where the pointer was then.
    at: Pointer,
}

/// Who owns the scroll gesture that is under way. One per window.
#[derive(Clone, Debug)]
pub struct ScrollLatch<K> {
    owner: Option<Owner<K>>,
}

impl<K> Default for ScrollLatch<K> {
    fn default() -> Self {
        Self { owner: None }
    }
}

impl<K: Clone + PartialEq> ScrollLatch<K> {
    pub fn new() -> Self {
        Self::default()
    }

    /// The start of an event, before any container is asked (the capture phase). Applies the time limit and the
    /// gesture phase: [`GesturePhase::Started`] and [`GesturePhase::Cancelled`] release the latch.
    /// Idempotent: every container may call it for the same event.
    pub fn begin(&mut self, now: Duration, phase: GesturePhase) {
        self.expire(now);
        if matches!(phase, GesturePhase::Started | GesturePhase::Cancelled) {
            self.owner = None;
        }
    }

    /// Asks one container whether it takes the event. Containers are asked innermost first, and the first
    /// [`Verdict::Consume`] ends the event.
    ///
    /// * `moved`: the container's scroll position changed *for this event* (measured, not predicted).
    /// * `over`: the pointer is over the container and not hidden from it by something in front.
    /// * `pointer`: where the pointer is.
    pub fn arbitrate(&mut self, now: Duration, key: &K, moved: bool, over: bool, pointer: Pointer) -> Verdict {
        self.expire(now);
        let owns = self.owner.as_ref().is_some_and(|owner| owner.key == *key);
        if !over {
            // (c) The pointer left the owner. A container that moved without the pointer over it (a position
            // changed by some unrelated handler) is not an owner either: only what the pointer is over scrolls.
            if owns {
                self.owner = None;
            }
            return Verdict::Pass;
        }
        if owns {
            self.owner = Some(Owner { key: key.clone(), last: now, at: pointer });
            return Verdict::Consume;
        }
        if !moved {
            return Verdict::Pass;
        }
        if self.owner.as_ref().is_some_and(|owner| parked(owner.at, pointer)) {
            // The page moved under a pointer that did not: not a new gesture, not this container's.
            return Verdict::Refuse;
        }
        self.owner = Some(Owner { key: key.clone(), last: now, at: pointer });
        Verdict::Consume
    }

    /// The container that holds the latch at `now`, if the latch is still alive.
    pub fn owner(&self, now: Duration) -> Option<&K> {
        self.owner.as_ref().filter(|owner| Self::alive(owner, now)).map(|owner| &owner.key)
    }

    /// Whether `key` holds the latch at `now`.
    pub fn is_owner(&self, now: Duration, key: &K) -> bool {
        self.owner(now) == Some(key)
    }

    /// Nothing is latched (not even an expired owner that has not been cleaned up yet): the caller may drop
    /// the whole latch.
    pub fn is_idle(&self) -> bool {
        self.owner.is_none()
    }

    fn alive(owner: &Owner<K>, now: Duration) -> bool {
        // A clock that steps back (it should not) counts as "just now", never as "very long ago".
        now.saturating_sub(owner.last) < LATCH_GAP
    }

    fn expire(&mut self, now: Duration) {
        if self.owner.as_ref().is_some_and(|owner| !Self::alive(owner, now)) {
            self.owner = None;
        }
    }
}

/// Whether the pointer is where it was, give or take the jitter of a hand.
fn parked(a: Pointer, b: Pointer) -> bool {
    (a.0 - b.0).abs() <= POINTER_SLACK && (a.1 - b.1).abs() <= POINTER_SLACK
}

#[cfg(test)]
mod tests {
    use super::*;

    const MS: fn(u64) -> Duration = Duration::from_millis;
    /// A pointer that stays where it is.
    const HERE: Pointer = (100., 100.);

    fn latch() -> ScrollLatch<u32> {
        ScrollLatch::new()
    }

    /// `arbitrate` with the pointer parked at `HERE`.
    fn ask(l: &mut ScrollLatch<u32>, t: Duration, key: u32, moved: bool, over: bool) -> Verdict {
        l.arbitrate(t, &key, moved, over, HERE)
    }

    #[test]
    fn the_innermost_container_that_moved_consumes_and_takes_the_latch() {
        let mut l = latch();
        assert_eq!(ask(&mut l, MS(0), 1, true, true), Verdict::Consume);
        assert!(l.is_owner(MS(0), &1));
        // The same event never reaches the outer container (the wiring stops after a Consume). A later event, with
        // the pointer elsewhere, that moves the outer container only takes the latch over.
        assert_eq!(l.arbitrate(MS(10), &2, true, true, (300., 300.)), Verdict::Consume);
        assert!(l.is_owner(MS(10), &2));
        assert!(!l.is_owner(MS(10), &1));
    }

    #[test]
    fn a_container_that_cannot_move_passes_the_event_outward() {
        let mut l = latch();
        assert_eq!(ask(&mut l, MS(0), 1, false, true), Verdict::Pass);
        assert!(l.is_idle());
        assert_eq!(ask(&mut l, MS(1), 2, true, true), Verdict::Consume);
    }

    #[test]
    fn the_owner_swallows_at_its_limit_while_the_gesture_goes_on() {
        let mut l = latch();
        ask(&mut l, MS(0), 1, true, true);
        // Each swallowed event renews the latch, so a momentum tail of any length never leaks.
        for t in (10..3000).step_by(10) {
            assert_eq!(ask(&mut l, MS(t), 1, false, true), Verdict::Consume, "t={t}");
        }
        // Others still pass while somebody else owns it.
        assert_eq!(ask(&mut l, MS(3005), 2, false, true), Verdict::Pass);
    }

    #[test]
    fn silence_of_the_gap_releases_the_latch_and_less_does_not() {
        let mut l = latch();
        ask(&mut l, MS(1000), 1, true, true);
        let just_under = MS(1000) + LATCH_GAP - MS(1);
        assert!(l.is_owner(just_under, &1));
        assert_eq!(ask(&mut l, just_under, 1, false, true), Verdict::Consume);

        let mut l = latch();
        ask(&mut l, MS(1000), 1, true, true);
        let exactly = MS(1000) + LATCH_GAP;
        assert!(!l.is_owner(exactly, &1), "alive only while strictly younger than the gap");
        assert_eq!(ask(&mut l, exactly, 1, false, true), Verdict::Pass);
        assert!(l.is_idle());
    }

    #[test]
    fn a_new_gesture_releases_at_once_and_so_does_a_cancel_but_not_the_end() {
        for (phase, released) in [
            (GesturePhase::Started, true),
            (GesturePhase::Cancelled, true),
            (GesturePhase::Ended, false),
            (GesturePhase::Moved, false),
        ] {
            let mut l = latch();
            ask(&mut l, MS(0), 1, true, true);
            l.begin(MS(5), phase);
            assert_eq!(l.is_owner(MS(5), &1), !released, "{phase:?}");
            let expected = if released { Verdict::Pass } else { Verdict::Consume };
            assert_eq!(ask(&mut l, MS(6), 1, false, true), expected, "{phase:?}");
        }
    }

    #[test]
    fn ended_events_are_swallowed_like_any_other_and_the_momentum_after_them_too() {
        let mut l = latch();
        ask(&mut l, MS(0), 1, true, true);
        l.begin(MS(16), GesturePhase::Ended);
        assert_eq!(ask(&mut l, MS(16), 1, false, true), Verdict::Consume);
        l.begin(MS(40), GesturePhase::Moved);
        assert_eq!(ask(&mut l, MS(40), 1, false, true), Verdict::Consume, "momentum after Ended");
    }

    #[test]
    fn the_owner_lets_go_when_the_pointer_is_elsewhere() {
        let mut l = latch();
        ask(&mut l, MS(0), 1, true, true);
        assert_eq!(ask(&mut l, MS(10), 1, false, false), Verdict::Pass);
        assert!(l.is_idle());
        // ...and does not take it back by being under the pointer again without moving.
        assert_eq!(ask(&mut l, MS(20), 1, false, true), Verdict::Pass);
    }

    #[test]
    fn a_container_that_moved_without_the_pointer_over_it_neither_consumes_nor_latches() {
        let mut l = latch();
        assert_eq!(ask(&mut l, MS(0), 1, true, false), Verdict::Pass);
        assert!(l.is_idle());
    }

    #[test]
    fn a_pointer_that_moves_onto_another_container_hands_the_gesture_over() {
        let mut l = latch();
        l.arbitrate(MS(0), &1, true, true, (20., 50.));
        // The pointer is now over container 2, far from where it was: 2 moves and takes it, 1 (asked later, if at
        // all) lets go.
        assert_eq!(l.arbitrate(MS(10), &2, true, true, (200., 50.)), Verdict::Consume);
        assert_eq!(l.arbitrate(MS(11), &1, false, false, (200., 50.)), Verdict::Pass);
        assert!(l.is_owner(MS(11), &2));
    }

    #[test]
    fn a_container_that_scrolls_under_a_parked_pointer_is_refused_and_the_owner_keeps_the_gesture() {
        let mut l = latch();
        // The page owns a flick; the pointer is parked.
        assert_eq!(ask(&mut l, MS(0), 1, true, true), Verdict::Consume);
        // The page moved, a box slid under the pointer and its own listener moved it: refused.
        assert_eq!(ask(&mut l, MS(16), 2, true, true), Verdict::Refuse);
        // The page (asked next) consumes and renews.
        assert_eq!(ask(&mut l, MS(16), 1, true, true), Verdict::Consume);
        assert!(l.is_owner(MS(16), &1));
        // A refusal never renews the latch by itself.
        let mut l = latch();
        ask(&mut l, MS(0), 1, true, true);
        assert_eq!(ask(&mut l, MS(100), 2, true, true), Verdict::Refuse);
        assert!(!l.is_owner(MS(180), &1), "only the owner's own events keep the latch alive");
    }

    #[test]
    fn jitter_within_the_slack_is_parked_and_a_real_move_is_not() {
        for (dx, dy, refused) in [
            (0., 0., true),
            (POINTER_SLACK, 0., true),
            (0., -POINTER_SLACK, true),
            (POINTER_SLACK + 0.5, 0., false),
            (0., POINTER_SLACK + 0.5, false),
            (30., 30., false),
        ] {
            let mut l = latch();
            l.arbitrate(MS(0), &1, true, true, HERE);
            let verdict = l.arbitrate(MS(10), &2, true, true, (HERE.0 + dx, HERE.1 + dy));
            assert_eq!(verdict, if refused { Verdict::Refuse } else { Verdict::Consume }, "moved by ({dx}, {dy})");
        }
    }

    #[test]
    fn a_refusal_needs_a_live_owner() {
        // After the gap, a new gesture: the box under the pointer takes it.
        let mut l = latch();
        ask(&mut l, MS(0), 1, true, true);
        assert_eq!(ask(&mut l, LATCH_GAP, 2, true, true), Verdict::Consume);
        // After a new gesture started.
        let mut l = latch();
        ask(&mut l, MS(0), 1, true, true);
        l.begin(MS(5), GesturePhase::Started);
        assert_eq!(ask(&mut l, MS(5), 2, true, true), Verdict::Consume);
    }

    #[test]
    fn a_clock_that_steps_back_never_extends_a_latch_beyond_the_gap_it_would_have_had() {
        let mut l = latch();
        ask(&mut l, MS(1000), 1, true, true);
        // Earlier than the last event: "just now", still alive; and the gap is counted from the new time.
        assert_eq!(ask(&mut l, MS(900), 1, false, true), Verdict::Consume);
        assert!(!l.is_owner(MS(900) + LATCH_GAP, &1));
    }

    // ── The invariant, against a model, over random event streams ───────────────────────────────────────────

    /// Small deterministic generator (xorshift64*): no dependency, same sequence on every run.
    struct Rng(u64);
    impl Rng {
        fn next(&mut self) -> u64 {
            self.0 ^= self.0 >> 12;
            self.0 ^= self.0 << 25;
            self.0 ^= self.0 >> 27;
            self.0.wrapping_mul(0x2545_F491_4F6C_DD1D)
        }
        fn below(&mut self, n: u64) -> u64 {
            self.next() % n
        }
        fn chance(&mut self, percent: u64) -> bool {
            self.below(100) < percent
        }
    }

    fn random_phase(rng: &mut Rng) -> GesturePhase {
        match rng.below(20) {
            0 => GesturePhase::Started,
            1 => GesturePhase::Cancelled,
            2 | 3 => GesturePhase::Ended,
            _ => GesturePhase::Moved,
        }
    }

    /// An independent, deliberately naive model of the rules: it keeps the history of handled events instead of a
    /// state, and answers from the last one.
    #[derive(Default)]
    struct Model {
        /// (time, key, pointer) of every event a container handled, oldest first, since the last release.
        handled: Vec<(Duration, u32, Pointer)>,
    }

    impl Model {
        fn owner(&self, now: Duration) -> Option<(u32, Pointer)> {
            let &(t, key, at) = self.handled.last()?;
            (now.saturating_sub(t) < LATCH_GAP).then_some((key, at))
        }

        fn verdict(&self, now: Duration, key: u32, moved: bool, over: bool, pointer: Pointer) -> Verdict {
            let owner = self.owner(now);
            let owns = owner.is_some_and(|(k, _)| k == key);
            if !over {
                return Verdict::Pass;
            }
            if owns {
                return Verdict::Consume;
            }
            if !moved {
                return Verdict::Pass;
            }
            match owner {
                Some((_, at)) if (at.0 - pointer.0).abs() <= POINTER_SLACK && (at.1 - pointer.1).abs() <= POINTER_SLACK => Verdict::Refuse,
                _ => Verdict::Consume,
            }
        }
    }

    #[test]
    fn no_latch_survives_a_silence_of_latch_gap() {
        let mut rng = Rng(0x9E37_79B9_7F4A_7C15);
        let (mut consumed, mut refused) = (0u64, 0u64);
        for _ in 0..400 {
            let mut l = latch();
            let mut model = Model::default();
            let mut now = Duration::ZERO;
            let mut pointer: Pointer = (100., 100.);
            for _ in 0..600 {
                // Mostly frame-sized steps, now and then a pause around the gap, rarely a long one.
                let step = match rng.below(100) {
                    0..=79 => rng.below(40),
                    80..=94 => rng.below(2 * LATCH_GAP.as_millis() as u64),
                    95..=97 => LATCH_GAP.as_millis() as u64 + rng.below(3) - 1,
                    _ => 2000 + rng.below(8000),
                };
                now += MS(step);
                // The pointer mostly stays, sometimes jitters, sometimes jumps.
                pointer = match rng.below(10) {
                    0..=5 => pointer,
                    6..=7 => (pointer.0 + rng.below(9) as f32 - 4., pointer.1 + rng.below(9) as f32 - 4.),
                    _ => (rng.below(400) as f32, rng.below(400) as f32),
                };
                let phase = random_phase(&mut rng);
                l.begin(now, phase);
                if matches!(phase, GesturePhase::Started | GesturePhase::Cancelled) {
                    model.handled.clear();
                }
                // Up to three containers are asked, innermost first, like a nested pointer position.
                let depth = 1 + rng.below(3) as u32;
                for key in 1..=depth {
                    let moved = rng.chance(25);
                    let over = rng.chance(85);
                    let owner_before = model.owner(now);
                    let expected = model.verdict(now, key, moved, over, pointer);
                    let verdict = l.arbitrate(now, &key, moved, over, pointer);
                    assert_eq!(verdict, expected, "t={now:?} key={key} moved={moved} over={over} owner={owner_before:?} at={pointer:?}");
                    if !over && owner_before.is_some_and(|(k, _)| k == key) {
                        model.handled.clear();
                    }
                    match verdict {
                        Verdict::Consume => {
                            model.handled.push((now, key, pointer));
                            consumed += 1;
                            break;
                        }
                        Verdict::Refuse => refused += 1,
                        Verdict::Pass => {}
                    }
                }
                // The invariant itself, asked at a time that is a full gap after the last handled event.
                if let Some(&(t, _, _)) = model.handled.last() {
                    assert!(l.owner(t + LATCH_GAP).is_none(), "a latch outlived {LATCH_GAP:?} of silence");
                    assert!(l.owner(t + LATCH_GAP + MS(1)).is_none());
                    assert!(l.owner(t + LATCH_GAP + MS(10_000)).is_none());
                }
                assert_eq!(l.owner(now).copied(), model.owner(now).map(|(k, _)| k));
            }
        }
        assert!(consumed > 10_000, "the generator should exercise the machine: {consumed} consumed events");
        assert!(refused > 500, "and the refusals: {refused}");
    }

    #[test]
    fn a_latch_is_dead_after_the_gap_whatever_happened_before() {
        let mut rng = Rng(42);
        for _ in 0..2000 {
            let mut l = latch();
            let mut now = Duration::ZERO;
            for _ in 0..50 {
                now += MS(rng.below(300));
                let phase = random_phase(&mut rng);
                l.begin(now, phase);
                let pointer = (rng.below(300) as f32, rng.below(300) as f32);
                l.arbitrate(now, &(rng.below(4) as u32), rng.chance(50), rng.chance(90), pointer);
            }
            // After a full gap of silence nothing is latched, for any asker, wherever the pointer is.
            let later = now + LATCH_GAP;
            for key in 0..4 {
                assert!(!l.is_owner(later, &key));
                assert_eq!(l.clone().arbitrate(later, &key, false, true, HERE), Verdict::Pass);
                assert_eq!(l.clone().arbitrate(later, &key, true, true, HERE), Verdict::Consume, "no refusal without an owner");
            }
        }
    }
}
