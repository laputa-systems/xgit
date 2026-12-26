//! Trees as steps of a nondeterministic automaton.

use super::CompileError;
use super::syntax::{CharSet, Node, NodeId, Tree};

const MAX_STEPS: usize = 1 << 16;

#[derive(Clone, Copy, Debug)]
pub(super) enum Step {
    /// Take one character of the set with this index.
    Set(usize),
    /// Go on at both.
    Split(usize, usize),
    Jump(usize),
    LineStart,
    LineEnd,
    /// Remember the position in a slot.
    Save(usize),
    /// Fail if the position is still the one in the slot: a loop that took nothing.
    Progress(usize),
    /// Take the text between a group's two slots again.
    Again(usize),
    Match,
}

#[derive(Clone, Debug)]
pub(super) struct Program {
    pub(super) steps: Vec<Step>,
    pub(super) sets: Vec<CharSet>,
    /// How many slots `steps` use: two for every group, then one for every
    /// loop that can take nothing when the pattern has back-references.
    pub(super) slots: usize,
    /// Whether the pattern has back-references, which need the backtracking matcher.
    pub(super) back_references: bool,
}

struct Compiler<'t> {
    tree: &'t Tree,
    program: Program,
}

pub(super) fn compile(tree: &Tree) -> Result<Program, CompileError> {
    let slots = tree.nodes.iter().filter(|node| matches!(node, Node::Group(..))).count() * 2;
    let back_references = tree.has_back_references;
    let mut compiler =
        Compiler { tree, program: Program { steps: Vec::new(), sets: Vec::new(), slots, back_references } };
    compiler.node(tree.root)?;
    compiler.push(Step::Match)?;
    Ok(compiler.program)
}

impl Compiler<'_> {
    fn next(&self) -> usize {
        self.program.steps.len()
    }

    fn push(&mut self, step: Step) -> Result<usize, CompileError> {
        if self.next() == MAX_STEPS {
            return Err(CompileError::Unsupported("this many repetitions"));
        }
        self.program.steps.push(step);
        Ok(self.next() - 1)
    }

    fn node(&mut self, id: NodeId) -> Result<(), CompileError> {
        let tree = self.tree;
        match &tree.nodes[id] {
            Node::Empty => {}
            Node::Set(set) => {
                self.program.sets.push(set.clone());
                self.push(Step::Set(self.program.sets.len() - 1))?;
            }
            Node::LineStart => {
                self.push(Step::LineStart)?;
            }
            Node::LineEnd => {
                self.push(Step::LineEnd)?;
            }
            &Node::BackReference(group) => {
                self.push(Step::Again(group * 2 - 2))?;
            }
            &Node::Group(number, inner) => {
                self.push(Step::Save(number * 2 - 2))?;
                self.node(inner)?;
                self.push(Step::Save(number * 2 - 1))?;
            }
            Node::Concat(items) => {
                for &item in items {
                    self.node(item)?;
                }
            }
            Node::Alternate(branches) => {
                let mut ends = Vec::new();
                for (index, &branch) in branches.iter().enumerate() {
                    if index + 1 == branches.len() {
                        self.node(branch)?;
                        break;
                    }
                    let split = self.push(Step::Match)?;
                    self.node(branch)?;
                    ends.push(self.push(Step::Match)?);
                    self.program.steps[split] = Step::Split(split + 1, self.next());
                }
                for end in ends {
                    self.program.steps[end] = Step::Jump(self.next());
                }
            }
            &Node::Repeat { node, min, max } => self.repeat(node, min, max)?,
        }
        Ok(())
    }

    fn repeat(&mut self, node: NodeId, min: u32, max: Option<u32>) -> Result<(), CompileError> {
        for _ in 0..min {
            self.node(node)?;
        }
        let Some(max) = max else {
            let split = self.push(Step::Match)?;
            if self.tree.has_back_references {
                let slot = self.program.slots;
                self.program.slots += 1;
                self.push(Step::Save(slot))?;
                self.node(node)?;
                self.push(Step::Progress(slot))?;
            } else {
                self.node(node)?;
            }
            self.push(Step::Jump(split))?;
            self.program.steps[split] = Step::Split(split + 1, self.next());
            return Ok(());
        };
        let mut splits = Vec::new();
        for _ in min..max {
            splits.push(self.push(Step::Match)?);
            self.node(node)?;
        }
        for split in splits {
            self.program.steps[split] = Step::Split(split + 1, self.next());
        }
        Ok(())
    }
}
