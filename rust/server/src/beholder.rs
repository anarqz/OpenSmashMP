// SPDX-License-Identifier: GPL-3.0-or-later
//! What the list of servers says of this one, where players' launchers find it. The Infinity SDK signs it with the
//! server's own key and sends it every 30 seconds, and when it changed.
//!
//! It says how many players are in the lobby (and seated at the Switch's door), and beside that: `rooms` and `playing` (the lobby's and Online mode's
//! together; `rooms` only those a stranger can walk into), `arenas` (all of them), `searching`, and `lobbyPort`, the UDP and TCP port the game plays on, at the server's host.

use std::sync::Arc;
use std::time::{Duration, Instant};

use infinity::server::{Info, MetaValue, Server};
use opensmashmp_lobby::Status;
use tokio::sync::watch;
use tracing::warn;

use crate::online::Online;
use crate::seats::Seats;

pub struct Settings {
    pub name: String,
    pub region: String,
    pub capacity: u32,
    pub port: u16,
}

/// What the list says is counted here.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct Counts {
    players: usize,
    /// Rooms a stranger can walk into, from the moment they open (one player waiting is enough; a full one counts too):
    /// the Local Wireless rooms played online and the arenas, but none of a lobby code of its own, no room whose host lets
    /// nobody in, and no arena with a password, for friends only or that the game's search hides as closed or by a codeword.
    /// The public alert that a lobby opened reads this: never a room of the Switch's door, which no player on a PC or
    /// PS5 can walk into.
    rooms: usize,
    /// All the Battle Arenas, those too.
    arenas: usize,
    /// Players looking for a Quickplay match now.
    searching: usize,
    playing: usize,
}

impl Counts {
    /// What the lobby and the Online mode count; and the players on a Switch with a seat, who are in no lobby.
    fn of(s: Status, online: &Online, on_switch: usize) -> Counts {
        let shown = online.shown();
        let arenas = shown.iter().filter(|r| r.kind == "arena").count();
        // (a Quickplay search of the Online mode waits alone in a room the search opened)
        let alone = shown.iter().filter(|r| r.kind == "quickplay" && r.state == "waiting" && r.players.len() == 1).count();
        let (_, online_playing) = online.playing();
        Counts {
            players: s.online + on_switch,
            rooms: s.public_rooms + online.open_arenas(),
            arenas,
            searching: s.searching + alone,
            playing: s.playing + online_playing,
        }
    }
}

impl Settings {
    fn info(&self, c: Counts) -> Info {
        let details = [
            ("rooms", c.rooms),
            ("arenas", c.arenas),
            ("searching", c.searching),
            ("playing", c.playing),
            ("lobbyPort", self.port.into()),
        ];
        Info {
            name: self.name.clone(),
            region: self.region.clone(),
            players: c.players as u32,
            max: self.capacity,
            details: details.into_iter().map(|(k, n)| (k.into(), MetaValue::Int(n as i64))).collect(),
        }
    }

    /// Runs for good. `seats`: those of the Switch's door, if the server has one.
    pub async fn keep(
        self,
        server: Arc<Server>,
        status: watch::Receiver<Status>,
        online: Arc<Online>,
        seats: Option<Arc<Seats>>,
    ) {
        let mut every = tokio::time::interval(Duration::from_secs(1));
        let mut listed = true;
        loop {
            every.tick().await;
            let s = *status.borrow();
            let on_switch = seats.as_ref().map_or(0, |seats| seats.accounts(Instant::now()).len());
            let taken = server.announce(self.info(Counts::of(s, &online, on_switch))) == infinity::code::OK;
            if listed && !taken {
                warn!("not listed: --name, --region or --endpoint is not one the list takes (a public https:// address)");
            }
            listed = taken;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::online::locked;
    use opensmashmp_lobby::{ticket, wire, Lobby, Options};
    use opensmashmp_rules::Results;
    use std::sync::Mutex;
    use std::time::Instant;

    const SECRET: &[u8] = b"a test secret, of these tests only";

    /// A player joins `lobby` with a lobby code: their virtual address.
    fn joined(lobby: &Mutex<Lobby>, name: &str, port: u16, code: &str) -> u32 {
        let (mut lobby, at, now) = (locked(lobby), ([192, 0, 2, 1], port).into(), Instant::now());
        let t = ticket::sign(SECRET, &format!("{name}|{name}|9999999999"));
        let join = wire::Out::new(wire::V2, wire::JOIN).u64(7).field(code.as_bytes(), 32).field(b"", 32);
        let join = join.field(opensmashmp_lobby::GAME_BUILD.as_bytes(), 40).bytes(b"WS").u32(1).u8(0);
        let join = join.bytes(b"TK").u16(t.len() as u16).bytes(t.as_bytes()).bytes(b"CV").u16(2).done();
        lobby.received(&join, at, now);
        let welcome = lobby.take_out().pop().unwrap().1;
        let cookie = wire::u64_at(&welcome, 16);
        lobby.received(&wire::Out::new(wire::V2, wire::PING).u64(7).u64(1).u64(cookie).u16(9).done(), at, now);
        wire::u32_at(&welcome, 12)
    }

    #[tokio::test]
    async fn rooms_are_those_a_stranger_can_walk_into() {
        let lobby = Arc::new(Mutex::new(Lobby::new(Options::new(SECRET.to_vec()))));
        let online = Online::new(lobby.clone(), Arc::new(Mutex::new(Results::in_memory().unwrap()))).await.unwrap();
        let count = || {
            let c = Counts::of(Status { rooms: 5, public_rooms: 2, ..Status::default() }, &online, 0);
            (c.rooms, c.arenas)
        };
        assert_eq!(count(), (2, 0), "Local Wireless rooms");
        let with_switch = Counts::of(Status { online: 3, public_rooms: 2, ..Status::default() }, &online, 2);
        assert_eq!(with_switch.players, 5, "and the players on a Switch with a seat");
        assert_eq!((with_switch.rooms, with_switch.arenas), (2, 0), "no room of the Switch's door: its players are not in them");
        type Change = fn(&mut nex::MatchmakeSession);
        let arenas: [(&str, Change, usize); 8] = [
            ("smash", |_| {}, 3),
            ("smash", |s| s.user_password = "1234".into(), 3), // (its flag stays off, as the game sends it)
            ("smash", |s| s.participation_policy = 98, 3),     // (friends only)
            ("smash", |s| s.system_password_enabled = true, 3),
            ("smash", |s| s.codeword = "word".into(), 3),
            ("smash", |s| s.open_participation = false, 3),
            ("friends", |_| {}, 3),
            ("smash", |_| {}, 4),
        ];
        for (n, (code, change, rooms)) in arenas.into_iter().enumerate() {
            let name = format!("p{n}");
            let ip = joined(&lobby, &name, 1000 + n as u16, code);
            online.opens(ip, n as u64 + 1, &name, change);
            assert_eq!(count(), (rooms, n + 1), "arena {n}");
        }
    }

    #[test]
    fn the_details_fit_what_players_can_read() {
        let s = Settings { name: "OpenSmashMP".into(), region: "sa-east".into(), capacity: 1000, port: 39421 };
        let most = 999_999;
        let i = s.info(Counts { players: 3, rooms: most, arenas: most, searching: most, playing: most });
        assert_eq!((i.players, i.max), (3, 1000));
        let text = serde_json::to_string(&i.details).unwrap();
        assert!(text.contains("\"lobbyPort\":39421") && text.len() <= infinity::listing::DATA, "{text}");
        assert!(!text.contains("switch"), "the rooms are the lobby's and the Online mode's only: {text}");
    }
}
