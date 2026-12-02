//! Parse, Bind and Close messages Proxy forwarded that PostgreSQL has not yet confirmed.
//!
//! Proxy updates its statements and portals when it reads these messages. PostgreSQL may reject
//! one, or skip it after an earlier message in its batch fails, and then keeps the statement or
//! portal the message would have replaced. Proxy keeps no copy of that object, so it refuses to
//! use the name until PostgreSQL confirms a later change to it.

use crate::postgresql::messages::Name;
use std::collections::{HashSet, VecDeque};

/// The kind of object a message names
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum Object {
    Statement,
    Portal,
}

/// A message that changes a statement or portal, each confirmed by its own reply
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Change {
    /// Confirmed by ParseComplete
    Parse,
    /// Confirmed by BindComplete
    Bind,
    /// Confirmed by CloseComplete
    Close,
}

#[derive(Debug)]
struct Pending {
    object: Object,
    name: Name,
    /// Whether the name held an object before the change, which PostgreSQL keeps if it does not
    /// apply the change
    replaced: bool,
    /// The generation of the batch the message was sent in
    generation: u64,
    /// The order the message was sent in, across all kinds of change
    sequence: u64,
}

#[derive(Debug, Default)]
pub struct Unconfirmed {
    parses: VecDeque<Pending>,
    binds: VecDeque<Pending>,
    closes: VecDeque<Pending>,
    /// Names PostgreSQL may hold a different object under than Proxy, as a change to them failed
    diverged: HashSet<(Object, Name)>,
    sequence: u64,
}

impl Unconfirmed {
    fn queue(&mut self, change: Change) -> &mut VecDeque<Pending> {
        match change {
            Change::Parse => &mut self.parses,
            Change::Bind => &mut self.binds,
            Change::Close => &mut self.closes,
        }
    }

    /// Record that a message making `change` to `name` is about to be forwarded in the batch of
    /// `generation`. `replaced` is whether `name` held an object before it.
    pub fn sent(
        &mut self,
        change: Change,
        object: Object,
        name: Name,
        replaced: bool,
        generation: u64,
    ) {
        self.sequence += 1;
        let sequence = self.sequence;
        self.queue(change).push_back(Pending {
            object,
            name,
            replaced,
            generation,
            sequence,
        });
    }

    /// PostgreSQL confirmed the oldest unconfirmed message making `change`. Replies arrive in
    /// order, and an earlier batch's unconfirmed messages are cleared when it is answered.
    pub fn confirmed(&mut self, change: Change) {
        if let Some(pending) = self.queue(change).pop_front() {
            self.diverged.remove(&(pending.object, pending.name));
        }
    }

    /// PostgreSQL answered every batch before `generation`, so it rejected or skipped any message
    /// from them it did not confirm. A portal does not outlive a transaction, so none diverges
    /// once the connection is `idle`.
    pub fn answered(&mut self, generation: u64, idle: bool) {
        for change in [Change::Parse, Change::Bind, Change::Close] {
            while self
                .queue(change)
                .front()
                .is_some_and(|pending| pending.generation < generation)
            {
                let pending = self.queue(change).pop_front().unwrap();
                if pending.replaced {
                    self.diverged.insert((pending.object, pending.name));
                }
            }
        }
        if idle {
            self.diverged
                .retain(|(object, _)| *object == Object::Statement);
        }
    }

    /// Whether PostgreSQL may hold a different object under `name` than Proxy does, for a
    /// message sent in the batch of `generation`.
    ///
    /// A change earlier in the same batch decides on its own: if PostgreSQL skips or rejects it,
    /// it skips this message too. Otherwise that is so when the latest unconfirmed change to
    /// `name` is in an earlier batch and some unconfirmed change replaced an object, or when a
    /// change to `name` failed.
    pub fn diverges(&self, object: Object, name: &Name, generation: u64) -> bool {
        let pending = || {
            self.parses
                .iter()
                .chain(&self.binds)
                .chain(&self.closes)
                .filter(|pending| pending.object == object && pending.name == *name)
        };
        if let Some(latest) = pending().max_by_key(|pending| pending.sequence) {
            if latest.generation >= generation {
                return false;
            }
            if pending().any(|pending| pending.replaced) {
                return true;
            }
        }
        self.diverged.contains(&(object, name.clone()))
    }

