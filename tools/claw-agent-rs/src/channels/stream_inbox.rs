use std::collections::{HashSet, VecDeque};

use base64::prelude::*;
use rusqlite::params;
use sha2::{Digest, Sha256};

use super::{ERROR, Route, Store, bindings, workers::Bot};

const CONCURRENT: usize = 4;
const BACKLOG: usize = 32;
const RECEIPTS: i64 = 4096;

pub(super) enum Admission {
    Queued,
    Ignore,
    Busy,
}

pub(super) struct Inbox<T> {
    active: HashSet<String>,
    pending: VecDeque<(String, T)>,
}

impl<T> Default for Inbox<T> {
    fn default() -> Self {
        Self {
            active: HashSet::new(),
            pending: VecDeque::new(),
        }
    }
}

impl<T> Inbox<T> {
    pub(super) fn has_room(&self) -> bool {
        self.remaining_capacity() > 0
    }

    pub(super) fn remaining_capacity(&self) -> usize {
        BACKLOG.saturating_sub(self.pending.len())
    }

    pub(super) fn push(&mut self, room: String, message: T) {
        self.pending.push_back((room, message));
    }

    pub(super) fn next(&mut self) -> Option<(String, T)> {
        if self.active.len() == CONCURRENT {
            return None;
        }
        let index = self
            .pending
            .iter()
            .position(|(room, _)| !self.active.contains(room))?;
        let (room, message) = self.pending.remove(index)?;
        self.active.insert(room.clone());
        Some((room, message))
    }

    pub(super) fn complete(&mut self, room: &str) {
        self.active.remove(room);
    }
}

pub(super) fn digest(input: &str) -> String {
    BASE64_URL_SAFE_NO_PAD.encode(Sha256::digest(input.as_bytes()))
}

pub(super) fn route<B: Bot>(
    store: &Store,
    bot: &B,
    external: &str,
) -> Result<Option<Route>, String> {
    let Some(db) = store.open(false)? else {
        return Ok(None);
    };
    let tx = db.unchecked_transaction().map_err(|_| ERROR)?;
    if B::load(store, &tx, bot.connection())?.as_ref() != Some(bot) {
        return Ok(None);
    }
    bindings::read_route(&tx, bot.plugin(), B::CHANNEL, bot.connection(), external)
}

pub(super) fn record<B: Bot>(
    store: &Store,
    bot: &B,
    event: &str,
    external: &str,
    display: &str,
    room: bool,
) -> Result<Admission, String> {
    let account = digest(&bot.identity());
    store.write(|db| {
        if B::load(store, db, bot.connection())?.as_ref() != Some(bot) { return Ok(Admission::Busy); }
        let claimed = db.execute(
            "INSERT OR IGNORE INTO rust_channel_receipts(connection_id,channel_id,account_key,event_key)
             VALUES (?1,?2,?3,?4)",
            params![bot.connection(), B::CHANNEL, account, event],
        ).map_err(|_| ERROR)?;
        if claimed == 0 { return Ok(Admission::Ignore); }
        let route = bindings::observe_binding(db, bot.plugin(), B::CHANNEL, bot.connection(), external, display)?;
        if route.is_some() && !room {
            db.execute("DELETE FROM rust_channel_receipts WHERE connection_id=?1 AND channel_id=?2
                AND account_key=?3 AND event_key=?4", params![bot.connection(), B::CHANNEL, account, event])
                .map_err(|_| ERROR)?;
            return Ok(Admission::Busy);
        }
        db.execute("DELETE FROM rust_channel_receipts WHERE connection_id=?1 AND channel_id=?2 AND id <= (
            SELECT id FROM rust_channel_receipts WHERE connection_id=?1 AND channel_id=?2
            ORDER BY id DESC LIMIT 1 OFFSET ?3)", params![bot.connection(), B::CHANNEL, RECEIPTS])
            .map_err(|_| ERROR)?;
        Ok(if route.is_some() { Admission::Queued } else { Admission::Ignore })
    })
}
