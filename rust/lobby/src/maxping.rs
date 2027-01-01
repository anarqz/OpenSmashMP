// SPDX-License-Identifier: GPL-3.0-or-later
//! OpenSmash 0.6.6's "max ping" for Quickplay (in SmashMP from 0.8.0): the most ping an opponent may have, as each game says with its PINGs.
//!
//! OpenSmash-Ultimate's runtime/net_maxping.h describes the wire. At the end of a PING, 8 bytes: 'M' 'L' 1, the player's
//! limit (u16 ms, 0 none), its search (u8, 0 none, another number for each search) and the seconds since that search began
//! (u16). The PONG answering it ends with 'M' 'L' 1, the limit in force (u16, 0 none) and the seconds it has left (u16);
//! before that, while the lobby wants the game to search again, 'M' 'S' 1 and a number it says for a few seconds.
//!
//! A limit counts the other player's own ping, never the player's own, and holds for five minutes of a search. The game's
//! Online mode pairs its players on the NEX server, so the lobby only keeps what each game says, in [`Limits`], which the
//! pairing asks. When a limit runs out, the player is asked to search again: waiting alone, two players a limit kept
//! apart would never meet.
//!
//! The game says its search once it is in a gathering, after the NEX server placed it: the pairing of a game that has not
//! said it yet takes its limit as that of a search about to begin. A Battle Arena is a gathering too, and never limited:
//! its host is told of no limit and never asked to search again (the game would leave its arena for it), for as long as
//! its game says the search it said there. A Quickplay that goes on with that search begins its time then.
//!
//! A search's time is the lobby's: the game's seconds are read only for a search the lobby never timed, and a search the
//! game goes on with keeps the beginning the lobby gave it.

use std::collections::HashMap;
use std::sync::{Mutex, PoisonError};
use std::time::{Duration, Instant};

/// How long a limit holds in a search.
pub const LAPSE: Duration = Duration::from_secs(300);
/// How long a wish to search again is said: the game follows one within 8 s, or drops it.
const WISH_FOR: Duration = Duration::from_secs(6);
/// A search the game begins this soon after its last one, with no match between them, goes on with it (its
/// MAX_PING_AGAIN_MS): the same number, the same time, a limit run out stays run out.
const GOES_ON: Duration = Duration::from_secs(30);
/// How long into a search the lobby asks whether it is a Battle Arena's: the arena is there before its game says it.
const ARENA_ASK: Duration = Duration::from_secs(10);
/// A limit's range, in the game's steps of 25 ms.
const LIMITS: (u16, u16) = (25, 200);
const TAIL: usize = 8;
pub const PONG_TAIL: usize = 7;
const AGAIN: usize = 4;

/// A player's limit in its search.
#[derive(Debug, Default, Clone, Copy, PartialEq)]
pub(crate) struct Limit {
    ms: u16,
    search: u8,
    began: Option<Instant>,
    /// When its last search ended, and whether five minutes of it had gone by then (a search going on with it has no
    /// limit any more, whatever the limit was).
    ended: Option<Instant>,
    ended_lapsed: bool,
}

impl Limit {
    /// The limit holding in the search the game says now, and for how long more.
    fn in_force(&self, now: Instant) -> Option<(u16, Duration)> {
        let began = self.began.filter(|_| self.ms != 0 && self.search != 0)?;
        let left = LAPSE.checked_sub(now.saturating_duration_since(began)).filter(|d| !d.is_zero())?;
        Some((self.ms, left))
    }

    /// The limit the pairing holds to: that of the search the game says, or, while it says none, of the one it begins
    /// (the NEX server places a game before its gathering says the search) - none if that goes on with a search whose
    /// limit ran out.
    fn applies(&self, now: Instant) -> Option<u16> {
        if self.search != 0 {
            return self.in_force(now).map(|(ms, _)| ms);
        }
        let goes_on = self.ended.is_some_and(|at| now.saturating_duration_since(at) < GOES_ON);
        (self.ms != 0 && !(goes_on && self.ended_lapsed)).then_some(self.ms)
    }

