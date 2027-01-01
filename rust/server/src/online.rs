// SPDX-License-Identifier: GPL-3.0-or-later
// The streams come from OpenSmash-Ultimate's tools/ssbu_online_lobby.py; see README.md. Changed for OpenSmashMP in
// December 2026.
//! The game's own Online mode: the streams its NEX calls come over, handed to NobodyPlaysLonelyNow's NEX server, and who
//! plays on it. A player there is the account that joined the lobby: what the game says of itself is not looked at.

use std::collections::HashMap;
use std::future::Future;
use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::task::{ready, Context, Poll};
use std::time::{Duration, Instant};

use nex::{Accounts, Admitted, Config, Framing, Handed, Hosted};
use opensmashmp_lobby::wire::{u16_at, u32_at, GATEWAY};
use opensmashmp_lobby::{Bucket, Event, Limits, Lobby, Seat, Shown};
use opensmashmp_rules::Results;
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, ReadBuf};
use tokio::net::TcpStream;
use tokio::sync::oneshot;
use tokio::time::timeout;
use tracing::{debug, error, info};

use crate::services::Services;

/// What a game's stream starts with; then its virtual address and port, and the port it wants (big-endian).
pub const PREFACE: &[u8; 8] = b"SSBUNEX1";
const HEAD: usize = PREFACE.len() + 8;
/// The game's NEX access key, and the ports it signs in and then plays on.
pub(crate) const ACCESS_KEY: &str = "9587602b";
const SIGN_IN: u16 = 60000;
const SECURE: u16 = 60001;
/// The participation policy of an arena that only its owner's friends can join.
const FRIENDS_ONLY: u32 = 98;
/// What arena IDs are made of: nothing that looks like another (no 0, O, 1, I or Z).
pub(crate) const ARENA_IDS: &str = "23456789ABCDEFGHJKLMNPQRSTUVWXY";
/// Streams in all, and of one player (sign-in, play, and one of each still closing).
const STREAMS: usize = 4096;
const STREAMS_PER_PLAYER: usize = 4;
/// Bytes a second a stream may send (the game's calls are far less), and at once.
const RATE: (f64, f64) = (64.0 * 1024.0, 128.0 * 1024.0);
/// How long two players may still talk after one left their match: the last of it is on its way.
const STILL_TALK: Duration = Duration::from_secs(30);
const PAIRS_KEPT: usize = 4096;
/// How long after two players last talked one is still the other's opponent, for a match report.
const OPPONENT_FOR: Duration = Duration::from_secs(900);
/// Two players who talked through the relay this lately are playing.
const TALKED_LATELY: Duration = Duration::from_secs(30);
/// Who played against whom: each account's last opponent, and when they last talked.
type Opponents = Arc<Mutex<HashMap<String, (String, Instant)>>>;

pub fn locked<T>(m: &Mutex<T>) -> MutexGuard<'_, T> {
    m.lock().unwrap_or_else(PoisonError::into_inner)
}

/// A game server's rooms as the Infinity portal shows them, their players by account: [`Online::shown`], and the
/// Switch's door's (`switch.rs`).
pub fn shown(rooms: Vec<nex::rooms::Listed>, account: impl Fn(u64) -> Option<String>) -> Vec<Shown> {
    rooms
        .into_iter()
        .map(|r| Shown {
            kind: if r.made { "arena" } else { "quickplay" },
            state: if r.started.is_some() { "playing" } else { "waiting" },
            capacity: r.session.max_participants.into(),
            players: r.players.iter().filter_map(|(pid, _)| account(*pid)).collect(),
        })
        .filter(|s| !s.players.is_empty())
        .collect()
}

struct Here {
    pid: u64,
    account: String,
    /// Dropped when the player leaves: the streams then end.
    streams: Vec<oneshot::Sender<()>>,
}

/// The players of the lobby who use the Online mode, by virtual address.
///
/// Locks are taken in this order, never the other way: the lobby's, the NEX server's own, this one.
#[derive(Default)]
pub struct Players(Mutex<HashMap<u32, Here>>);

