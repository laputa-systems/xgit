//! Upstream `prio-queue.c`: a priority queue that pops the smallest item first and keeps
//! insertion order for equal items.

use std::cmp::Ordering;
use std::collections::BinaryHeap;

/// A min-heap over `T`. The item that compares smallest is popped first; equal items are
/// popped in the order they were pushed. Ported from upstream `prio-queue.c`.
pub struct PrioQueue<T> {
    heap: BinaryHeap<Entry<T>>,
    inserted: u64,
}

struct Entry<T> {
    item: T,
    at: u64,
}

impl<T: Ord> PartialEq for Entry<T> {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}

impl<T: Ord> Eq for Entry<T> {}

impl<T: Ord> PartialOrd for Entry<T> {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl<T: Ord> Ord for Entry<T> {
    fn cmp(&self, other: &Self) -> Ordering {
        other.item.cmp(&self.item).then_with(|| other.at.cmp(&self.at))
    }
}

impl<T: Ord> Default for PrioQueue<T> {
    fn default() -> Self {
        Self::new()
    }
}

impl<T: Ord> PrioQueue<T> {
    pub fn new() -> Self {
        Self { heap: BinaryHeap::new(), inserted: 0 }
    }

    pub fn push(&mut self, item: T) {
        let at = self.inserted;
        self.inserted += 1;
        self.heap.push(Entry { item, at });
    }

    pub fn pop(&mut self) -> Option<T> {
        self.heap.pop().map(|entry| entry.item)
    }

    pub fn peek(&self) -> Option<&T> {
        self.heap.peek().map(|entry| &entry.item)
    }

    pub fn iter(&self) -> impl Iterator<Item = &T> {
        self.heap.iter().map(|entry| &entry.item)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[derive(Debug, PartialEq, Eq)]
    struct Task {
        priority: i32,
        id: u32,
    }

    impl PartialOrd for Task {
        fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
            Some(self.cmp(other))
        }
    }

    impl Ord for Task {
        fn cmp(&self, other: &Self) -> Ordering {
            self.priority.cmp(&other.priority)
        }
    }

    #[test]
    fn smallest_first_and_insertion_order_breaks_ties() {
        let mut queue = PrioQueue::new();
        for (priority, id) in [(3, 0), (1, 1), (2, 2), (1, 3)] {
            queue.push(Task { priority, id });
        }
        let mut popped = Vec::new();
        while let Some(task) = queue.pop() {
            popped.push((task.priority, task.id));
        }
        assert_eq!(popped, [(1, 1), (1, 3), (2, 2), (3, 0)]);
    }
}