    /// Whether an opponent with this ping is within the limit (an unknown ping is).
    fn allows(&self, ping: Option<u16>, now: Instant) -> bool {
        match (self.applies(now), ping) {
            (Some(ms), Some(theirs)) => theirs <= ms,
            _ => true,
        }
    }
}

/// What one game said of its limit and its search, and what the lobby answered.
#[derive(Debug)]
pub struct MaxPing {
    said: Limit,
    /// The number of the last wish, and until when it is said.
    wish: u8,
    wish_until: Option<Instant>,
    /// The search whose limit ran out and was wished again.
    lapsed: u8,
    /// The search the game said in a Battle Arena, until it ends.
    arena: u8,
    /// When the lobby first heard the search the game says now.
    heard_at: Option<Instant>,
    /// The search that ended last and the beginning the lobby gave it, in case the game goes on with it (none: an
    /// arena's, whose Quickplay begins when it goes on).
    last: Option<(u8, Option<Instant>)>,
}

impl MaxPing {
    /// `wish`: the number before its first wish to search again. The game keeps the last one it followed for as long as
    /// it runs, through another join and a restart of the lobby: each player's begins where chance puts it.
    pub fn new(wish: u8) -> Self {
        MaxPing { said: Limit::default(), wish, wish_until: None, lapsed: 0, arena: 0, heard_at: None, last: None }
    }

    /// Takes a PING's tail, if it ends with one (`at_least`: where the fields before it end). Whether it had one.
    pub fn heard(&mut self, ping: &[u8], at_least: usize, now: Instant) -> bool {
        if ping.len() < at_least + TAIL {
            return false;
        }
        let t = &ping[ping.len() - TAIL..];
        if t[..3] != *b"ML\x01" {
            return false;
        }
        let (ms, search, elapsed) = (u16::from_be_bytes([t[3], t[4]]), t[5], u16::from_be_bytes([t[6], t[7]]));
        let ms = if ms == 0 { 0 } else { ms.clamp(LIMITS.0, LIMITS.1) };
        let was = self.said;
        let was_arena = was.search != 0 && was.search == self.arena;
        if was.search != 0 && search != was.search {
            self.last = Some((was.search, if was_arena { None } else { was.began }));
            if was_arena {
                self.arena = 0;
            }
        }
        let (ended, ended_lapsed) = if was.search != 0 && search == 0 {
            let old = was.began.is_some_and(|at| now.saturating_duration_since(at) >= LAPSE);
            (Some(now), old && !was_arena)
        } else {
            (was.ended, was.ended_lapsed)
        };
        let began = if search == was.search {
            was.began
        } else if search == 0 {
            None
        } else {
            self.heard_at = Some(now);
            match self.last {
                // (the game goes on with it: the beginning the lobby gave it, or now for an arena's)
                Some((id, began)) if id == search => {
                    if began.is_none() {
                        self.lapsed = 0; // (its five minutes begin again: so may its wish)
                    }
                    Some(began.unwrap_or(now))
                }
                _ => {
                    // (a search the lobby never timed: its seconds; more than five minutes is run out all the same)
                    let since = Duration::from_secs(u64::from(elapsed)).min(LAPSE);
                    Some(now.checked_sub(since).unwrap_or(now))
                }
            }
        };
        self.said = Limit { ms, search, began, ended, ended_lapsed };
        true
    }

    /// Whether the game is in a Battle Arena: the game server has it in one now (`seen`), or it still says the search
    /// it said there (the arena's room can be gone before its game knows).
    pub fn in_arena(&mut self, seen: bool) -> bool {
        if seen && self.said.search != 0 {
            self.arena = self.said.search;
        }
        self.said.search != 0 && self.said.search == self.arena
    }

    /// Whether to ask if the search the game says is a Battle Arena's: early in a search not known to be one, and once
    /// more before it is wished again (a wish in an arena would take its host out of it).
    pub fn asks_arena(&self, now: Instant) -> bool {
        let s = self.said.search;
        let early = self.heard_at.is_some_and(|at| now.saturating_duration_since(at) < ARENA_ASK);
        s != 0 && s != self.arena && (early || self.wishes(now))
    }