impl Players {
    pub fn account(&self, pid: u64) -> Option<String> {
        locked(&self.0).values().find(|h| h.pid == pid).map(|h| h.account.clone())
    }

    fn ip_of(&self, pid: u64) -> Option<u32> {
        locked(&self.0).iter().find(|(_, h)| h.pid == pid).map(|(ip, _)| *ip)
    }

    fn pid_at(&self, ip: u32) -> Option<u64> {
        locked(&self.0).get(&ip).map(|h| h.pid)
    }

    fn account_at(&self, ip: u32) -> Option<String> {
        locked(&self.0).get(&ip).map(|h| h.account.clone())
    }

    /// A stream of the player at `ip`: when it has to end. None: it has too many.
    pub(crate) fn enter(&self, ip: u32, pid: u64, account: &str) -> Option<oneshot::Receiver<()>> {
        let mut all = locked(&self.0);
        let here = all.entry(ip).or_insert_with(|| Here { pid, account: account.into(), streams: Vec::new() });
        here.streams.retain(|s| !s.is_closed());
        if here.streams.len() >= STREAMS_PER_PLAYER {
            return None;
        }
        let (open, ends) = oneshot::channel();
        here.streams.push(open);
        Some(ends)
    }

    fn left(&self, ip: u32) {
        locked(&self.0).remove(&ip);
    }
}

/// The NEX server's accounts: the lobby's players, and their max ping for Quickplay ([`Limits`]).
struct Lobbied(Arc<Players>, Arc<Limits>);

impl Accounts for Lobbied {
    fn sign_in(&self, _: IpAddr, _: &str, _: &str) -> Option<u64> {
        None // (only those of the lobby)
    }

    fn may_play(&self, pid: u64) -> bool {
        locked(&self.0 .0).values().any(|h| h.pid == pid)
    }

    fn admit(&self, _: IpAddr, who: &Admitted) -> Option<u64> {
        locked(&self.0 .0).values().find(|h| h.account == who.account).map(|h| h.pid)
    }

    /// Asked with the NEX server's rooms held: the players' lock, then the limits' own, one after the other.
    fn meets(&self, a: u64, b: u64) -> bool {
        let (Some(a), Some(b)) = (self.0.ip_of(a), self.0.ip_of(b)) else { return true };
        self.1.may_meet(a, b, Instant::now())
    }
}

pub struct Online {
    nex: Hosted,
    players: Arc<Players>,
    lobby: Arc<Mutex<Lobby>>,
    results: Arc<Mutex<Results>>,
    opponents: Opponents,
    /// Players whose connection dropped, for the results (which must not be waited for here).
    drops: tokio::sync::mpsc::UnboundedSender<(String, IpAddr)>,
}

