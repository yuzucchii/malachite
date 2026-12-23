//! What the merge screen is doing: the files, what was chosen in them, where the person is, and what a key does.
//! Nothing here draws, waits or talks to mlcd; a key that needs that answers with an [`Act`].

use super::markers::{self, Edited, Marked};
use mlc_protocol::{CandidateKind, ChangesetId, CandidateSide, ConflictChoice, ConflictPart, ConflictParts, FileChange, PartPick};

/// One side of a conflicted file.
#[derive(Clone, Debug, PartialEq)]
pub struct Side {
    /// "main", "agent/ann-1a2b", or "a change of Ann".
    pub branch: String,
    /// Who made it, when and why: "Ann, 5m ago: Add the API". Empty when that is not known.
    pub change: String,
    pub id: Option<ChangesetId>,
    pub kind: CandidateKind,
    /// Of a file that goes as a whole: its size, and its text when it is one (`cut`: only the beginning).
    pub size: u64,
    pub text: Option<String>,
    pub cut: bool,
}

/// A decision on a file as a whole.
#[derive(Clone, Debug, PartialEq)]
pub enum Whole {
    Side(CandidateSide),
    /// Written by the person in the editor.
    Own(String),
    /// Contents put together earlier or by somebody else; mlcd has them.
    Earlier,
}

#[derive(Clone, Debug, PartialEq)]
pub struct File {
    pub parts: ConflictParts,
    pub current: Side,
    pub incoming: Side,
    pub whole: Option<Whole>,
}

impl File {
    pub fn path(&self) -> &str { &self.parts.path }

    /// It is settled conflict by conflict; else as a whole.
    pub fn by_lines(&self) -> bool { self.parts.whole.is_none() && self.parts.conflicts() > 0 }

    /// How many places ask for a choice.
    pub fn stops(&self) -> usize { if self.by_lines() { self.parts.conflicts() } else { 1 } }

    fn chosen(&self, k: usize) -> bool { self.whole.is_some() || self.parts.picks.get(k).is_some_and(Option::is_some) }

    pub fn is_decided(&self) -> bool { !self.parts.to_agent && (0..self.stops()).all(|k| self.chosen(k)) }

    /// What mlcd is told about it.
    pub fn choice(&self) -> ConflictChoice {
        match &self.whole {
            _ if self.parts.to_agent => ConflictChoice::ToAgent,
            Some(Whole::Side(side)) => ConflictChoice::Side { side: *side },
            Some(Whole::Own(text)) => ConflictChoice::Combined { text: text.clone() },
            _ if self.parts.picks.iter().any(Option::is_some) => ConflictChoice::Draft { picks: self.parts.picks.clone() },
            _ => ConflictChoice::Undecided,
        }
    }

    /// The same question: a choice made in the one means the same in the other.
    fn asks_like(&self, other: &File) -> bool {
        let side = |a: &Side, b: &Side| a.id == b.id && a.kind == b.kind;
        self.parts.parts == other.parts.parts && self.parts.whole == other.parts.whole && side(&self.current, &other.current) && side(&self.incoming, &other.incoming)
    }

    /// The conflict with number `k`.
    pub fn conflict(&self, k: usize) -> Option<(usize, &ConflictPart)> {
        self.parts.parts.iter().enumerate().filter(|(_, p)| matches!(p, ConflictPart::Conflict { .. })).nth(k)
    }

    /// The editor can open it.
    pub fn is_editable(&self) -> bool { self.by_lines() || matches!(self.whole, Some(Whole::Own(_))) || self.one_text().is_some() }

    /// The text the editor gets when the file goes as a whole.
    fn one_text(&self) -> Option<&str> {
        [&self.incoming, &self.current].into_iter().filter(|s| !s.cut).find_map(|s| s.text.as_deref())
    }
}

/// A place that asks for a choice: a conflict of a file, or a file.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Stop {
    pub file: usize,
    pub conflict: usize,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Key {
    Char(char),
    Enter,
    Esc,
    Up,
    Down,
    PageUp,
    PageDown,
    Left,
    Right,
    /// The terminal is gone, or Ctrl-C and Ctrl-D.
    Quit,
}