    /// Whether the search's limit ran out and it was not wished again yet.
    fn wishes(&self, now: Instant) -> bool {
        let s = self.said;
        s.ms != 0 && s.search != 0 && s.in_force(now).is_none() && self.lapsed != s.search
    }

    /// The end of the PONG answering a PING with a tail. `honoured`: the pairing asks [`Limits`] and the game is in no
    /// Battle Arena; else no limit is in force and no search is wished, as with a lobby that does not know of them.
    pub fn pong_tail(&mut self, honoured: bool, now: Instant) -> Vec<u8> {
        let force = self.said.in_force(now).filter(|_| honoured);
        if honoured && self.wishes(now) {
            self.lapsed = self.said.search;
            self.wish = self.wish % 255 + 1;
            self.wish_until = Some(now + WISH_FOR);
        }
        let mut out = Vec::with_capacity(AGAIN + PONG_TAIL);
        if self.wish_until.is_some_and(|until| now < until) {
            out.extend([b'M', b'S', 1, self.wish]);
        }
        let (ms, left) = force.map_or((0, 0), |(ms, left)| (ms, left.as_secs().clamp(1, 0xFFFF) as u16));
        out.extend([b'M', b'L', 1]);
        out.extend(ms.to_be_bytes());
        out.extend(left.to_be_bytes());
        out
    }
}

/// Every player's limit and own ping (as its game says it), by lobby address, for the Online mode's pairing.
///
/// Its lock is its own and taken last, with nothing held under it: the pairing asks while the NEX server's state is held,
/// so it must never wait for the lobby's.
#[derive(Debug, Default)]
pub struct Limits {
    /// Whether the pairing asks: only then is a limit said to be in force.
    on: bool,
    said: Mutex<HashMap<u32, (Limit, Option<u16>)>>,
}

impl Limits {
    pub fn new(on: bool) -> Self {
        Limits { on, said: Mutex::default() }
    }

    pub fn on(&self) -> bool {
        self.on
    }

    /// Whether Quickplay may pair the players at these two lobby addresses: each within the other's limit. Always when
    /// off; a player the lobby does not know has no limit.
    pub fn may_meet(&self, a: u32, b: u32, now: Instant) -> bool {
        if !self.on {
            return true;
        }
        let said = self.said.lock().unwrap_or_else(PoisonError::into_inner);
        match (said.get(&a), said.get(&b)) {
            (Some((la, pa)), Some((lb, pb))) => la.allows(*pb, now) && lb.allows(*pa, now),
            _ => true,
        }
    }

    /// What a player's game said with its PING: its limit (none from a game that says none, nor in a Battle Arena) and
    /// its own ping.
    pub fn heard(&self, ip: u32, m: &MaxPing, arena: bool, ping: Option<u16>) {
        let limit = if arena { Limit::default() } else { m.said };
        self.said.lock().unwrap_or_else(PoisonError::into_inner).insert(ip, (limit, ping));
    }

