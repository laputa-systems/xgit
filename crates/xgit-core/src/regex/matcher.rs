//! Running a program over a text.

use std::ops::Range;

use super::program::{Program, Step};
use super::syntax::{CharSet, Class, decode};
use super::{Flags, LineStart};
use crate::{Error, Result};

/// How many steps one search with back-references may take.
const MAX_WORK: usize = 1 << 22;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum Want {
    /// Any match will do.
    Any,
    Longest,
}

pub(super) struct Found {
    pub range: Range<usize>,
    pub slots: Vec<Option<usize>>,
}

pub(super) fn search(
    program: &Program,
    flags: Flags,
    text: &[u8],
    line_start: LineStart,
    want: Want,
) -> Result<Option<Range<usize>>> {
    let run = Run { program, flags, text, line_start, want, captures: false };
    if program.back_references {
        Ok(run.backtrack()?.map(|found| found.range))
    } else {
        Ok(run.simulate().map(|found| found.range))
    }
}

/// The leftmost-longest match together with what every group matched. Slot `2*i` and `2*i+1`
/// hold the start and end of group `i + 1`.
pub(super) fn search_captures(
    program: &Program,
    flags: Flags,
    text: &[u8],
    line_start: LineStart,
) -> Result<Option<Found>> {
    let run = Run { program, flags, text, line_start, want: Want::Longest, captures: true };
    if program.back_references { run.backtrack() } else { Ok(run.simulate()) }
}

struct Run<'r> {
    program: &'r Program,
    flags: Flags,
    text: &'r [u8],
    line_start: LineStart,
    want: Want,
    captures: bool,
}

struct SimThread {
    step: usize,
    start: usize,
    slots: Option<Vec<Option<usize>>>,
}

/// Where the automaton can be at one position. Threads that started earlier come first, and
/// only the first thread at a step matters.
struct Threads {
    list: Vec<SimThread>,
    /// For each step, one more than the last position it was reached at.
    reached: Vec<usize>,
}

impl Run<'_> {
    fn starts_line(&self, at: usize) -> bool {
        if at == 0 { self.line_start == LineStart::Yes } else { self.flags.newline && self.text[at - 1] == b'\n' }
    }

    fn ends_line(&self, at: usize) -> bool {
        at == self.text.len() || (self.flags.newline && self.text[at] == b'\n')
    }

    fn contains(&self, set: usize, char: Option<u32>) -> bool {
        char.is_some_and(|char| contains(&self.program.sets[set], char, self.flags))
    }

    fn found(&self, start: usize, at: usize, slots: &Option<Vec<Option<usize>>>) -> Found {
        Found {
            range: start..at,
            slots: if self.captures {
                slots.clone().unwrap_or_else(|| vec![None; self.program.slots])
            } else {
                Vec::new()
            },
        }
    }

    fn simulate(&self) -> Option<Found> {
        let steps = self.program.steps.len();
        let threads = || Threads { list: Vec::new(), reached: vec![0; steps] };
        let (mut current, mut next) = (threads(), threads());
        let mut pending = Vec::new();
        let mut best: Option<Found> = None;
        let mut at = 0;
        loop {
            if best.is_none() {
                self.follow(&mut current, &mut pending, 0, at, at, None);
            }
            let char = decode(&self.text[at..], self.flags.utf8);
            next.list.clear();
            for thread in &current.list {
                if best.as_ref().is_some_and(|best| best.range.start < thread.start) {
                    break;
                }
                match self.program.steps[thread.step] {
                    Step::Match => {
                        best = Some(self.found(thread.start, at, &thread.slots));
                        if self.want == Want::Any {
                            return best;
                        }
                    }
                    Step::Set(set) => {
                        if let Some((char, length)) = char
                            && self.contains(set, char)
                        {
                            self.follow(
                                &mut next,
                                &mut pending,
                                thread.step + 1,
                                thread.start,
                                at + length,
                                thread.slots.as_deref(),
                            );
                        }
                    }
                    _ => {}
                }
            }
            let Some((_, length)) = char else { return best };
            if best.is_some() && next.list.is_empty() {
                return best;
            }
            at += length;
            std::mem::swap(&mut current, &mut next);
        }
    }

    /// Adds a thread and everywhere it can go without taking a character.
    fn follow(
        &self,
        threads: &mut Threads,
        pending: &mut Vec<(usize, Option<Vec<Option<usize>>>)>,
        step: usize,
        start: usize,
        at: usize,
        initial: Option<&[Option<usize>]>,
    ) {
        let slots = if self.captures { Some(initial.map_or_else(|| vec![None; self.program.slots], <[_]>::to_vec)) } else { None };
        pending.push((step, slots));
        while let Some((step, mut slots)) = pending.pop() {
            if threads.reached[step] == at + 1 {
                continue;
            }
            threads.reached[step] = at + 1;
            match self.program.steps[step] {
                Step::Set(_) | Step::Match => threads.list.push(SimThread { step, start, slots }),
                Step::Split(first, second) => {
                    pending.push((second, slots.clone()));
                    pending.push((first, slots));
                }
                Step::Jump(target) => pending.push((target, slots)),
                Step::LineStart if self.starts_line(at) => pending.push((step + 1, slots)),
                Step::LineEnd if self.ends_line(at) => pending.push((step + 1, slots)),
                Step::LineStart | Step::LineEnd => {}
                Step::Save(slot) => {
                    if let Some(slots) = slots.as_mut()
                        && slot < slots.len()
                    {
                        slots[slot] = Some(at);
                    }
                    pending.push((step + 1, slots));
                }
                Step::Progress(_) | Step::Again(_) => pending.push((step + 1, slots)),
            }
        }
    }

    fn backtrack(&self) -> Result<Option<Found>> {
        enum Undo {
            Goto(usize, usize),
            Restore(usize, Option<usize>),
        }
        let mut work = 0;
        let mut start = 0;
        loop {
            let mut slots = vec![None; self.program.slots];
            let mut stack = vec![Undo::Goto(0, start)];
            let mut longest: Option<Found> = None;
            while let Some(undo) = stack.pop() {
                let (mut step, mut at) = match undo {
                    Undo::Goto(step, at) => (step, at),
                    Undo::Restore(slot, value) => {
                        slots[slot] = value;
                        continue;
                    }
                };
                loop {
                    work += 1;
                    if work > MAX_WORK {
                        return Err(Error::unsupported(
                            "a regular expression whose back-references need this much work",
                        ));
                    }
                    let goes_on = match self.program.steps[step] {
                        Step::Set(set) => match decode(&self.text[at..], self.flags.utf8) {
                            Some((char, length)) if self.contains(set, char) => {
                                at += length;
                                true
                            }
                            _ => false,
                        },
                        Step::Split(first, second) => {
                            stack.push(Undo::Goto(second, at));
                            step = first;
                            continue;
                        }
                        Step::Jump(target) => {
                            step = target;
                            continue;
                        }
                        Step::LineStart => self.starts_line(at),
                        Step::LineEnd => self.ends_line(at),
                        Step::Save(slot) => {
                            stack.push(Undo::Restore(slot, slots[slot]));
                            slots[slot] = Some(at);
                            true
                        }
                        Step::Progress(slot) => slots[slot] != Some(at),
                        Step::Again(slot) => match self.again(slots[slot], slots[slot + 1], at) {
                            Some(end) => {
                                work += end - at;
                                at = end;
                                true
                            }
                            None => false,
                        },
                        Step::Match => {
                            let found = Found {
                                range: start..at,
                                slots: if self.captures { slots.clone() } else { Vec::new() },
                            };
                            if self.want == Want::Any {
                                return Ok(Some(found));
                            }
                            if longest.as_ref().is_none_or(|best| at > best.range.end) {
                                longest = Some(found);
                            }
                            false
                        }
                    };
                    if !goes_on {
                        break;
                    }
                    step += 1;
                }
            }
            if let Some(found) = longest {
                return Ok(Some(found));
            }
            match decode(&self.text[start..], self.flags.utf8) {
                Some((_, length)) => start += length,
                None => return Ok(None),
            }
        }
    }

