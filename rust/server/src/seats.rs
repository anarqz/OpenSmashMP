// SPDX-License-Identifier: GPL-3.0-or-later
//! The seats of the players on a Nintendo Switch, which has no lobby connection to say that its player is still here.
//!
//! The Infinity SDK's patch for the Switch takes a seat with the player's pass, and says every few seconds that it is
//! still there (`signin.rs` has the routes). A seat answers with a lobby ticket, which the game then signs in to its
//! Online mode with (`switch.rs`). A player has one seat: a new one ends the one before it. A seat nobody kept for
//! [`SILENCE`] is over, and so is its player's place in the Online mode.

use std::collections::HashMap;
use std::sync::Mutex;
use std::time::{Duration, Instant};

use infinity::token::Player;

use crate::online::locked;

/// How often a seat is to be kept, as its holder is told (the patch takes 1 to 20 seconds).
pub const KEEP_MS: u64 = 10_000;
/// A seat not kept for this long is over: three times missed, and a slow answer.
const SILENCE: Duration = Duration::from_secs(40);
/// Seats at most. One more is refused: the server is full.
const MOST: usize = 4096;

struct Seat {
    id: String,
    key: String,
    who: Player,
    kept: Instant,
}

impl Seat {
    fn over(&self, now: Instant) -> bool {
        now.saturating_duration_since(self.kept) >= SILENCE
    }
}

/// The seats, by account.
#[derive(Default)]
pub struct Seats(Mutex<HashMap<String, Seat>>);

/// 16 random bytes in hex. None: the system gives none.
fn random() -> Option<String> {
    let mut bytes = [0u8; 16];
    getrandom::getrandom(&mut bytes).ok()?;
    Some(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

/// Equal, in a time that does not depend on where they differ.
fn same(a: &str, b: &str) -> bool {
    a.len() == b.len() && a.bytes().zip(b.bytes()).fold(0u8, |d, (x, y)| d | (x ^ y)) == 0
}

impl Seats {
    /// A seat for this player, in place of the one they had: its id and its key. None: the server is full.
    pub fn take(&self, who: Player, now: Instant) -> Option<(String, String)> {
        let mut seats = locked(&self.0);
        seats.retain(|_, s| !s.over(now));
        if seats.len() >= MOST && !seats.contains_key(&who.id) {
            return None;
        }
        let (id, key) = (random()?, random()? + &random()?);
        seats.insert(who.id.clone(), Seat { id: id.clone(), key: key.clone(), who, kept: now });
        Some((id, key))
    }

    /// The holder of seat `id` says, with its key, that it is still there: who sits in it. None: no such seat (any more).
    pub fn keep(&self, id: &str, key: &str, now: Instant) -> Option<Player> {
        let mut seats = locked(&self.0);
        let seat = seats.values_mut().find(|s| s.id == id && !s.over(now)).filter(|s| same(&s.key, key))?;
        seat.kept = now;
        Some(seat.who.clone())
    }

    /// The holder of seat `id` gives it up. Whether there was one.
    pub fn leave(&self, id: &str, key: &str) -> bool {
        let mut seats = locked(&self.0);
        let found = seats.iter().find(|(_, s)| s.id == id && same(&s.key, key)).map(|(account, _)| account.clone());
        found.is_some_and(|account| seats.remove(&account).is_some())
    }

    /// The player of `account` may not play any more.
    pub fn end(&self, account: &str) -> bool {
        locked(&self.0).remove(account).is_some()
    }

    pub fn seated(&self, account: &str, now: Instant) -> bool {
        locked(&self.0).get(account).is_some_and(|s| !s.over(now))
    }

    /// The accounts of those who have a seat.
    pub fn accounts(&self, now: Instant) -> Vec<String> {
        locked(&self.0).iter().filter(|(_, s)| !s.over(now)).map(|(account, _)| account.clone()).collect()
    }

    /// The gamertags of those who have a seat, by account.
    pub fn names(&self, now: Instant) -> HashMap<String, String> {
        let seats = locked(&self.0);
        seats.iter().filter(|(_, s)| !s.over(now)).map(|(account, s)| (account.clone(), s.who.name.clone())).collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn player(id: &str) -> Player {
        Player { id: id.into(), name: id.to_uppercase(), since: 0, until: 0, platform: infinity::token::SWITCH }
    }

    #[test]
    fn a_seat_is_its_holders_while_it_is_kept() {
        let (seats, start) = (Seats::default(), Instant::now());
        let (id, key) = seats.take(player("ann"), start).unwrap();
        assert_eq!((id.len(), key.len()), (32, 64));
        let later = start + SILENCE - Duration::from_secs(1);
        assert_eq!(seats.keep(&id, &key, later).unwrap().name, "ANN");
        assert!(seats.keep(&id, "another key", later).is_none() && seats.keep("another seat", &key, later).is_none());
        assert!(seats.seated("ann", later + SILENCE - Duration::from_secs(1)), "kept: it lasts from then");
        let gone = later + SILENCE;
        assert!(!seats.seated("ann", gone) && seats.keep(&id, &key, gone).is_none() && seats.accounts(gone).is_empty());
    }

    #[test]
    fn a_player_has_one_seat() {
        let (seats, now) = (Seats::default(), Instant::now());
        let (old, old_key) = seats.take(player("ann"), now).unwrap();
        let (new, new_key) = seats.take(player("ann"), now).unwrap();
        assert!(seats.keep(&old, &old_key, now).is_none(), "the game's last run");
        assert!(seats.keep(&new, &new_key, now).is_some());
        seats.take(player("bo"), now).unwrap();
        let mut all = seats.accounts(now);
        all.sort();
        assert_eq!(all, ["ann", "bo"]);
        assert_eq!(seats.names(now), HashMap::from([("ann".into(), "ANN".into()), ("bo".into(), "BO".into())]));
        assert!(!seats.leave(&new, &old_key) && seats.leave(&new, &new_key) && !seats.leave(&new, &new_key));
        assert!(seats.end("bo") && !seats.end("bo") && seats.accounts(now).is_empty());
    }
}
