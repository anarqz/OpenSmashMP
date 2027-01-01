// SPDX-License-Identifier: GPL-3.0-or-later
//! OpenSmash 0.6.6's "max ping" for Quickplay: the most ping an opponent may have, as each game says with its PINGs.
//!
//! OpenSmash-Ultimate's runtime/net_maxping.h describes the wire. At the end of a PING, 8 bytes: 'M' 'L' 1, the player's
//! limit (u16 ms, 0 none), its search (u8, 0 none, another number for each search) and the seconds since that search began
//! (u16). The PONG answering it ends with 'M' 'L' 1, the limit in force (u16, 0 none) and the seconds it has left (u16);
//! before that, while the lobby wants the game to search again, 'M' 'S' 1 and a number it says for a few seconds.
//!
//! A limit counts the other player's own ping, never the player's own, and holds for five minutes of a search. The game's
//! Online mode pairs its players on the NEX server, so the lobby only keeps what each game says: the pairing asks
//! [`meet`]. When a limit runs out, the player is asked to search again: waiting alone, two players a limit kept apart
//! would never meet.

use std::time::{Duration, Instant};

/// How long a limit holds in a search.
pub const LAPSE: Duration = Duration::from_secs(300);
/// How long a wish to search again is said: the game follows one within 8 s, or drops it.
const WISH_FOR: Duration = Duration::from_secs(6);
const TAIL: usize = 8;
pub const PONG_TAIL: usize = 7;
const AGAIN: usize = 4;

/// What one game said of its limit and its search.
#[derive(Debug, Default)]
pub struct MaxPing {
    limit: u16,
    search: u8,
    began: Option<Instant>,
    /// The number of the last wish, and until when it is said.
    wish: u8,
    wish_until: Option<Instant>,
    /// The search whose limit ran out and was wished again.
    lapsed: u8,
}

impl MaxPing {
    /// Takes a PING's tail, if it ends with one (`at_least`: where the fields before it end). Whether it had one.
    pub fn heard(&mut self, ping: &[u8], at_least: usize, now: Instant) -> bool {
        if ping.len() < at_least + TAIL {
            return false;
        }
        let t = &ping[ping.len() - TAIL..];
        if t[..3] != *b"ML\x01" {
            return false;
        }
        let (limit, search, elapsed) = (u16::from_be_bytes([t[3], t[4]]), t[5], u16::from_be_bytes([t[6], t[7]]));
        if search != self.search {
            let since = Duration::from_secs(u64::from(elapsed));
            self.began = (search != 0).then(|| now.checked_sub(since).unwrap_or(now));
        }
        (self.limit, self.search) = (limit, search);
        true
    }

    /// The limit holding now, and for how long more.
    fn in_force(&self, now: Instant) -> Option<(u16, Duration)> {
        let began = self.began.filter(|_| self.limit != 0 && self.search != 0)?;
        let left = LAPSE.checked_sub(now.saturating_duration_since(began)).filter(|d| !d.is_zero())?;
        Some((self.limit, left))
    }

    /// Whether an opponent with this ping is within the limit (an unknown ping is).
    fn allows(&self, ping: Option<u16>, now: Instant) -> bool {
        match (self.in_force(now), ping) {
            (Some((limit, _)), Some(ms)) => ms <= limit,
            _ => true,
        }
    }

    /// The end of the PONG answering a PING with a tail. `honoured`: the pairing asks [`meet`]; else no limit is in
    /// force, as with a lobby that does not know of them.
    pub fn pong_tail(&mut self, honoured: bool, now: Instant) -> Vec<u8> {
        let force = self.in_force(now).filter(|_| honoured);
        if honoured && force.is_none() && self.limit != 0 && self.search != 0 && self.lapsed != self.search {
            self.lapsed = self.search;
            self.wish = self.wish % 255 + 1;
            self.wish_until = Some(now + WISH_FOR);
        }
        let mut out = Vec::with_capacity(AGAIN + PONG_TAIL);
        if self.wish_until.is_some_and(|until| now < until) {
            out.extend([b'M', b'S', 1, self.wish]);
        }
        let (limit, left) = force.map_or((0, 0), |(limit, left)| (limit, left.as_secs().clamp(1, 0xFFFF) as u16));
        out.extend([b'M', b'L', 1]);
        out.extend(limit.to_be_bytes());
        out.extend(left.to_be_bytes());
        out
    }
}