/// What the screen shows.
#[derive(Clone, Debug, PartialEq)]
pub enum Mode {
    Conflict,
    Help,
    /// `f` was pressed: which side?
    WholeFile,
    /// Everything is chosen: what comes out, and one question.
    Result(Vec<FileChange>),
    /// The edited text cannot be taken as it is.
    BadEdit { why: String, text: String, then: Option<Box<Edited>> },
}

/// What has to happen after a key.
#[derive(Clone, Debug, PartialEq)]
pub enum Act {
    Nothing,
    /// Tell mlcd about this file.
    Save(usize),
    /// Open the editor with this text at this line.
    Edit { text: String, line: usize },
    /// Fetch the result and show it ([`Session::show_result`]).
    Result,
    /// The answer to the one question was yes: land it, or hand the rest to the agent.
    Finish,
    Leave,
}

#[derive(Clone, Debug)]
pub struct Session {
    pub into: String,
    pub from: String,
    pub files: Vec<File>,
    pub at: Stop,
    pub mode: Mode,
    /// First line shown of what does not fit on the screen.
    pub scroll: usize,
    /// One line about the last key.
    pub note: Option<String>,
    /// The agent a file can be left to.
    pub agent: Option<String>,
    /// How many files come in without anybody's choice.
    pub others: usize,
    /// Where choices were made, in order (`u` goes back along it).
    made: Vec<Stop>,
    /// What the open editor was given, when the file has lines to choose from.
    marked: Option<Marked>,
}

pub fn plural(n: usize, one: &str) -> String { if n == 1 { format!("1 {one}") } else { format!("{n} {one}s") } }

impl Session {
    pub fn new(into: String, from: String, files: Vec<File>, agent: Option<String>, others: usize) -> Session {
        let mut s = Session { into, from, files, at: Stop { file: 0, conflict: 0 }, mode: Mode::Conflict, scroll: 0, note: None, agent, others, made: vec![], marked: None };
        let first = s.stops().find(|x| s.is_open(*x));
        s.at = first.unwrap_or(s.at);
        s
    }