    pub fn len(&self) -> usize {
        self.parses.len() + self.binds.len() + self.closes.len() + self.diverged.len()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn name(value: &str) -> Name {
        Name::from(value.to_owned())
    }

    mod given_a_change_that_replaced_a_statement {
        use super::*;

        fn unconfirmed() -> Unconfirmed {
            let mut unconfirmed = Unconfirmed::default();
            unconfirmed.sent(Change::Parse, Object::Statement, name("s"), true, 1);
            unconfirmed
        }

        #[test]
        fn diverges_for_a_later_batch_until_answered() {
            let unconfirmed = unconfirmed();
            assert!(
                !unconfirmed.diverges(Object::Statement, &name("s"), 1),
                "a message in the same batch is skipped if the change is"
            );
            assert!(
                unconfirmed.diverges(Object::Statement, &name("s"), 2),
                "a message in a later batch runs even if the change is skipped"
            );
        }

        #[test]
        fn converges_once_confirmed() {
            let mut unconfirmed = unconfirmed();
            unconfirmed.confirmed(Change::Parse);
            unconfirmed.answered(2, true);
            assert!(
                !unconfirmed.diverges(Object::Statement, &name("s"), 2),
                "PostgreSQL applied the change"
            );
            assert_eq!(unconfirmed.len(), 0, "nothing is left to track");
        }

        #[test]
        fn diverges_after_its_batch_is_answered_without_it() {
            let mut unconfirmed = unconfirmed();
            unconfirmed.answered(2, true);
            assert!(
                unconfirmed.diverges(Object::Statement, &name("s"), 2),
                "PostgreSQL kept the statement the change replaced"
            );
        }

        #[test]
        fn does_not_diverge_for_the_batch_that_changes_it_again() {
            let mut unconfirmed = unconfirmed();
            unconfirmed.answered(2, true);
            unconfirmed.sent(Change::Close, Object::Statement, name("s"), true, 2);
            unconfirmed.sent(Change::Parse, Object::Statement, name("s"), false, 2);
            assert!(
                !unconfirmed.diverges(Object::Statement, &name("s"), 2),
                "if the Close or Parse fails PostgreSQL skips the rest of this batch too"
            );
            assert!(
                unconfirmed.diverges(Object::Statement, &name("s"), 3),
                "a later batch runs even if the Close and Parse are skipped"
            );
        }

        #[test]
        fn converges_once_a_later_change_is_confirmed() {
            let mut unconfirmed = unconfirmed();
            unconfirmed.answered(2, true);
            unconfirmed.sent(Change::Parse, Object::Statement, name("s"), true, 2);
            unconfirmed.confirmed(Change::Parse);
            assert!(
                !unconfirmed.diverges(Object::Statement, &name("s"), 3),
                "PostgreSQL prepared s again"
            );
        }
    }

    mod given_a_change_that_replaced_nothing {
        use super::*;

        #[test]
        fn never_diverges() {
            let mut unconfirmed = Unconfirmed::default();
            unconfirmed.sent(Change::Parse, Object::Statement, name("s"), false, 1);
            assert!(
                !unconfirmed.diverges(Object::Statement, &name("s"), 2),
                "if the change fails PostgreSQL has no s to use"
            );
            unconfirmed.answered(2, true);
            assert!(
                !unconfirmed.diverges(Object::Statement, &name("s"), 2),
                "PostgreSQL has no s to use"
            );
        }
    }

    mod given_a_portal_change_that_failed {
        use super::*;

        #[test]
        fn diverges_until_the_connection_is_idle() {
            let mut unconfirmed = Unconfirmed::default();
            unconfirmed.sent(Change::Bind, Object::Portal, name("p"), true, 1);
            unconfirmed.answered(2, false);
            assert!(
                unconfirmed.diverges(Object::Portal, &name("p"), 2),
                "PostgreSQL kept the portal inside the transaction"
            );
            assert!(
                !unconfirmed.diverges(Object::Statement, &name("p"), 2),
                "statements and portals have separate names"
            );
            unconfirmed.answered(3, true);
            assert!(
                !unconfirmed.diverges(Object::Portal, &name("p"), 3),
                "PostgreSQL drops every portal when the transaction ends"
            );
        }
    }
}