impl Online {
    pub async fn new(lobby: Arc<Mutex<Lobby>>, results: Arc<Mutex<Results>>) -> io::Result<Self> {
        let players = Arc::<Players>::default();
        let config = Config {
            access_key: ACCESS_KEY.into(),
            address: Ipv4Addr::from(GATEWAY).to_string(),
            port: SECURE,
            nat_check: Vec::new(), // (the lobby answers it, on the virtual network)
            relay: None,           // (all goes through the lobby's)
            public_ip: None,
            max_connections: STREAMS,
            no_common_data: Vec::new(),
            code_alphabet: ARENA_IDS.into(),
            console_stations: None, // (PCs, all open on the lobby's virtual network)
        };
        let services = Services::new(players.clone(), results.clone());
        let limits = locked(&lobby).limits();
        let nex = Hosted::new(&config, Lobbied(players.clone(), limits), Some(Box::new(services))).await?;
        let (service, who) = (nex.service(), players.clone());
        let opponents = Opponents::default();
        let met = opponents.clone();
        let mut last = HashMap::new();
        locked(&lobby).set_together(Box::new(move |a, b| {
            let Some((pid, other)) = who.pid_at(a).zip(who.pid_at(b)) else { return false };
            let (pair, now) = ((pid.min(other), pid.max(other)), Instant::now());
            if service.may_talk(pid, other) {
                if last.len() > PAIRS_KEPT {
                    last.retain(|_, at| now.saturating_duration_since(*at) < STILL_TALK);
                }
                let fresh = last.insert(pair, now).is_none_or(|at| now.saturating_duration_since(at) > STILL_TALK / 6);
                if let (true, Some(x), Some(y)) = (fresh, who.account_at(a), who.account_at(b)) {
                    let mut met = locked(&met);
                    if met.len() > PAIRS_KEPT * 4 {
                        met.retain(|_, (_, at)| now.saturating_duration_since(*at) < OPPONENT_FOR);
                    }
                    met.insert(x.clone(), (y.clone(), now));
                    met.insert(y, (x, now));
                }
                return true;
            }
            last.get(&pair).is_some_and(|at| now.saturating_duration_since(*at) < STILL_TALK)
        }));
        // (a Battle Arena's host is told of no max ping, and never asked to search again: maxping.rs)
        let (service, who) = (nex.service(), players.clone());
        locked(&lobby).set_arena(Box::new(move |ip| {
            let Some(pid) = who.pid_at(ip) else { return false };
            service.rooms().iter().any(|r| r.made && r.players.iter().any(|(p, _)| *p == pid))
        }));
        let (drops, mut dropped) = tokio::sync::mpsc::unbounded_channel::<(String, IpAddr)>();
        let kept = results.clone();
        tokio::spawn(async move {
            while let Some((account, from)) = dropped.recv().await {
                let kept = kept.clone();
                let done = tokio::task::spawn_blocking(move || {
                    let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).map_or(0, |d| d.as_secs());
                    let settled = locked(&kept).dropped(&account, from, now as i64);
                    (account, settled)
                });
                match done.await {
                    Ok((account, Ok(settled))) if !settled.is_empty() => {
                        tracing::info!(quitter = account, matches = settled.len(), "a quit counted for the one who stayed");
                    }
                    Ok((_, Err(e))) => tracing::error!("the results: {e}"),
                    _ => {}
                }
            }
        });
        Ok(Online { nex, players, lobby, results, opponents, drops })
    }

    /// A player's connection dropped (it left the lobby), from the internet address `from`.
    pub fn departed(&self, account: String, from: IpAddr) {
        let _ = self.drops.send((account, from));
    }

    /// Whom `account` last played against, if lately.
    pub fn opponent(&self, account: &str) -> Option<String> {
        let met = locked(&self.opponents);
        met.get(account).filter(|(_, at)| at.elapsed() < OPPONENT_FOR).map(|(who, _)| who.clone())
    }

    /// Matches and arenas with more than one player in them, and the players in those.
    pub fn playing(&self) -> (usize, usize) {
        let rooms = self.nex.service().rooms();
        let full = rooms.iter().map(|r| r.players.len()).filter(|n| *n > 1);
        full.fold((0, 0), |(rooms, players), n| (rooms + 1, players + n))
    }

    /// The Online mode's arenas and matches as the Infinity portal shows them, their players by account (the caller
    /// puts the gamertags in). An arena someone opened is "arena", one a search opened "quickplay".
    pub fn shown(&self) -> Vec<Shown> {
        shown(self.nex.service().rooms(), |pid| self.players.account(pid))
    }

    /// How many of the arenas in [`Online::shown`] a stranger can walk into, full or not: one the game's own search does not
    /// hide (closed, for friends only, with a password of the server's or a codeword), without a password, and with a
    /// player on the public lobby's code.
    pub fn open_arenas(&self) -> usize {
        let lobby = locked(&self.lobby);
        let public = |pid: u64| self.players.account(pid).is_some_and(|account| lobby.in_public(&account));
        let rooms = self.nex.service().rooms();
        let open = rooms.iter().filter(|r| {
            let s = &r.session;
            r.made
                && s.open_participation
                && !s.user_password_enabled
                && !s.system_password_enabled
                && s.codeword.is_empty()
                && s.participation_policy != FRIENDS_ONLY
                && r.players.iter().any(|(pid, _)| public(*pid))
        });
        open.count()
    }

    /// The Online mode's matches under way: started, with two or more players the lobby knows, two of whom talked
    /// through the relay lately. Each: its room's id and when it started (one match of the room), its kind, and its
    /// players' accounts, in the room's order.
    pub fn under_way(&self) -> Vec<((u32, u64), &'static str, Vec<String>)> {
        let started: Vec<_> = (self.nex.service().rooms().into_iter())
            .filter_map(|r| {
                let at = r.started?;
                let players: Vec<String> = r.players.iter().filter_map(|(pid, _)| self.players.account(*pid)).collect();
                (players.len() >= 2).then(|| ((r.session.id, at), if r.made { "arena" } else { "quickplay" }, players))
            })
            .collect();
        // (no other lock held while this one is)
        let met = locked(&self.opponents);
        let talked = |a: &String, all: &[String]| {
            met.get(a).is_some_and(|(b, at)| at.elapsed() < TALKED_LATELY && all.contains(b))
        };
        started.into_iter().filter(|(_, _, players)| players.iter().any(|a| talked(a, players))).collect()
    }

    pub fn results(&self) -> Arc<Mutex<Results>> {
        self.results.clone()
    }

    /// What the lobby says happened. Called with the lobby still locked: a player who left must not come in after.
    pub fn happened(&self, event: Event) {
        match event {
            Event::Left(ip) => self.players.left(ip),
            Event::PlaysOn(ip, port) => {
                let Some(pid) = self.players.pid_at(ip) else { return };
                self.nex.service().plays_on(pid, port);
            }
        }
    }

    /// Serves a game's stream, from its preface on, until it ends. `known`: what it holds of the limits on connections
    /// nobody has said anything of yet, given back once it is a player's.
    pub async fn serve(&self, mut tcp: TcpStream, from: SocketAddr, patience: Duration, known: impl Sized) {
        let opened = timeout(patience, async {
            let mut head = [0; HEAD];
            tcp.read_exact(&mut head).await?;
            let mut first = [0];
            tcp.peek(&mut first).await?;
            Ok::<_, io::Error>((head, first[0]))
        });
        let Ok(Ok((head, first))) = opened.await else { return };
        let (ip, vport, port) = (u32_at(&head, 8), u16_at(&head, 12), u16_at(&head, 14));
        let framing = match first {
            b'G' => Framing::WebSocket,
            0x80 => Framing::Lite,
            _ => return debug!(%from, first, "neither PRUDP Lite nor a WebSocket"),
        };
        if port != SIGN_IN && port != SECURE {
            return debug!(%from, port, "a stream to a port this server has not");
        }
        let Some((seat, ends)) = self.seat(ip, from.ip()).await else {
            return info!(%from, "a game's Online stream was refused: not a player's of this lobby, or one too many");
        };
        drop(known);
        let admitted = Some(Admitted { account: seat.account, name: seat.name, partition: seat.partition });
        let peer = SocketAddr::from((Ipv4Addr::from(ip), vport));
        let stream = Stream { tcp, ends: Some(ends), budget: Bucket::new(RATE.0, RATE.1, Instant::now()) };
        if let Err(e) = self.nex.serve(stream, Handed { peer, framing, admitted }).await {
            debug!(%peer, "stream: {e}");
        }
    }

    /// The player at `ip`, who joined the lobby from `host`, with a place for one more stream.
    async fn seat(&self, ip: u32, host: IpAddr) -> Option<(Seat, oneshot::Receiver<()>)> {
        let seat = locked(&self.lobby).seat(ip, host)?;
        let (results, account) = (self.results.clone(), seat.account.clone());
        let pid = tokio::task::spawn_blocking(move || locked(&results).pid(&account)).await.ok()?;
        let pid = pid.map_err(|e| error!("the players: {e}")).ok()?;
        // (asked again: in between the player may have left)
        let lobby = locked(&self.lobby);
        let seat = lobby.seat(ip, host).filter(|s| *s == seat)?;
        let ends = self.players.enter(ip, pid, &seat.account)?;
        Some((seat, ends))
    }
}