    fn stops(&self) -> impl Iterator<Item = Stop> + '_ {
        self.files.iter().enumerate().flat_map(|(file, f)| (0..f.stops()).map(move |conflict| Stop { file, conflict }))
    }

    pub fn file(&self) -> &File { &self.files[self.at.file] }

    /// Nobody has said what becomes of it.
    pub fn is_open(&self, s: Stop) -> bool { !self.files[s.file].parts.to_agent && !self.files[s.file].chosen(s.conflict) }

    pub fn open(&self) -> usize { self.stops().filter(|s| self.is_open(*s)).count() }

    pub fn total(&self) -> usize { self.stops().count() }

    /// Files left to the agent.
    pub fn to_agent(&self) -> impl Iterator<Item = &File> { self.files.iter().filter(|f| f.parts.to_agent) }

    fn go(&mut self, to: Stop) {
        self.at = to;
        self.scroll = 0;
    }

    /// The next place that is open, from here on and then from the top.
    fn next_open(&self) -> Option<Stop> {
        let all: Vec<Stop> = self.stops().collect();
        let here = all.iter().position(|s| *s == self.at).unwrap_or(0);
        all[here..].iter().chain(&all[..here]).copied().find(|s| self.is_open(*s))
    }

    /// After a choice was saved: on to the next open one, or to the result.
    pub fn go_on(&mut self) -> Act {
        match self.next_open() {
            Some(s) => {
                self.go(s);
                Act::Nothing
            }
            None => Act::Result,
        }
    }

    pub fn show_result(&mut self, changes: Vec<FileChange>) {
        (self.mode, self.scroll) = (Mode::Result(changes), 0);
    }

    /// The merge as it is now, after its target moved under it.
    pub fn renew(&mut self, files: Vec<File>, note: String) {
        *self = Session::new(self.into.clone(), self.from.clone(), files, self.agent.clone(), self.others);
        self.note = Some(note);
    }

    /// The merge was made again while the screen was open, and this one is gone. `unsaved`: the file with a choice that did
    /// not reach mlcd. It is made again in the new merge ([`Act::Save`]) if the file asks the same there.
    pub fn again(&mut self, files: Vec<File>, unsaved: Option<usize>) -> Act {
        let old = unsaved.map(|i| self.files.swap_remove(i));
        self.renew(files, "The merge was made again meanwhile. Your choices on files that did not change are kept.".into());
        let Some(old) = old else { return Act::Nothing };
        match self.files.iter().position(|f| f.asks_like(&old)) {
            Some(i) => {
                let new = &mut self.files[i];
                (new.parts.picks, new.parts.to_agent, new.whole) = (old.parts.picks, old.parts.to_agent, old.whole);
                self.go(Stop { file: i, conflict: 0 });
                Act::Save(i)
            }
            None => self.say(format!("The merge was made again meanwhile, and {} is different in it: your last choice there is not taken over.", old.path())),
        }
    }

    fn say(&mut self, note: impl Into<String>) -> Act {
        self.note = Some(note.into());
        Act::Nothing
    }

    fn choose_whole(&mut self, whole: Whole) -> Act {
        let f = &mut self.files[self.at.file];
        f.parts.to_agent = false;
        f.whole = Some(whole);
        self.made.push(self.at);
        Act::Save(self.at.file)
    }

    fn choose(&mut self, pick: PartPick) -> Act {
        if self.file().by_lines() {
            let k = self.at.conflict;
            let f = &mut self.files[self.at.file];
            f.parts.to_agent = false;
            // A choice at one conflict means that the file is no longer taken as a whole.
            f.whole = None;
            f.parts.picks[k] = Some(pick);
            self.made.push(self.at);
            return Act::Save(self.at.file);
        }
        match pick {
            PartPick::Ours => self.choose_whole(Whole::Side(CandidateSide::Ours)),
            PartPick::Theirs => self.choose_whole(Whole::Side(CandidateSide::Theirs)),
            _ => self.say("This file has no lines to put together: press c or i."),
        }
    }

    /// Take back the choice shown, or the last one made.
    fn undo(&mut self) -> Act {
        let has = |s: &Session, at: Stop| !s.is_open(at);
        if !has(self, self.at) {
            while let Some(last) = self.made.pop() {
                if has(self, last) {
                    self.go(last);
                    break;
                }
            }
            if !has(self, self.at) {
                return self.say("There is no choice to undo.");
            }
        }
        let k = self.at.conflict;
        let f = &mut self.files[self.at.file];
        if f.parts.to_agent {
            f.parts.to_agent = false;
        } else if f.whole.take().is_none()
            && let Some(p) = f.parts.picks.get_mut(k)
        {
            *p = None;
        }
        self.mode = Mode::Conflict;
        self.note = Some("Undone.".into());
        Act::Save(self.at.file)
    }

    fn step(&mut self, back: bool) -> Act {
        let all: Vec<Stop> = self.stops().collect();
        let here = all.iter().position(|s| *s == self.at).unwrap_or(0);
        match (back, here) {
            (true, 0) => self.say("This is the first one."),
            (true, _) => {
                self.go(all[here - 1]);
                Act::Nothing
            }
            (false, _) if here + 1 < all.len() => {
                self.go(all[here + 1]);
                Act::Nothing
            }
            (false, _) => match all.into_iter().find(|s| self.is_open(*s)) {
                None => Act::Result,
                Some(s) if s == self.at => self.say("This is the last one, and the only one still open."),
                Some(s) => {
                    self.go(s);
                    let n = self.open();
                    self.say(format!("That was the last one. {} still open; this is the first of them.", if n == 1 { "1 is".into() } else { format!("{n} are") }))
                }
            },
        }
    }

    fn edit(&mut self) -> Act {
        let (at, f) = (self.at, &self.files[self.at.file]);
        if f.by_lines() {
            // A file edited as a whole before is edited on from there.
            if let Some(Whole::Own(text)) = &f.whole {
                self.marked = None;
                return Act::Edit { text: text.clone(), line: 1 };
            }
            let m = markers::write(&f.parts, &f.parts.picks, at.conflict, &self.into, &self.from);
            let act = Act::Edit { text: m.text.clone(), line: m.line };
            self.marked = Some(m);
            return act;
        }
        let text = match &f.whole {
            Some(Whole::Own(t)) => Some(t.as_str()),
            _ => f.one_text(),
        };
        match text.map(str::to_string) {
            Some(text) => {
                self.marked = None;
                Act::Edit { text, line: 1 }
            }
            None => self.say("This file cannot be edited here: press c or i, or q and then mlc merge --resolve-with."),
        }
    }

    /// What the editor left. `given` is what it was opened with.
    pub fn edited(&mut self, given: &str, text: String) -> Act {
        let f = &self.files[self.at.file];
        let got = match &self.marked {
            Some(m) => markers::read(m, &f.parts, &f.parts.picks, &text),
            None if text == given => Edited::Untouched,
            None => Edited::Whole(text.clone()),
        };
        self.take(got, text)
    }

    fn take(&mut self, got: Edited, text: String) -> Act {
        self.mode = Mode::Conflict;
        match got {
            Edited::Untouched => self.say("Nothing was changed. An editor with its own window has to wait for it, for example EDITOR=\"code --wait\"."),
            Edited::Picks(picks) => {
                let f = &mut self.files[self.at.file];
                let changed: Vec<usize> = (0..picks.len()).filter(|k| picks[*k] != f.parts.picks[*k]).collect();
                f.parts.picks = picks;
                f.parts.to_agent = false;
                f.whole = None;
                let file = self.at.file;
                self.made.extend(changed.into_iter().map(|conflict| Stop { file, conflict }));
                Act::Save(file)
            }
            Edited::Whole(t) => self.choose_whole(Whole::Own(t)),
            Edited::Unclear { why, then } => {
                self.mode = Mode::BadEdit { why, text, then };
                Act::Nothing
            }
        }
    }

    fn leave_file(&mut self) -> Act {
        let Some(agent) = self.agent.clone() else {
            return self.say(format!("No agent works on {} or {}: choose here.", self.from, self.into));
        };
        let f = &mut self.files[self.at.file];
        f.parts.to_agent = true;
        // mlcd forgets a decision when the file is left: only what is known here can come back with `u`.
        f.whole.take_if(|w| *w == Whole::Earlier);
        self.made.push(self.at);
        self.note = Some(format!("{agent} decides {}.", self.file().path()));
        Act::Save(self.at.file)
    }

    pub fn key(&mut self, key: Key) -> Act {
        self.note = None;
        // The same everywhere.
        match key {
            Key::Quit => return Act::Leave,
            Key::Up => self.scroll = self.scroll.saturating_sub(1),
            // The view stops it at the end.
            Key::Down => self.scroll += 1,
            Key::PageUp => self.scroll = self.scroll.saturating_sub(10),
            Key::PageDown | Key::Char(' ') => self.scroll += 10,
            _ => return self.key_in_mode(key),
        }
        Act::Nothing
    }

    fn key_in_mode(&mut self, key: Key) -> Act {
        match (std::mem::replace(&mut self.mode, Mode::Conflict), key) {
            // Any key closes the help.
            (Mode::Help, _) => self.scroll = 0,
            (Mode::WholeFile, Key::Char('c')) => return self.choose_whole(Whole::Side(CandidateSide::Ours)),
            (Mode::WholeFile, Key::Char('i')) => return self.choose_whole(Whole::Side(CandidateSide::Theirs)),
            (Mode::WholeFile, _) => {}
            (Mode::BadEdit { why, text, then }, Key::Char('e') | Key::Enter) => {
                // The question stands until the editor gives something else.
                self.mode = Mode::BadEdit { why, text: text.clone(), then };
                return Act::Edit { text, line: 1 };
            }
            (Mode::BadEdit { then: Some(then), text, .. }, Key::Char('k')) => return self.take(*then, text),
            (Mode::BadEdit { .. }, Key::Char('d')) => return self.say("The edit was dropped."),
            (bad @ Mode::BadEdit { .. }, key) => {
                self.mode = bad;
                if key == Key::Char('q') {
                    return Act::Leave;
                }
            }
            (Mode::Result(_), Key::Enter | Key::Char('y')) => return Act::Finish,
            (Mode::Result(_), Key::Char('p' | 'n') | Key::Left | Key::Esc) => self.scroll = 0,
            (Mode::Result(_), Key::Char('u')) => return self.undo(),
            (Mode::Result(_), Key::Char('q')) => return Act::Leave,
            (result @ Mode::Result(_), _) => self.mode = result,
            (Mode::Conflict, key) => return self.key_at_conflict(key),
        }
        Act::Nothing
    }

    fn key_at_conflict(&mut self, key: Key) -> Act {
        match key {
            Key::Char('c') => self.choose(PartPick::Ours),
            Key::Char('i') => self.choose(PartPick::Theirs),
            Key::Char('b') => self.choose(PartPick::Both),
            Key::Char('e') => self.edit(),
            Key::Char('n') | Key::Right => self.step(false),
            Key::Char('p') | Key::Left => self.step(true),
            Key::Char('u') => self.undo(),
            Key::Char('f') => {
                self.mode = Mode::WholeFile;
                Act::Nothing
            }
            Key::Char('a') => self.leave_file(),
            Key::Char('q') => Act::Leave,
            Key::Char('?' | 'h') => {
                (self.mode, self.scroll) = (Mode::Help, 0);
                Act::Nothing
            }
            Key::Char(c) => self.say(format!("{c} does nothing here. ? shows the keys.")),
            _ => Act::Nothing,
        }
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;

    pub fn side(branch: &str, change: &str) -> Side { Side { branch: branch.into(), change: change.into(), id: None, kind: CandidateKind::File, size: 0, text: None, cut: false } }

    pub fn conflict(ours: &str, theirs: &str, ours_line: u32, theirs_line: u32) -> ConflictPart {
        ConflictPart::Conflict { ours: ours.into(), theirs: theirs.into(), ancestor: None, ours_line, theirs_line }
    }

    pub fn same(text: &str) -> ConflictPart { ConflictPart::Same { text: text.into() } }

    pub fn file(path: &str, parts: Vec<ConflictPart>) -> File {
        let n = parts.iter().filter(|p| matches!(p, ConflictPart::Conflict { .. })).count();
        File {
            parts: ConflictParts { path: path.into(), parts, whole: None, picks: vec![None; n], to_agent: false },
            current: side("main", "you, 2h ago: Limit the depth"),
            incoming: side("agent/ann", "Ann, 5m ago: Allow deep nesting"),
            whole: None,
        }
    }

    pub fn whole(path: &str, why: &str, current: CandidateKind, incoming: CandidateKind) -> File {
        let mut f = file(path, vec![]);
        f.parts.whole = Some(why.into());
        (f.current.kind, f.incoming.kind) = (current, incoming);
        f
    }

    fn session() -> Session {
        let a = file("a.rs", vec![same("0\n"), conflict("a1\n", "b1\n", 2, 2), same("-\n"), conflict("a2\n", "b2\n", 4, 4)]);
        let b = whole("logo.png", "it is a binary file", CandidateKind::File, CandidateKind::File);
        let c = file("c.rs", vec![conflict("x\n", "y\n", 1, 1)]);
        Session::new("main".into(), "agent/ann".into(), vec![a, b, c], Some("Ann".into()), 3)
    }

    fn at(s: &Session) -> (usize, usize) { (s.at.file, s.at.conflict) }

    /// Press a key and do what follows a saved choice.
    fn press(s: &mut Session, c: char) -> Act {
        match s.key(Key::Char(c)) {
            Act::Save(_) => s.go_on(),
            act => act,
        }
    }

    #[test]
    fn choosing_goes_from_one_open_conflict_to_the_next_and_ends_at_the_result() {
        let mut s = session();
        assert_eq!((s.open(), s.total()), (4, 4));
        assert_eq!(s.key(Key::Char('c')), Act::Save(0));
        assert_eq!(s.files[0].choice(), ConflictChoice::Draft { picks: vec![Some(PartPick::Ours), None] });
        s.go_on();
        assert_eq!(at(&s), (0, 1));
        press(&mut s, 'b');
        assert_eq!(at(&s), (1, 0));
        // A file that goes as a whole has no "both", and nothing is chosen by trying.
        assert_eq!(press(&mut s, 'b'), Act::Nothing);
        assert!(s.note.as_ref().unwrap().contains("press c or i") && s.open() == 2);
        press(&mut s, 'i');
        assert_eq!(s.files[1].choice(), ConflictChoice::Side { side: CandidateSide::Theirs });
        assert_eq!(press(&mut s, 'i'), Act::Result);
        assert!(s.files.iter().all(File::is_decided));
        s.show_result(vec![]);
        assert_eq!(s.key(Key::Char('c')), Act::Nothing, "the question is answered with Enter only");
        assert_eq!(s.key(Key::Enter), Act::Finish);
    }

    #[test]
    fn undo_takes_back_the_choice_shown_or_the_last_one() {
        let mut s = session();
        press(&mut s, 'c');
        press(&mut s, 'i');
        // Shown: the image, which is open. The last choice was conflict 2 of the first file.
        assert_eq!(s.key(Key::Char('u')), Act::Save(0));
        assert_eq!((at(&s), s.files[0].parts.picks.clone()), ((0, 1), vec![Some(PartPick::Ours), None]));
        assert_eq!(s.key(Key::Char('u')), Act::Save(0));
        assert_eq!((at(&s), s.files[0].choice()), ((0, 0), ConflictChoice::Undecided));
        assert_eq!(s.key(Key::Char('u')), Act::Nothing);
        assert!(s.note.as_ref().unwrap().contains("no choice to undo"));
        // The whole file, then back: the choices made in it before are still there.
        press(&mut s, 'b');
        press(&mut s, 'p');
        assert_eq!(s.key(Key::Char('f')), Act::Nothing);
        assert_eq!(s.key(Key::Char('i')), Act::Save(0));
        assert_eq!(s.files[0].choice(), ConflictChoice::Side { side: CandidateSide::Theirs });
        s.key(Key::Char('u'));
        assert_eq!(s.files[0].choice(), ConflictChoice::Draft { picks: vec![Some(PartPick::Both), None] });
        // From the result too.
        while s.open() > 0 {
            press(&mut s, 'c');
        }
        s.go(Stop { file: 0, conflict: 0 });
        s.show_result(vec![]);
        assert!(matches!(s.key(Key::Char('u')), Act::Save(0)));
        assert_eq!((s.mode.clone(), s.open()), (Mode::Conflict, 1));
    }

    #[test]
    fn next_and_previous_visit_every_conflict() {
        let mut s = session();
        press(&mut s, 'p');
        assert!(s.note.as_ref().unwrap().contains("first"));
        for want in [(0, 1), (1, 0), (2, 0)] {
            press(&mut s, 'n');
            assert_eq!(at(&s), want);
        }
        press(&mut s, 'n');
        assert_eq!(at(&s), (0, 0));
        assert!(s.note.as_ref().unwrap().contains("4 are still open"), "{:?}", s.note);
    }

    #[test]
    fn a_file_can_be_left_to_the_agent_and_taken_back() {
        let mut s = session();
        press(&mut s, 'c');
        assert_eq!(s.key(Key::Char('a')), Act::Save(0));
        assert_eq!(s.files[0].choice(), ConflictChoice::ToAgent);
        s.go_on();
        assert_eq!(at(&s), (1, 0));
        press(&mut s, 'c');
        assert_eq!(press(&mut s, 'c'), Act::Result, "what the agent decides is not waited for here");
        assert_eq!(s.to_agent().count(), 1);
        s.go(Stop { file: 0, conflict: 1 });
        assert_eq!(s.key(Key::Char('u')), Act::Save(0));
        assert_eq!(s.files[0].choice(), ConflictChoice::Draft { picks: vec![Some(PartPick::Ours), None] });
        // A decision only mlcd knew is gone when the file was left: taken back, the file is open.
        s.go(Stop { file: 1, conflict: 0 });
        s.files[1].whole = Some(Whole::Earlier);
        s.key(Key::Char('a'));
        s.key(Key::Char('u'));
        assert_eq!((s.files[1].choice(), s.is_open(s.at)), (ConflictChoice::Undecided, true));
        s.agent = None;
        assert_eq!(s.key(Key::Char('a')), Act::Nothing);
        assert!(s.note.as_ref().unwrap().contains("No agent works on agent/ann or main"));
    }

    #[test]
    fn an_edit_settles_its_conflicts_and_what_is_unclear_is_asked() {
        let mut s = session();
        let Act::Edit { text, line } = s.key(Key::Char('e')) else { panic!() };
        assert_eq!(line, 2);
        assert_eq!(s.edited(&text, text.clone()), Act::Nothing);
        assert!(s.note.as_ref().unwrap().contains("code --wait"));
        let half = text.replace("0\n", "zero\n");
        assert_eq!(s.edited(&text, half.clone()), Act::Nothing);
        assert!(matches!(&s.mode, Mode::BadEdit { then: None, .. }));
        assert_eq!(s.key(Key::Char('k')), Act::Nothing, "there is nothing to keep");
        assert!(matches!(&s.mode, Mode::BadEdit { .. }));
        assert_eq!(s.key(Key::Char('q')), Act::Leave);
        // Again, with the text as the person left it. Until the editor gives another one, it is not forgotten.
        assert_eq!(s.key(Key::Char('e')), Act::Edit { text: half.clone(), line: 1 });
        assert!(matches!(&s.mode, Mode::BadEdit { text, .. } if *text == half));
        assert_eq!(s.edited(&text, "zero\nboth\n-\nagain\n".into()), Act::Save(0));
        assert_eq!(s.files[0].choice(), ConflictChoice::Combined { text: "zero\nboth\n-\nagain\n".into() });
        assert_eq!(s.go_on(), Act::Nothing);
        assert_eq!(at(&s), (1, 0));
        // An image has no text to edit.
        assert_eq!(s.key(Key::Char('e')), Act::Nothing);
        assert!(s.note.as_ref().unwrap().contains("--resolve-with"));
    }

    #[test]
    fn a_choice_goes_along_into_the_merge_that_was_made_again() {
        let mut s = session();
        press(&mut s, 'b');
        s.key(Key::Char('i'));
        // The choice on a.rs is known there up to the last one; c.rs is in no conflict any more.
        let fresh = |change: bool| {
            let mut v = session().files;
            v.pop();
            v[0].parts.picks[0] = Some(PartPick::Both);
            if change {
                v[0].incoming.id = Some(ChangesetId([1; 32]));
            }
            v
        };
        let mut other = s.clone();
        assert_eq!(s.again(fresh(false), Some(0)), Act::Save(0));
        assert_eq!(s.files[0].choice(), ConflictChoice::Draft { picks: vec![Some(PartPick::Both), Some(PartPick::Theirs)] });
        s.go_on();
        assert_eq!(at(&s), (1, 0));
        assert_eq!(other.again(fresh(true), Some(0)), Act::Nothing);
        assert!(other.note.as_ref().unwrap().contains("a.rs is different in it") && other.is_open(Stop { file: 0, conflict: 1 }));
    }

    #[test]
    fn keys_that_mean_nothing_say_so() {
        let mut s = session();
        s.key(Key::Char('x'));
        assert_eq!(s.note.as_deref(), Some("x does nothing here. ? shows the keys."));
        s.key(Key::Char('?'));
        assert_eq!(s.mode, Mode::Help);
        assert_eq!(s.key(Key::Char('c')), Act::Nothing, "a key that closes the help chooses nothing");
        assert_eq!((s.mode.clone(), s.open()), (Mode::Conflict, 4));
        assert_eq!(s.key(Key::Quit), Act::Leave);
    }
}
