//! The changes of one command, collected into the single `WriteBatch` that
//! applies them.
//!
//! Every command writes at most one batch, so a header and the element
//! records it describes always change together: after a crash either all of
//! a command's changes are there or none is. The functions here are the only
//! places that build the multi-record changes of the per-element encoding:
//!
//! | Change | Records in the batch |
//! |---|---|
//! | [`Changes::teardown`] of collection `cid` at `key` | delete `00 02 key`; delete the range `[00 01 cid, 00 01 cid+1)` |
//! | [`Changes::begin_collection`] | put `00 02 key -> cid` (the caller puts the header and the elements) |
//! | [`Changes::end_collection`] | delete the header; delete `00 02 key` (the caller has deleted every element) |
//!
//! The order of the operations in a batch is the order they were added in,
//! and a later one wins. [`Changes::replacing`] therefore comes first: it
//! removes what the command replaces, and the command's own records follow.

use super::header::FLAG_HAS_EXPIRY;
use super::keys;
use super::Outcome;
use crate::protocol::Response;
use rocksdb::WriteBatch;

/// A record at a key that a write command does not build on, and so has to
/// remove or replace: an expired value, or any value under `SET`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Leftover {
    /// Nothing is stored at the key, or the command builds on what is.
    None,
    /// A raw or inline value: overwriting or deleting the header removes it.
    Plain,
    /// A per-element collection with this ID: its directory record and its
    /// element records have to go as well.
    PerElement(u64),
}

/// What a command's batch did to per-element collections, counted when the
/// batch has been written.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Effects {
    pub(crate) conversions: u64,
    pub(crate) emptied: u64,
    pub(crate) teardowns: u64,
    /// Element records removed one by one from the collection
    /// `removed_from`, where a scan would step over what is left of them.
    pub(crate) removed: u64,
    pub(crate) removed_from: u64,
    /// Header records stored with an expiry time.
    pub(crate) expiry_writes: u64,
}

/// The batch of one command, being built.
pub(crate) struct Changes {
    batch: WriteBatch,
    effects: Effects,
}

impl Changes {
    pub(crate) fn new() -> Changes {
        Changes { batch: WriteBatch::default(), effects: Effects::default() }
    }

    /// The changes of a command that removes or replaces `leftover` at
    /// `key`: empty, or the teardown of a per-element collection. The header
    /// record itself is left to the caller, who either puts a new one over
    /// it or deletes it.
    pub(crate) fn replacing(key: &str, leftover: Leftover) -> Changes {
        let mut changes = Changes::new();
        if let Leftover::PerElement(cid) = leftover {
            changes.teardown(key, cid);
        }
        changes
    }

    /// Store `record` as the header at `key`.
    pub(crate) fn put_header(&mut self, key: &str, record: &[u8]) {
        self.batch.put(key.as_bytes(), record);
        if record.get(1).is_some_and(|flags| flags & FLAG_HAS_EXPIRY != 0) {
            self.effects.expiry_writes += 1;
        }
    }

    /// Remove the header at `key`.
    pub(crate) fn delete_header(&mut self, key: &str) {
        self.batch.delete(key.as_bytes());
    }

    /// Store one element record.
    pub(crate) fn put_element(&mut self, cid: u64, part: u8, suffix: &[u8], value: &[u8]) {
        self.batch.put(keys::element_key(cid, part, suffix), value);
    }

    /// Remove one element record. A command removes elements from one
    /// collection only.
    pub(crate) fn delete_element(&mut self, cid: u64, part: u8, suffix: &[u8]) {
        self.batch.delete(keys::element_key(cid, part, suffix));
        self.effects.removed += 1;
        self.effects.removed_from = cid;
    }

    /// Remove one element record that no scan will come across again: an
    /// end of a list, whose scans start at the positions its header holds.
    pub(crate) fn delete_end_element(&mut self, cid: u64, part: u8, suffix: &[u8]) {
        self.batch.delete(keys::element_key(cid, part, suffix));
    }

    /// Remove everything the per-element collection `cid` at `key` consists
    /// of except its header: the directory record and, with one range
    /// tombstone, every element record of every part.
    pub(crate) fn teardown(&mut self, key: &str, cid: u64) {
        self.batch.delete(keys::directory_key(key.as_bytes()));
        let (from, to) = keys::collection_range(cid);
        self.batch.delete_range(from, to);
        self.effects.teardowns += 1;
    }

    /// Record that the value at `key` becomes the per-element collection
    /// `cid`: its directory record. The caller puts the header and every
    /// element.
    pub(crate) fn begin_collection(&mut self, key: &str, cid: u64) {
        self.batch.put(keys::directory_key(key.as_bytes()), cid.to_be_bytes());
        self.effects.conversions += 1;
    }

    /// Remove the header and the directory record of a per-element
    /// collection whose last elements this batch deletes one by one.
    pub(crate) fn end_collection(&mut self, key: &str) {
        self.batch.delete(key.as_bytes());
        self.batch.delete(keys::directory_key(key.as_bytes()));
        self.effects.emptied += 1;
    }

    /// The command's outcome: `reply`, after these changes are written. A
    /// command that changed nothing writes nothing.
    pub(crate) fn into_outcome(self, reply: Response) -> Outcome {
        if self.batch.is_empty() {
            return Outcome::reply(reply);
        }
        Outcome { reply, batch: Some(self.batch), effects: self.effects }
    }

    /// The batch and what it does, for a caller that writes it itself.
    pub(crate) fn into_parts(self) -> (WriteBatch, Effects) {
        (self.batch, self.effects)
    }
}