/// Where the text of a group ends when it stands at `at` once more.
    fn again(&self, begin: Option<usize>, end: Option<usize>, at: usize) -> Option<usize> {
        let mut wanted = self.text.get(begin?..end?)?;
        let mut found = &self.text[at..];
        while let Some((char, length)) = decode(wanted, self.flags.utf8) {
            let (other, other_length) = decode(found, self.flags.utf8)?;
            let same = char == other
                || (self.flags.ignore_case && char.zip(other).is_some_and(|(one, two)| same_letter(one, two)));
            if !same {
                return None;
            }
            wanted = &wanted[length..];
            found = &found[other_length..];
        }
        Some(self.text.len() - found.len())
    }
}

/// The character with its case changed, when that is one other character.
fn cases(char: u32) -> [Option<u32>; 2] {
    fn single(mut mapped: impl Iterator<Item = char>) -> Option<u32> {
        let first = mapped.next()?;
        mapped.next().is_none().then_some(u32::from(first))
    }
    let char = char::from_u32(char);
    [char.and_then(|char| single(char.to_lowercase())), char.and_then(|char| single(char.to_uppercase()))]
}

fn same_letter(one: u32, two: u32) -> bool {
    cases(one).contains(&Some(two))
}

fn contains(set: &CharSet, char: u32, flags: Flags) -> bool {
    let has = |char: u32| {
        set.ranges.iter().any(|&(low, high)| (low..=high).contains(&char))
            || set.classes.iter().any(|&class| is_in_class(class, char, flags.utf8))
    };
    let mut found = has(char);
    if !found && flags.ignore_case && (flags.utf8 || char < 0x80) {
        found = cases(char).into_iter().flatten().any(has);
    }
    // A newline that `REG_NEWLINE` excludes is among the ranges, so case cannot bring it back.
    found != set.negated
}

fn is_in_class(class: Class, code: u32, utf8: bool) -> bool {
    let Some(char) = char::from_u32(code).filter(|_| utf8 || code < 0x80) else { return false };
    let is_graphic = || !char.is_control() && !char.is_whitespace();
    match class {
        Class::Alnum => char.is_alphanumeric(),
        Class::Alpha => char.is_alphabetic(),
        Class::Blank => matches!(char, ' ' | '\t'),
        Class::Cntrl => char.is_control(),
        Class::Digit => char.is_ascii_digit(),
        Class::Graph => is_graphic(),
        Class::Lower => char.is_lowercase(),
        Class::Print => char == ' ' || (!char.is_control() && (is_graphic() || !char.is_ascii())),
        Class::Punct => is_graphic() && !char.is_alphanumeric(),
        Class::Space => char.is_whitespace() || char == '\x0b',
        Class::Upper => char.is_uppercase(),
        Class::Xdigit => char.is_ascii_hexdigit(),
    }
}