    pub(crate) fn forget(&self, ip: u32) {
        self.said.lock().unwrap_or_else(PoisonError::into_inner).remove(&ip);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const AT: usize = 4;

    fn ping(ms: u16, search: u8, elapsed: u16) -> Vec<u8> {
        let mut p = vec![0; AT];
        p.extend(b"ML\x01");
        p.extend(ms.to_be_bytes());
        p.push(search);
        p.extend(elapsed.to_be_bytes());
        p
    }

    fn said(ms: u16, search: u8, elapsed: u16, now: Instant) -> MaxPing {
        let mut m = MaxPing::new(0);
        assert!(m.heard(&ping(ms, search, elapsed), AT, now));
        m
    }

    fn limits(players: &[(u32, &MaxPing, Option<u16>)]) -> Limits {
        let l = Limits::new(true);
        for (ip, m, ping) in players {
            l.heard(*ip, m, false, *ping);
        }
        l
    }

    #[test]
    fn a_ping_without_the_tail_says_nothing() {
        let (mut m, now) = (MaxPing::new(0), Instant::now());
        assert!(!m.heard(&ping(50, 1, 0)[..AT + TAIL - 1], AT, now), "cut short");
        let mut other = ping(50, 1, 0);
        other[AT] = b'N';
        assert!(!m.heard(&other, AT, now), "another tail");
        assert!(m.said.in_force(now).is_none());
    }

    #[test]
    fn each_limit_counts_the_other_players_ping() {
        let now = Instant::now();
        let (strict, open) = (said(50, 1, 0, now), said(0, 1, 0, now));
        let meet = |ps: Option<u16>, po: Option<u16>| limits(&[(1, &strict, ps), (2, &open, po)]).may_meet(1, 2, now);
        assert!(meet(Some(120), Some(40)), "the strict one's own ping does not count");
        assert!(!meet(Some(20), Some(80)), "the other's does");
        assert!(meet(Some(20), Some(50)), "50 is within 50");
        assert!(meet(Some(20), None), "an unknown ping");
        assert!(limits(&[(1, &strict, Some(20))]).may_meet(1, 2, now), "a player the lobby does not know");
        let off = Limits::new(false);
        off.heard(1, &strict, false, Some(20));
        off.heard(2, &open, false, Some(80));
        assert!(off.may_meet(1, 2, now), "off");
    }

    #[test]
    fn a_player_forgotten_has_no_limit() {
        let now = Instant::now();
        let (strict, open) = (said(50, 1, 0, now), said(0, 1, 0, now));
        let l = limits(&[(1, &strict, Some(20)), (2, &open, Some(80))]);
        l.forget(1);
        assert!(l.may_meet(1, 2, now));
    }

    #[test]
    fn a_limit_holds_while_searching_for_five_minutes_of_the_search() {
        let now = Instant::now();
        let m = said(50, 1, 100, now);
        assert_eq!(m.said.in_force(now), Some((50, LAPSE - Duration::from_secs(100))), "begun before the lobby heard");
        assert!(m.said.in_force(now + Duration::from_secs(200)).is_none());
        assert!(said(50, 0, 0, now).said.in_force(now).is_none(), "not searching");
    }

    #[test]
    fn a_new_search_starts_the_time_again_the_same_one_does_not() {
        let now = Instant::now();
        let mut m = said(50, 1, 0, now);
        let later = now + Duration::from_secs(280);
        assert!(m.heard(&ping(50, 1, 0), AT, later));
        assert_eq!(m.said.in_force(later).map(|f| f.1), Some(Duration::from_secs(20)), "its elapsed is read once");
        assert!(m.heard(&ping(50, 2, 0), AT, later));
        assert_eq!(m.said.in_force(later).map(|f| f.1), Some(LAPSE));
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

    /// The NEX server places a searcher before its game says the search: its limit holds all the same.
    #[test]
    fn a_search_about_to_begin_is_limited() {
        let now = Instant::now();
        let (about, waiting) = (said(50, 0, 0, now), said(0, 4, 0, now));
        assert!(!limits(&[(1, &about, Some(20)), (2, &waiting, Some(80))]).may_meet(1, 2, now));
        assert!(limits(&[(1, &about, Some(20)), (2, &waiting, Some(40))]).may_meet(1, 2, now));
    }

    /// Asked to search again once its limit ran out, the game goes on with that search: no limit any more.
    #[test]
    fn the_search_again_after_a_limit_ran_out_is_not_limited() {
        let now = Instant::now();
        let mut m = said(50, 1, 0, now);
        let out = now + LAPSE;
        assert!(m.heard(&ping(50, 0, 0), AT, out), "the game leaves its gathering to search again");
        assert_eq!(m.said.applies(out), None);
        assert!(m.heard(&ping(50, 1, 300), AT, out + Duration::from_secs(2)), "the same search goes on");
        assert_eq!(m.said.applies(out + Duration::from_secs(2)), None);
        let mut m = said(50, 1, 0, now);
        assert!(m.heard(&ping(50, 0, 0), AT, out));
        assert_eq!(m.said.applies(out + GOES_ON), Some(50), "a search begun later is another one");
        let mut m = said(50, 1, 0, now);
        assert!(m.heard(&ping(50, 0, 0), AT, now + Duration::from_secs(60)));
        assert_eq!(m.said.applies(now + Duration::from_secs(61)), Some(50), "one whose limit held goes on with it");
    }

    #[test]
    fn a_battle_arena_is_never_limited() {
        let now = Instant::now();
        let mut host = said(50, 1, 0, now);
        assert!(host.asks_arena(now) && host.in_arena(true) && !host.asks_arena(now));
        let open = said(0, 1, 0, now);
        let l = Limits::new(true);
        l.heard(1, &host, true, Some(20));
        l.heard(2, &open, false, Some(150));
        assert!(l.may_meet(1, 2, now));
        assert!(host.in_arena(false), "the arena's room gone, its game still there: an arena all the same");
    }

    /// Asked early in each search only: the arena is there before its game says the search.
    #[test]
    fn whether_a_search_is_an_arenas_is_asked_early() {
        let now = Instant::now();
        let mut m = said(0, 1, 0, now);
        assert!(m.asks_arena(now + ARENA_ASK - Duration::from_secs(1)), "with no limit too");
        assert!(!m.asks_arena(now + ARENA_ASK));
        assert!(m.heard(&ping(0, 2, 0), AT, now + ARENA_ASK));
        assert!(m.asks_arena(now + ARENA_ASK), "another search");
        assert!(!said(0, 0, 0, now).asks_arena(now), "none");
    }

    /// Cancelled and begun again, the Quickplay after an arena keeps its own five minutes.
    #[test]
    fn a_quickplay_after_an_arena_keeps_its_time_through_another_gap() {
        let now = Instant::now();
        let mut m = said(50, 1, 0, now);
        assert!(m.in_arena(true));
        let resumed = now + Duration::from_secs(602);
        assert!(m.heard(&ping(50, 0, 0), AT, resumed - Duration::from_secs(2)));
        assert!(m.heard(&ping(50, 1, 602), AT, resumed));
        assert!(m.heard(&ping(50, 0, 0), AT, resumed + Duration::from_secs(60)));
        assert_eq!(m.said.applies(resumed + Duration::from_secs(61)), Some(50), "not run out");
        assert!(m.heard(&ping(50, 1, 664), AT, resumed + Duration::from_secs(62)));
        let left = m.said.in_force(resumed + Duration::from_secs(62)).map(|f| f.1);
        assert_eq!(left, Some(LAPSE - Duration::from_secs(62)), "the lobby's beginning, not the game's seconds");
    }

    /// An arena with the limit off, closed, the limit set and a Quickplay within 30 s: held to it, for five minutes.
    #[test]
    fn an_arena_without_a_limit_runs_nothing_out() {
        let now = Instant::now();
        let mut m = said(0, 1, 0, now);
        assert!(m.in_arena(true));
        let out = now + LAPSE * 2;
        assert!(m.heard(&ping(0, 0, 0), AT, out));
        assert!(m.heard(&ping(50, 0, 0), AT, out));
        assert_eq!(m.said.applies(out), Some(50));
        assert!(m.heard(&ping(50, 1, 600), AT, out + Duration::from_secs(2)));
        assert_eq!(m.said.in_force(out + Duration::from_secs(2)), Some((50, LAPSE)));
    }

    /// A Quickplay's limit runs out and is wished; then an arena on that search, and a Quickplay going on with it: its
    /// own five minutes, and its own wish when they run out.
    #[test]
    fn a_quickplay_after_an_arena_may_be_wished_again() {
        let now = Instant::now();
        let mut m = said(50, 1, 0, now);
        assert_eq!(m.pong_tail(true, now + LAPSE)[..2], *b"MS");
        assert!(m.in_arena(true));
        let later = now + LAPSE + Duration::from_secs(10);
        assert!(m.heard(&ping(50, 0, 0), AT, later));
        assert!(m.heard(&ping(50, 1, 0), AT, later + Duration::from_secs(1)));
        assert!(m.pong_tail(true, later + Duration::from_secs(1) + WISH_FOR).len() == PONG_TAIL);
        assert_eq!(m.pong_tail(true, later + Duration::from_secs(1) + LAPSE)[..2], *b"MS");
    }

    /// Asked once more before a wish: the arena's room may have been missed early on.
    #[test]
    fn whether_it_is_an_arena_is_asked_again_before_a_wish() {
        let now = Instant::now();
        let m = said(50, 1, 0, now);
        assert!(!m.asks_arena(now + ARENA_ASK));
        assert!(m.asks_arena(now + LAPSE));
    }

    /// After a match in an arena the game says another search: asked again, an arena again; the last runs nothing out.
    #[test]
    fn an_arenas_next_search_after_a_match_is_an_arenas_too() {
        let now = Instant::now();
        let mut m = said(50, 1, 0, now);
        assert!(m.in_arena(true));
        let later = now + LAPSE * 2;
        assert!(m.heard(&ping(50, 2, 0), AT, later));
        assert!(!m.in_arena(false) && m.asks_arena(later));
        assert!(m.in_arena(true));
        assert!(m.heard(&ping(50, 0, 0), AT, later + Duration::from_secs(1)));
        assert_eq!(m.said.applies(later + Duration::from_secs(2)), Some(50));
    }

    /// A search with no limit, the limit set, then a search within 30 s: the game goes on with the search, the limit holds.
    #[test]
    fn a_search_without_a_limit_did_not_run_one_out() {
        let now = Instant::now();
        let mut m = said(0, 1, 0, now);
        assert!(m.heard(&ping(0, 0, 0), AT, now + Duration::from_secs(60)));
        assert!(m.heard(&ping(50, 0, 0), AT, now + Duration::from_secs(61)));
        assert_eq!(m.said.applies(now + Duration::from_secs(62)), Some(50));
        let mut m = said(0, 1, 0, now);
        assert!(m.heard(&ping(0, 0, 0), AT, now + LAPSE));
        assert!(m.heard(&ping(50, 0, 0), AT, now + LAPSE));
        assert_eq!(m.said.applies(now + LAPSE), None, "five minutes of it: the search going on has no limit");
    }

    /// An arena idle for more than five minutes, closed, then Quickplay within 30 s on the same search: a new limit.
    #[test]
    fn a_quickplay_after_an_arena_begins_its_own_five_minutes() {
        let now = Instant::now();
        let mut m = said(50, 1, 0, now);
        assert!(m.in_arena(true));
        let out = now + LAPSE * 2;
        assert!(m.heard(&ping(50, 0, 0), AT, out));
        assert!(!m.in_arena(false));
        assert_eq!(m.said.applies(out), Some(50), "placed with its limit");
        assert!(m.heard(&ping(50, 1, 600), AT, out + Duration::from_secs(2)));
        assert!(!m.in_arena(false));
        let then = out + Duration::from_secs(2);
        assert_eq!(m.said.in_force(then), Some((50, LAPSE)));
        assert_eq!(m.pong_tail(true, then), [b'M', b'L', 1, 0, 50, 1, 44], "no wish");
    }

    #[test]
    fn limits_are_the_games_steps_and_a_search_is_five_minutes_at_most() {
        let now = Instant::now() + LAPSE * 2;
        assert_eq!((said(5, 1, 0, now).said.ms, said(900, 1, 0, now).said.ms), (25, 200));
        assert!(said(50, 1, 0xFFFF, now).said.in_force(now).is_none());
    }

    #[test]
    fn the_first_wish_is_the_one_after_the_given_number() {
        let now = Instant::now();
        let mut m = MaxPing::new(200);
        assert!(m.heard(&ping(50, 1, 0), AT, now));
        assert_eq!(m.pong_tail(true, now + LAPSE)[..4], [b'M', b'S', 1, 201]);
    }

    #[test]
    fn nobody_is_wished_again_without_a_limit() {
        let now = Instant::now();
        assert_eq!(said(0, 1, 0, now).pong_tail(true, now + LAPSE), b"ML\x01\0\0\0\0");
    }
}