#[cfg(test)]
impl Online {
    /// The player at `ip` opens an arena, with this `change` to what their game asks for.
    pub fn opens(&self, ip: u32, pid: u64, account: &str, change: impl FnOnce(&mut nex::MatchmakeSession)) {
        drop(self.players.enter(ip, pid, account));
        let (service, (push, _)) = (self.nex.service(), tokio::sync::mpsc::unbounded_channel());
        let peer = SocketAddr::from((Ipv4Addr::from(ip), 1));
        let client = nex::service::Client { link: pid, peer, pid: Some(pid), push, admitted: None };
        let mut w = nex::stream::Writer::new();
        w.list(&["prudp:/address=10.0.0.2;port=1;type=0"], |w, s| w.string(s));
        service.call(&client, 11, 1, &w.finish()).unwrap().unwrap();
        let mut session = nex::MatchmakeSession {
            max_participants: 4,
            participation_policy: 95,
            game_mode: 7,
            open_participation: true,
            ..Default::default()
        };
        change(&mut session);
        let mut w = nex::stream::Writer::new();
        w.structure(0, |w| {
            session.write(w);
            w.list::<u64>(&[], |w, p| w.u64(*p));
            w.u32(0);
            w.u32(0);
            w.string("");
            w.u16(1);
        });
        service.call(&client, 109, 38, &w.finish()).unwrap().unwrap();
    }
}