/// Whether two players may be paired: each within the other's limit. `ping`: each one's own, as its game says it.
pub fn meet(a: (&MaxPing, Option<u16>), b: (&MaxPing, Option<u16>), now: Instant) -> bool {
    a.0.allows(b.1, now) && b.0.allows(a.1, now)
}

#[cfg(test)]
mod tests {
    use super::*;

    const AT: usize = 4;

    fn ping(limit: u16, search: u8, elapsed: u16) -> Vec<u8> {
        let mut p = vec![0; AT];
        p.extend(b"ML\x01");
        p.extend(limit.to_be_bytes());
        p.push(search);
        p.extend(elapsed.to_be_bytes());
        p
    }

    fn said(limit: u16, search: u8, elapsed: u16, now: Instant) -> MaxPing {
        let mut m = MaxPing::default();
        assert!(m.heard(&ping(limit, search, elapsed), AT, now));
        m
    }

    #[test]
    fn a_ping_without_the_tail_says_nothing() {
        let (mut m, now) = (MaxPing::default(), Instant::now());
        assert!(!m.heard(&ping(50, 1, 0)[..AT + TAIL - 1], AT, now), "cut short");
        let mut other = ping(50, 1, 0);
        other[AT] = b'N';
        assert!(!m.heard(&other, AT, now), "another tail");
        assert!(m.in_force(now).is_none());
    }

    #[test]
    fn each_limit_counts_the_other_players_ping() {
        let now = Instant::now();
        let (strict, open) = (said(50, 1, 0, now), said(0, 1, 0, now));
        assert!(meet((&strict, Some(120)), (&open, Some(40)), now), "the strict one's own ping does not count");
        assert!(!meet((&strict, Some(20)), (&open, Some(80)), now), "the other's does");
        assert!(meet((&strict, Some(20)), (&open, Some(50)), now), "50 is within 50");
        assert!(meet((&strict, Some(20)), (&open, None), now), "an unknown ping");
    }

    #[test]
    fn a_limit_holds_while_searching_for_five_minutes_of_the_search() {
        let now = Instant::now();
        let m = said(50, 1, 100, now);
        assert_eq!(m.in_force(now), Some((50, LAPSE - Duration::from_secs(100))), "the search began before the lobby heard");
        assert!(m.in_force(now + Duration::from_secs(200)).is_none());
        assert!(said(50, 0, 0, now).in_force(now).is_none(), "not searching");
    }

    #[test]
    fn a_new_search_starts_the_time_again_the_same_one_does_not() {
        let now = Instant::now();
        let mut m = said(50, 1, 0, now);
        let later = now + Duration::from_secs(280);
        assert!(m.heard(&ping(50, 1, 0), AT, later));
        assert_eq!(m.in_force(later).map(|f| f.1), Some(Duration::from_secs(20)), "its elapsed is read once");
        assert!(m.heard(&ping(50, 2, 0), AT, later));
        assert_eq!(m.in_force(later).map(|f| f.1), Some(LAPSE));
    }

    #[test]
    fn no_limit_is_said_unless_the_pairing_honours_it() {
        let now = Instant::now();
        let mut m = said(50, 1, 0, now);
        assert_eq!(m.pong_tail(false, now), b"ML\x01\0\0\0\0");
        assert_eq!(m.pong_tail(false, now + LAPSE), b"ML\x01\0\0\0\0", "nor a wish");
        assert_eq!(m.pong_tail(true, now), [b'M', b'L', 1, 0, 50, 1, 44]);
    }

    #[test]
    fn a_limit_that_ran_out_asks_once_to_search_again() {
        let now = Instant::now();
        let mut m = said(50, 1, 0, now);
        let out = now + LAPSE;
        assert_eq!(m.pong_tail(true, out), b"MS\x01\x01ML\x01\0\0\0\0");
        assert_eq!(m.pong_tail(true, out + Duration::from_secs(5)), b"MS\x01\x01ML\x01\0\0\0\0", "the same wish, a while");
        assert_eq!(m.pong_tail(true, out + WISH_FOR), b"ML\x01\0\0\0\0");
        assert!(m.heard(&ping(50, 2, 0), AT, out + WISH_FOR));
        assert_eq!(m.pong_tail(true, out + WISH_FOR + LAPSE)[..4], *b"MS\x01\x02", "the next search's, another number");
    }

    #[test]
    fn nobody_is_wished_again_without_a_limit() {
        let now = Instant::now();
        assert_eq!(said(0, 1, 0, now).pong_tail(true, now + LAPSE), b"ML\x01\0\0\0\0");
    }
}