/// A game's connection, held to its rate. It ends, for the NEX server, when its player leaves the lobby.
struct Stream {
    tcp: TcpStream,
    ends: Option<oneshot::Receiver<()>>,
    budget: Bucket,
}

impl AsyncRead for Stream {
    fn poll_read(mut self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        if self.ends.as_mut().is_none_or(|ends| Pin::new(ends).poll(cx).is_ready()) {
            self.ends = None;
            return Poll::Ready(Ok(())); // (nothing more comes)
        }
        let before = buf.filled().len();
        ready!(Pin::new(&mut self.tcp).poll_read(cx, buf))?;
        let n = buf.filled().len() - before;
        if !self.budget.take(Instant::now(), n as f64) {
            return Poll::Ready(Err(io::Error::other("over its rate")));
        }
        Poll::Ready(Ok(()))
    }
}

impl AsyncWrite for Stream {
    fn poll_write(mut self: Pin<&mut Self>, cx: &mut Context<'_>, data: &[u8]) -> Poll<io::Result<usize>> {
        Pin::new(&mut self.tcp).poll_write(cx, data)
    }
    fn poll_flush(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.tcp).poll_flush(cx)
    }
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        Pin::new(&mut self.tcp).poll_shutdown(cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use opensmashmp_lobby::MaxPing;

    /// The rule itself is the lobby's (maxping.rs); here, that NEX's pids are asked as the lobby's addresses.
    #[test]
    fn meets_asks_the_limits_of_the_lobby_players() {
        let players = Arc::<Players>::default();
        let (a, b) = (players.enter(0x0A0D_0002, 7, "ann"), players.enter(0x0A0D_0003, 8, "bo"));
        assert!(a.is_some() && b.is_some());
        let accounts = Lobbied(players, Arc::new(Limits::new(true)));
        assert!(accounts.meets(7, 8), "nothing said of a limit");
        let (now, tail) = (Instant::now(), |ms: u16| [b'M', b'L', 1, (ms >> 8) as u8, ms as u8, 1, 0, 0]);
        let (mut strict, mut open) = (MaxPing::new(0), MaxPing::new(0));
        assert!(strict.heard(&tail(50), 0, now) && open.heard(&tail(0), 0, now));
        accounts.1.heard(0x0A0D_0002, &strict, false, Some(20));
        accounts.1.heard(0x0A0D_0003, &open, false, Some(150));
        assert!(!accounts.meets(7, 8) && !accounts.meets(8, 7), "150 ms beyond the searcher's 50");
        assert!(accounts.meets(7, 99), "a pid the lobby does not know");
        assert_eq!((accounts.0.ip_of(7), accounts.0.ip_of(99)), (Some(0x0A0D_0002), None));
    }
}