// SPDX-License-Identifier: GPL-3.0-or-later
//! Signing in with an Infinity account: the player's pass in, a lobby ticket out.
//!
//! `POST /signin/v1/ticket`, with `Authorization: Bearer <pass>` and no body, answers `{"ticket", "expires", "name"}`:
//! a lobby ticket ([`opensmashmp_lobby::ticket`]) for the pass's account, under its gamertag, for
//! [`Players::ticket_secs`]. The pass (an identity token) must be made out to this server, by any of its addresses.
//!
//! A Nintendo Switch has no launcher to do that, and its game no lobby connection. With the Switch's door open
//! (`switch.rs`), the Infinity SDK's patch takes a seat instead ([`crate::seats`]), here too:
//!
//! - `GET /seat/v1/status`: `{"lobbyEndpoint", "lobbyCa"}`, where the game's Online mode is for a Switch (`ip:port`) and
//!   the certificate it shows there (PEM);
//! - `POST /seat/v1/sessions` with `{"identityToken": <pass>}`: 201 and `{"sessionId", "sessionKey", "token",
//!   "nextPollMs"}`, the token being the lobby ticket the game signs in with; 503 when the server is full;
//! - `GET /seat/v1/sessions/ID` with `Authorization: Bearer <sessionKey>`, every `nextPollMs`: the seat is kept, and
//!   answers `{"sessionId", "token", "nextPollMs"}` with a new ticket; 404 once the seat is over;
//! - `DELETE /seat/v1/sessions/ID`, the same way: 204, the seat is given up.
//!
//! This is served on a listener of its own, on this machine only: an HTTPS front sends it there, so passes never cross
//! the internet in the clear and the lobby's public port never takes one.
//!
//! The Infinity SDK checks the pass, and asks every 30 seconds which of those who signed in may not play any more
//! (banned, account deleted). They are barred ([`Players::keep`]): put out of the lobby, and the tickets they still hold
//! are refused. A new sign-in, which the network allows only once they may play, lifts it.

use std::collections::HashMap;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use axum::extract::{Path, Request, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Extension, Router};
use infinity::{code, server::Server};
use opensmashmp_lobby::{ticket, Bucket, Caller, Lobby};
use serde_json::{json, Value};
use tokio::net::TcpListener;
use tracing::{info, warn};

use crate::online::locked;
use crate::pages::From;
use crate::seats::{Seats, KEEP_MS};

/// Tickets a second from one address, and how many at once.
const PER_ADDRESS: (f64, f64) = (1.0, 20.0);
/// For one account: one every 10 seconds, 6 at once (the game asks again only when its ticket is near its end).
const PER_ACCOUNT: (f64, f64) = (0.1, 6.0);
const MAX_KEPT: usize = 4096;

/// A seat's calls a second from one address, and how many at once (each console keeps its seat every 10 seconds).
const SEATS_PER_ADDRESS: (f64, f64) = (2.0, 40.0);
/// The longest body taken: a pass in a few words of JSON.
const MAX_BODY: usize = 4096;

/// How long a sign-in waits for the network's keys, when it names one that is not here yet (the server just started, or the
/// network has a new key). The launcher gives up after 10 seconds, and starts the game offline.
const KEYS_WAIT: Duration = Duration::from_secs(6);

/// How long passes made before the network said no to a player are refused: none is good for longer.
const REFUSED_FOR: u64 = 24 * 3600;

/// The players who signed in here.
pub struct Players {
    /// This server by each of its addresses. A pass is good at one of them.
    servers: Vec<Arc<Server>>,
    ticket_secs: u64,
    /// Each one's account, and until when their last ticket holds (unix seconds).
    seated: Mutex<HashMap<String, u64>>,
    /// The accounts of those who may not play any more, and since when (unix seconds): a pass for another address, from
    /// before that, is no way back in.
    gone: Mutex<HashMap<String, u64>>,
}

fn unix() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs())
}

impl Players {
    pub fn new(servers: Vec<Arc<Server>>, ticket_secs: u64) -> Self {
        Players { servers, ticket_secs, seated: Mutex::default(), gone: Mutex::default() }
    }

    fn seated(&self) -> std::sync::MutexGuard<'_, HashMap<String, u64>> {
        self.seated.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Whose pass this is.
    async fn check(&self, pass: &str) -> Result<infinity::token::Player, i32> {
        let until = Instant::now() + KEYS_WAIT;
        loop {
            let mut no = code::REFUSED;
            for server in &self.servers {
                match server.check(pass) {
                    Ok(who) if locked(&self.gone).get(&who.id).is_some_and(|at| who.since <= *at) => {
                        return Err(code::REFUSED)
                    }
                    Err(code::WAIT) => no = code::WAIT,
                    Err(_) => {}
                    good => return good,
                }
            }
            if no != code::WAIT || Instant::now() >= until {
                return Err(no);
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
    }

    /// The player of this good pass has a ticket until `until`. The server of the address it is for asks about them; so do
    /// those of the others they came by: each asks in its own time, and none is to be dodged by coming to another.
    fn entered(&self, pass: &str, account: &str, until: u64) {
        let mut seated = self.seated();
        for server in &self.servers {
            server.entered(pass); // (the others do not take it)
        }
        seated.insert(account.into(), until);
    }

    /// Nobody asks about `account` any more.
    fn left(&self, account: &str) {
        for server in &self.servers {
            server.left(account);
        }
    }

    /// Those who are not in the lobby, and whose tickets have ended, are not asked about any more.
    fn forget(&self, in_lobby: &[String], now: u64) {
        self.seated().retain(|account, until| {
            let stays = *until > now || in_lobby.contains(account);
            if !stays {
                self.left(account);
            }
            stays
        });
    }

    /// Runs for good: the players who may not play any more are barred, and lose their seat if they play on a Switch.
    pub async fn keep(self: Arc<Self>, lobby: Arc<Mutex<Lobby>>, seats: Option<Arc<Seats>>) {
        let mut every = tokio::time::interval(Duration::from_secs(1));
        loop {
            every.tick().await;
            while let Some(gone) = self.servers.iter().find_map(|s| s.gone()) {
                let now = unix();
                let mut all = locked(&self.gone);
                all.retain(|_, at| *at + REFUSED_FOR > now);
                all.insert(gone.id.clone(), now);
                drop(all);
                let was_in = locked(&lobby).bar(&gone.id, now + self.ticket_secs + 60);
                let mut seated = self.seated();
                seated.remove(&gone.id);
                self.left(&gone.id);
                drop(seated);
                let was_in = seats.as_ref().is_some_and(|s| s.end(&gone.id)) || was_in;
                info!(account = gone.id, name = gone.name, was_in, "may not play any more: barred");
            }
            let mut here = locked(&lobby).accounts();
            here.extend(seats.iter().flat_map(|s| s.accounts(Instant::now())));
            self.forget(&here, unix());
        }
    }
}

/// What the seat routes say of the Switch's door, and the seats it lets in.
#[derive(Clone)]
pub struct Door {
    pub seats: Arc<Seats>,
    /// Where a Switch's game reaches the Online mode, `ip:port`.
    pub endpoint: String,
    /// The certificate it shows there (PEM), which is its own authority.
    pub authority: String,
}

struct Shared {
    players: Arc<Players>,
    secret: Vec<u8>,
    rates: Mutex<HashMap<String, Bucket>>,
    lobby: Option<Arc<Mutex<Lobby>>>,
    door: Option<Door>,
}

impl Shared {
    fn allowed(&self, key: String, (rate, burst): (f64, f64), now: Instant) -> bool {
        let mut rates = self.rates.lock().unwrap_or_else(|p| p.into_inner());
        if rates.len() > MAX_KEPT {
            rates.retain(|_, b| b.idle_for(now).as_secs_f64() < 60.0);
        }
        rates.entry(key).or_insert_with(|| Bucket::new(rate, burst, now)).take(now, 1.0)
    }

    /// A sign-in counted against its caller for flooding ([`opensmashmp_lobby::flood`]): before the token is read, its
    /// address; then its account, which a timeout for flooding keeps from signing in.
    fn counted(&self, who: Caller<'_>, now: Instant) -> Result<(), Refused> {
        let Some(lobby) = &self.lobby else { return Ok(()) };
        locked(lobby)
            .call(who, "signin", now)
            .map_err(|_| Refused(StatusCode::TOO_MANY_REQUESTS, "too many calls to the server: try again later"))
    }
}

/// An answer that is not a ticket.
struct Refused(StatusCode, &'static str);

impl IntoResponse for Refused {
    fn into_response(self) -> Response {
        (self.0, [(header::CONTENT_TYPE, "application/json")], json!({"error": self.1}).to_string()).into_response()
    }
}

/// `door`: the Switch's, when the server has one; without it there are no seat routes.
pub fn router(players: Arc<Players>, secret: Vec<u8>, lobby: Arc<Mutex<Lobby>>, door: Option<Door>) -> Router {
    let seats = door.is_some();
    let shared = Shared { players, secret, rates: Mutex::default(), lobby: Some(lobby), door };
    let none = || async { Refused(StatusCode::NOT_FOUND, "not found") };
    let method = || async { Refused(StatusCode::METHOD_NOT_ALLOWED, "method not allowed") };
    let mut router = Router::new().route("/signin/v1/ticket", post(signed_in).fallback(method));
    if seats {
        router = router
            .route("/seat/v1/status", get(seat_status).fallback(method))
            .route("/seat/v1/sessions", post(seat_taken).fallback(method))
            .route("/seat/v1/sessions/:id", get(seat_kept).delete(seat_left).fallback(method));
    }
    router
        .fallback(none)
        .layer(axum::extract::DefaultBodyLimit::max(MAX_BODY))
        .layer(axum::middleware::from_fn(whose))
        .with_state(Arc::new(shared))
}

/// The caller's address: as the HTTPS front on this machine names it (it sets `CF-Connecting-IP` to the peer it took
/// the request from), or the connection's.
async fn whose(Extension(From(peer)): Extension<From>, mut request: Request, next: Next) -> Response {
    let ip = caller(peer, request.headers());
    request.extensions_mut().insert(From(ip));
    next.run(request).await
}

fn caller(peer: IpAddr, headers: &HeaderMap) -> IpAddr {
    let named = |name: &str| {
        let value = headers.get_all(name).iter().next_back()?.to_str().ok()?;
        value.rsplit(',').next()?.trim().parse::<IpAddr>().ok()
    };
    let front = peer.is_loopback().then(|| named("cf-connecting-ip").or_else(|| named("x-forwarded-for"))).flatten();
    front.unwrap_or(peer)
}

fn bearer(headers: &HeaderMap) -> Option<&str> {
    let value = headers.get(header::AUTHORIZATION)?.to_str().ok()?;
    let (scheme, token) = value.split_once(' ')?;
    scheme.eq_ignore_ascii_case("bearer").then_some(token.trim()).filter(|t| !t.is_empty())
}

/// The lobby ticket of a signed-in player, as the lobby reads it.
fn ticket_for(secret: &[u8], who: &infinity::token::Player, now: u64, secs: u64) -> Option<(String, u64)> {
    let (account, name, expires) = (who.id.as_str(), who.name.as_str(), now + secs);
    let signed = ticket::sign(secret, &format!("{account}|{name}|{expires}|{now}|{}", who.platform));
    let read = ticket::check(secret, Some(signed.as_bytes()), now).ok()?;
    (read.account == account && read.name == name).then_some((signed, expires))
}

async fn signed_in(State(shared): State<Arc<Shared>>, Extension(From(ip)): Extension<From>, headers: HeaderMap) -> Response {
    match ticket(&shared, ip, &headers).await {
        Ok(answer) => {
            ([(header::CONTENT_TYPE, "application/json"), (header::CACHE_CONTROL, "no-store")], answer.to_string())
                .into_response()
        }
        Err(refused) => refused.into_response(),
    }
}

async fn ticket(shared: &Shared, ip: IpAddr, headers: &HeaderMap) -> Result<Value, Refused> {
    let (who, signed, expires) = admit(shared, ip, bearer(headers)).await?;
    info!(name = who.name, %ip, "signed in");
    Ok(json!({"ticket": signed, "expires": expires, "name": who.name}))
}

/// Who signs in from `ip` with this pass, their lobby ticket and when it ends. From then on the network is asked whether
/// they still may play.
async fn admit(shared: &Shared, ip: IpAddr, pass: Option<&str>) -> Result<(infinity::token::Player, String, u64), Refused> {
    let now = Instant::now();
    if !shared.allowed(format!("ip {ip}"), PER_ADDRESS, now) {
        return Err(Refused(StatusCode::TOO_MANY_REQUESTS, "too many requests"));
    }
    shared.counted(Caller::Address(ip), now)?;
    let pass = pass.ok_or(Refused(StatusCode::UNAUTHORIZED, "no identity token"))?;
    let players = &shared.players;
    let who = players.check(pass).await.map_err(|e| match e {
        code::WAIT => Refused(StatusCode::SERVICE_UNAVAILABLE, "sign-in is unavailable: try again later"),
        _ => Refused(StatusCode::UNAUTHORIZED, "the identity token is not valid here, or has expired"),
    })?;
    // What is kept for a player is kept under the account id; the gamertag can change hands.
    let account = who.id.as_str();
    if !shared.allowed(format!("account {account}"), PER_ACCOUNT, now) {
        return Err(Refused(StatusCode::TOO_MANY_REQUESTS, "too many requests"));
    }
    shared.counted(Caller::Player { account, name: &who.name, from: ip }, now)?;
    let (signed, expires) = ticket_for(&shared.secret, &who, unix(), players.ticket_secs)
        .ok_or(Refused(StatusCode::FORBIDDEN, "this account cannot play here"))?;
    players.entered(pass, account, expires);
    if let Some(lobby) = &shared.lobby {
        locked(lobby).unbar(account); // (the network gave them a new pass: they may play)
    }
    Ok((who, signed, expires))
}

// ---- The seats of players on a Switch ----

type Seated = State<Arc<Shared>>;

fn said(status: StatusCode, answer: &Value) -> Response {
    (status, [(header::CONTENT_TYPE, "application/json"), (header::CACHE_CONTROL, "no-store")], answer.to_string())
        .into_response()
}

impl Shared {
    /// The Switch's door, for a seat's call from `ip` that is not one too many.
    fn door_for(&self, ip: IpAddr) -> Result<&Door, Refused> {
        let now = Instant::now();
        if !self.allowed(format!("seat {ip}"), SEATS_PER_ADDRESS, now) {
            return Err(Refused(StatusCode::TOO_MANY_REQUESTS, "too many requests"));
        }
        self.counted(Caller::Address(ip), now)?;
        self.door.as_ref().ok_or(Refused(StatusCode::NOT_FOUND, "not found"))
    }

    /// What a seat's holder is told each time: the ticket its game signs in with next, and when to say it is still there.
    fn seat_answer(&self, id: &str, who: &infinity::token::Player) -> Result<Value, Refused> {
        let (ticket, _) = ticket_for(&self.secret, who, unix(), self.players.ticket_secs)
            .ok_or(Refused(StatusCode::FORBIDDEN, "this account cannot play here"))?;
        Ok(json!({"sessionId": id, "token": ticket, "nextPollMs": KEEP_MS}))
    }
}

async fn seat_status(State(shared): Seated, Extension(From(ip)): Extension<From>) -> Response {
    match shared.door_for(ip) {
        Ok(door) => said(StatusCode::OK, &json!({"lobbyEndpoint": door.endpoint, "lobbyCa": door.authority})),
        Err(refused) => refused.into_response(),
    }
}

async fn seat_taken(State(shared): Seated, Extension(From(ip)): Extension<From>, body: String) -> Response {
    match take_seat(&shared, ip, &body).await {
        Ok(answer) => said(StatusCode::CREATED, &answer),
        Err(refused) => refused.into_response(),
    }
}

async fn take_seat(shared: &Shared, ip: IpAddr, body: &str) -> Result<Value, Refused> {
    let door = shared.door_for(ip)?;
    let asked: Value = serde_json::from_str(body).map_err(|_| Refused(StatusCode::BAD_REQUEST, "not JSON"))?;
    let (who, _, _) = admit(shared, ip, asked["identityToken"].as_str()).await?;
    // (what its game runs on is the console, whatever the pass says)
    let who = infinity::token::Player { platform: infinity::token::SWITCH, ..who };
    let (id, key) = (door.seats.take(who.clone(), Instant::now()))
        .ok_or(Refused(StatusCode::SERVICE_UNAVAILABLE, "the server is full: try again later"))?;
    let mut answer = shared.seat_answer(&id, &who)?;
    answer["sessionKey"] = json!(key);
    info!(name = who.name, %ip, "signed in, from a Switch");
    Ok(answer)
}

/// The seat `id` kept by whoever holds its key.
fn keep_seat(shared: &Shared, ip: IpAddr, id: &str, headers: &HeaderMap) -> Result<Value, Refused> {
    let door = shared.door_for(ip)?;
    let who = bearer(headers).and_then(|key| door.seats.keep(id, key, Instant::now()));
    shared.seat_answer(id, &who.ok_or(Refused(StatusCode::NOT_FOUND, "no such seat"))?)
}

async fn seat_kept(
    State(shared): Seated,
    Extension(From(ip)): Extension<From>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Response {
    match keep_seat(&shared, ip, &id, &headers) {
        Ok(answer) => said(StatusCode::OK, &answer),
        Err(refused) => refused.into_response(),
    }
}

async fn seat_left(
    State(shared): Seated,
    Extension(From(ip)): Extension<From>,
    Path(id): Path<String>,
    headers: HeaderMap,
) -> Response {
    match shared.door_for(ip) {
        Ok(door) if bearer(&headers).is_some_and(|key| door.seats.leave(&id, key)) => StatusCode::NO_CONTENT.into_response(),
        Ok(_) => Refused(StatusCode::NOT_FOUND, "no such seat").into_response(),
        Err(refused) => refused.into_response(),
    }
}

/// Serves `router` on `at`, which must be on this machine.
pub async fn listen(at: SocketAddr) -> io::Result<TcpListener> {
    if !at.ip().is_loopback() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "it takes identity tokens: on this machine only (127.0.0.1)",
        ));
    }
    TcpListener::bind(at).await
}

pub async fn serve(tcp: TcpListener, router: Router) {
    loop {
        match tcp.accept().await {
            Ok((stream, from)) => {
                tokio::spawn(crate::net::http(stream, from, router.clone()));
            }
            Err(e) => {
                warn!("sign-in: {e}");
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::Json;
    use ed25519_dalek::SigningKey;
    use identity_token::Issuer;
    use infinity::server::Config;
    use std::sync::atomic::{AtomicBool, Ordering::Relaxed};

    const SECRET: &[u8] = b"a test secret, of these tests only";
    const ME: &str = "https://opensmashmp.example.net";
    /// Its other address.
    const ALSO: &str = "https://opensmashmp.example.org";
    const UID: &str = "0123456789abcdef0123456789abcdef";
    const IP: IpAddr = IpAddr::V4(std::net::Ipv4Addr::new(203, 0, 113, 5));

    /// This server, and the network it asks: a made-up one on this computer.
    struct Here {
        s: Shared,
        issuer: Issuer,
        dir: std::path::PathBuf,
        /// Whether Bob is banned.
        banned: Arc<AtomicBool>,
        /// The addresses the network was asked about, once for each time.
        asked: Arc<Mutex<Vec<String>>>,
    }

    impl Drop for Here {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    async fn here(name: &str) -> Here {
        here_at(name, &[ME]).await
    }

    async fn here_at(name: &str, addresses: &[&str]) -> Here {
        let tcp = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let network = format!("http://{}", tcp.local_addr().unwrap());
        let issuer = Issuer::new(&network, "k1", SigningKey::from_bytes(&[7; 32]), 600);
        let keys = json!({"issuer": network, "keys": [{"kid": "k1", "publicKey": issuer.public_key_b64()}]});
        let (banned, asked) = (Arc::new(AtomicBool::new(true)), Arc::<Mutex<Vec<String>>>::default());
        let (ban, heard) = (banned.clone(), asked.clone());
        // (it cannot read the others' passes: that puts nobody out)
        let check = |Json(b): Json<Value>| async move {
            locked(&heard).push(b["aud"].as_str().unwrap().into());
            let bobs = |t: &Value| infinity::token::account_of(t.as_str().unwrap()).as_deref() == Some("bob");
            let all = b["tokens"].as_array().unwrap();
            let at = all.iter().position(bobs).filter(|_| ban.load(Relaxed));
            let gone: Vec<Value> = at.into_iter().map(|n| json!({"index": n, "name": "Bob", "reason": "BANNED"})).collect();
            Json(json!({"gone": gone, "unread": (0..all.len()).filter(|n| Some(*n) != at).collect::<Vec<_>>()}))
        };
        let app = Router::new()
            .route("/identity/v1/keys", get(|| async { Json(keys) }))
            .route("/identity/v1/seats/check", post(check));
        tokio::spawn(async move { axum::serve(tcp, app).await });
        let dir = std::env::temp_dir().join(format!("opensmashmp-signin-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let server = |(n, address): (usize, &&str)| {
            let config = Config {
                game: "opensmashmp".into(),
                version: "1".into(),
                address: address.to_string(),
                key_file: dir.join(format!("server.key{n}")),
                identity: network.clone(),
                ..Config::default()
            };
            Arc::new(Server::open(config).unwrap())
        };
        let players = Arc::new(Players::new(addresses.iter().enumerate().map(server).collect(), 600));
        let s = Shared { players, secret: SECRET.to_vec(), rates: Mutex::default(), lobby: None, door: None };
        let h = Here { s, issuer, dir, banned, asked };
        // (the network's keys are still on their way: a sign-in waits for them)
        for address in addresses {
            let first = h.issuer.sign("x", "x", "First", address, unix());
            assert_eq!(h.s.players.check(&first).await.unwrap().name, "First");
        }
        h
    }

    fn asking(token: &str) -> HeaderMap {
        let mut h = HeaderMap::new();
        h.insert(header::AUTHORIZATION, format!("Bearer {token}").parse().unwrap());
        h
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_pass_becomes_a_ticket() {
        let h = here("ticket").await;
        let answer = ticket(&h.s, IP, &asking(&h.issuer.sign("ann", UID, "Ann", ME, unix()))).await.ok().unwrap();
        let t = answer["ticket"].as_str().unwrap();
        assert!(t.len() <= ticket::MAX);
        let player = ticket::check(SECRET, Some(t.as_bytes()), unix()).unwrap();
        assert_eq!((player.account.as_str(), player.name.as_str()), (UID, "Ann"));
        assert_eq!(answer["name"], "Ann");
        assert!(answer["expires"].as_u64().unwrap() >= unix() + 590);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn only_good_passes_for_this_server() {
        let h = here("only").await;
        let (now, issuer) = (unix(), &h.issuer);
        let other = Issuer::new(issuer.iss(), "k1", SigningKey::from_bytes(&[8; 32]), 600);
        let foreign = Issuer::new("https://id.elsewhere.net", "k1", SigningKey::from_bytes(&[7; 32]), 600);
        for (token, why) in [
            (issuer.sign("ann", UID, "Ann", "https://another.example.net", now), StatusCode::UNAUTHORIZED),
            (issuer.sign("ann", UID, "Ann", ALSO, now), StatusCode::UNAUTHORIZED),
            (issuer.sign("ann", UID, "Ann", ME, now - 3600), StatusCode::UNAUTHORIZED),
            (other.sign("ann", UID, "Ann", ME, now), StatusCode::UNAUTHORIZED),
            (foreign.sign("ann", UID, "Ann", ME, now), StatusCode::UNAUTHORIZED),
            (issuer.sign("ann", "", "Ann", ME, now), StatusCode::UNAUTHORIZED),
            ("nplnid1.x.y".into(), StatusCode::UNAUTHORIZED),
            (issuer.sign("ann", "not|an|id", "Ann", ME, now), StatusCode::FORBIDDEN),
            (issuer.sign("ann", UID, "Ann|x", ME, now), StatusCode::FORBIDDEN),
        ] {
            assert_eq!(ticket(&h.s, IP, &asking(&token)).await.err().unwrap().0, why, "{token}");
        }
        assert_eq!(ticket(&h.s, IP, &HeaderMap::new()).await.err().unwrap().0, StatusCode::UNAUTHORIZED);
    }

    #[test]
    fn a_ticket_keeps_the_platform() {
        let ann = infinity::token::Player { id: UID.into(), name: "Ann".into(), since: 0, until: 0, platform: 3 };
        let (t, _) = ticket_for(SECRET, &ann, unix(), 600).unwrap();
        assert_eq!(ticket::check(SECRET, Some(t.as_bytes()), unix()).unwrap().platform, 3);
    }

    /// Infinity signs as either, by the address it was asked at: released launchers use both.
    #[test]
    fn both_of_infinitys_addresses_sign() {
        for identity in [infinity::IDENTITY, "https://id.anarqz.dev"] {
            let mut ring = infinity::token::Keyring::new(identity);
            for iss in [infinity::IDENTITY, "https://id.anarqz.dev"] {
                let issuer = Issuer::new(iss, "k1", SigningKey::from_bytes(&[7; 32]), 600);
                assert!(ring.fill(&json!({"keys": [{"kid": "k1", "publicKey": issuer.public_key_b64()}]})));
                let pass = issuer.sign("ann", UID, "Ann", ME, 1000);
                assert_eq!(ring.check(&pass, ME, "opensmashmp", 1100).unwrap().id, UID, "{iss} at {identity}");
            }
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn not_too_often() {
        let h = here("often").await;
        let pass = asking(&h.issuer.sign("ann", UID, "Ann", ME, unix()));
        let mut answers = 0;
        for _ in 0..7 {
            answers += u32::from(ticket(&h.s, IP, &pass).await.is_ok());
        }
        assert_eq!(answers, 6, "an account: 6 at once");
    }

    /// Whose the ticket is that a pass for `address` gives.
    async fn ticket_at(h: &Here, uid: &str, address: &str, at: u64) -> Result<String, StatusCode> {
        let answer = ticket(&h.s, IP, &asking(&h.issuer.sign(uid, uid, "Ann", address, at))).await.map_err(|r| r.0)?;
        Ok(ticket::check(SECRET, answer["ticket"].as_str().map(str::as_bytes), unix()).unwrap().account)
    }

    /// Waits until the network was asked about who plays at `address`.
    async fn asked_about(h: &Here, address: &str) {
        for _ in 0..100 {
            if locked(&h.asked).iter().any(|a| a == address) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        panic!("not asked about {address}");
    }

    fn kept(h: &Here) -> tokio::task::JoinHandle<()> {
        let lobby = Lobby::new(opensmashmp_lobby::Options::new(SECRET.to_vec()));
        tokio::spawn(h.s.players.clone().keep(Arc::new(Mutex::new(lobby)), None))
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn either_address_is_this_server() {
        let h = here_at("either", &[ME, ALSO]).await;
        let seats = |account| [0, 1].map(|n: usize| h.s.players.servers[n].ticket(account).is_some());
        for (address, seated) in [(ME, [true, false]), (ALSO, [true, true]), (ME, [true, true])] {
            assert_eq!(ticket_at(&h, UID, address, unix()).await.unwrap(), UID, "{address}");
            assert_eq!(seats(UID), seated, "asked about wherever they came by");
        }
        assert_eq!(h.s.players.seated().len(), 1);
        for (address, at) in [("https://another.example.net", unix()), (ALSO, unix() - 3600)] {
            assert_eq!(ticket_at(&h, UID, address, at).await, Err(StatusCode::UNAUTHORIZED), "{address}");
        }
        for address in [ALSO, ME, ALSO] {
            assert!(ticket_at(&h, UID, address, unix()).await.is_ok());
        }
        for address in [ME, ALSO] {
            let refused = ticket_at(&h, UID, address, unix()).await;
            assert_eq!(refused, Err(StatusCode::TOO_MANY_REQUESTS), "6 at once for an account, over both");
        }
        h.s.players.forget(&[], unix() + 3600);
        assert_eq!(seats(UID), [false, false]);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_ban_holds_at_either_address() {
        for (name, address, other) in [("ban", ME, ALSO), ("ban-also", ALSO, ME)] {
            let h = here_at(name, &[ME, ALSO]).await;
            assert!(ticket_at(&h, "bob", address, unix()).await.is_ok());
            let kept = kept(&h);
            for _ in 0..350 {
                if h.s.players.seated().is_empty() {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(100)).await;
            }
            kept.abort();
            for from_before in [address, other] {
                let refused = ticket_at(&h, "bob", from_before, unix() - 40).await;
                assert_eq!(refused, Err(StatusCode::UNAUTHORIZED), "{from_before}");
            }
            assert!(ticket_at(&h, "bob", other, unix() + 5).await.is_ok(), "a new one: they may play again");
        }
    }

    /// Each address asks every 30 seconds, not at the same moment: Bob is always at the one that has just asked.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_ban_is_not_dodged_between_the_addresses() {
        let h = here_at("dodge", &[ME, ALSO]).await;
        h.banned.store(false, Relaxed);
        let (kept, before) = (kept(&h), unix() - 5);
        assert!(ticket_at(&h, "ann", ME, before).await.is_ok());
        asked_about(&h, ME).await;
        let start = Instant::now();
        tokio::time::sleep(Duration::from_secs(4)).await;
        assert!(ticket_at(&h, "cy", ALSO, before).await.is_ok());
        asked_about(&h, ALSO).await;
        for address in [ME, ALSO] {
            assert!(ticket_at(&h, "bob", address, before).await.is_ok());
        }
        h.banned.store(true, Relaxed);
        tokio::time::sleep(Duration::from_secs(32).saturating_sub(start.elapsed())).await;
        for address in [ME, ALSO] {
            assert_eq!(ticket_at(&h, "bob", address, before).await, Err(StatusCode::UNAUTHORIZED), "{address}");
        }
        assert!(h.s.players.servers.iter().all(|s| s.ticket("bob").is_none()) && !h.s.players.seated().contains_key("bob"));
        assert_eq!(h.s.players.seated().len(), 2, "the others stay");
        kept.abort();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_pass_that_ran_out_at_one_address_bars_nobody() {
        let h = here_at("ran-out", &[ME, ALSO]).await;
        let kept = kept(&h);
        // (it ran out 30 seconds ago: the clocks may be that far apart)
        assert!(ticket_at(&h, UID, ALSO, unix() - 630).await.is_ok());
        assert!(ticket_at(&h, UID, ME, unix()).await.is_ok());
        for address in [ME, ALSO] {
            asked_about(&h, address).await;
        }
        tokio::time::sleep(Duration::from_millis(1500)).await;
        assert!(h.s.players.seated().contains_key(UID) && locked(&h.s.players.gone).is_empty());
        assert!(ticket_at(&h, UID, ME, unix()).await.is_ok());
        kept.abort();
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_banned_player_is_barred_until_they_may_play_again() {
        let h = here("gone").await;
        for (uid, name) in [(UID, "Ann"), ("bob", "Bob")] {
            ticket(&h.s, IP, &asking(&h.issuer.sign(&name.to_lowercase(), uid, name, ME, unix()))).await.ok().unwrap();
        }
        let kept = kept(&h);
        // (they are asked about at once, and then every 30 seconds)
        for _ in 0..350 {
            if !h.s.players.seated().contains_key("bob") {
                break;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        assert_eq!(h.s.players.seated().keys().cloned().collect::<Vec<_>>(), [UID]);
        let old = h.issuer.sign("bob", "bob", "Bob", ME, unix() - 10);
        assert_eq!(ticket(&h.s, IP, &asking(&old)).await.err().unwrap().0, StatusCode::UNAUTHORIZED, "a pass from before");
        assert!(ticket(&h.s, IP, &asking(&h.issuer.sign("bob", "bob", "Bob", ME, unix() + 5))).await.is_ok(), "a new one");
        kept.abort();
        h.s.players.forget(&[UID.into()], unix() + 3600);
        assert_eq!(h.s.players.seated().keys().cloned().collect::<Vec<_>>(), [UID], "Ann is still in the lobby");
        assert_eq!(h.s.players.servers[0].left("bob"), code::GONE, "Bob's ticket ended, and nobody of that name is in it");
    }

    /// This server with the Switch's door open.
    async fn with_a_door(name: &str) -> Here {
        let mut h = here(name).await;
        let authority = "-----BEGIN CERTIFICATE-----\nAAAA\n-----END CERTIFICATE-----\n".to_string();
        h.s.door = Some(Door { seats: Arc::default(), endpoint: "203.0.113.20:39431".into(), authority });
        h
    }

    fn seat_body(pass: &str) -> String {
        json!({"identityToken": pass}).to_string()
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_console_takes_a_seat_and_keeps_it() {
        let h = with_a_door("seat").await;
        let pass = h.issuer.sign("ann", UID, "Ann", ME, unix());
        let seat = take_seat(&h.s, IP, &seat_body(&pass)).await.ok().unwrap();
        let (id, key) = (seat["sessionId"].as_str().unwrap(), seat["sessionKey"].as_str().unwrap());
        assert_eq!(seat["nextPollMs"], 10_000);
        // What the patch has room for, and what the game then signs in with: a lobby ticket, as from a Switch.
        let token = seat["token"].as_str().unwrap();
        assert!(token.len() < 512 && !token.contains(['"', '\\']));
        let player = ticket::check(SECRET, Some(token.as_bytes()), unix()).unwrap();
        assert_eq!((player.account.as_str(), player.name.as_str(), player.platform), (UID, "Ann", 2));
        assert!(h.s.players.seated().contains_key(UID), "the network is asked about them");

        let kept = keep_seat(&h.s, IP, id, &asking(key)).ok().unwrap();
        assert!(kept.get("sessionKey").is_none() && kept["sessionId"] == id);
        assert!(ticket::check(SECRET, kept["token"].as_str().map(str::as_bytes), unix()).is_ok());
        for (id, key) in [(id, "another key"), ("another seat", key)] {
            assert_eq!(keep_seat(&h.s, IP, id, &asking(key)).err().unwrap().0, StatusCode::NOT_FOUND);
        }
        assert_eq!(keep_seat(&h.s, IP, id, &HeaderMap::new()).err().unwrap().0, StatusCode::NOT_FOUND);

        // The game's next run: its seat takes the place of the one before.
        let next = take_seat(&h.s, IP, &seat_body(&pass)).await.ok().unwrap();
        assert_eq!(keep_seat(&h.s, IP, id, &asking(key)).err().unwrap().0, StatusCode::NOT_FOUND);
        let door = h.s.door.as_ref().unwrap();
        assert!(door.seats.leave(next["sessionId"].as_str().unwrap(), next["sessionKey"].as_str().unwrap()));
        assert!(door.seats.accounts(Instant::now()).is_empty());
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_seat_only_for_a_good_pass() {
        let h = with_a_door("seat-only").await;
        let elsewhere = h.issuer.sign("ann", UID, "Ann", "https://another.example.net", unix());
        for (body, why) in [
            ("not JSON".to_string(), StatusCode::BAD_REQUEST),
            ("{}".to_string(), StatusCode::UNAUTHORIZED),
            (seat_body("nplnid1.x.y"), StatusCode::UNAUTHORIZED),
            (seat_body(&elsewhere), StatusCode::UNAUTHORIZED),
        ] {
            assert_eq!(take_seat(&h.s, IP, &body).await.err().unwrap().0, why, "{body}");
        }
        assert!(h.s.door.as_ref().unwrap().seats.accounts(Instant::now()).is_empty());
        let closed = here("seat-closed").await;
        let pass = closed.issuer.sign("ann", UID, "Ann", ME, unix());
        assert_eq!(take_seat(&closed.s, IP, &seat_body(&pass)).await.err().unwrap().0, StatusCode::NOT_FOUND, "no door");
    }

    /// The routes, as the patch asks them: a server without the door has none.
    #[tokio::test(flavor = "multi_thread")]
    async fn the_status_says_where_the_game_goes() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        for open in [true, false] {
            let h = with_a_door(if open { "status" } else { "status-closed" }).await;
            let lobby = Arc::new(Mutex::new(Lobby::new(opensmashmp_lobby::Options::new(SECRET.to_vec()))));
            let router = router(h.s.players.clone(), SECRET.to_vec(), lobby, h.s.door.clone().filter(|_| open));
            let tcp = listen("127.0.0.1:0".parse().unwrap()).await.unwrap();
            let at = tcp.local_addr().unwrap();
            tokio::spawn(serve(tcp, router));
            let mut s = tokio::net::TcpStream::connect(at).await.unwrap();
            s.write_all(b"GET /seat/v1/status HTTP/1.1\r\nHost: x\r\nCF-Connecting-IP: 203.0.113.5\r\n\r\n").await.unwrap();
            let mut answer = String::new();
            s.read_to_string(&mut answer).await.unwrap();
            let (head, body) = answer.split_once("\r\n\r\n").unwrap();
            let said: Value = serde_json::from_str(body).unwrap();
            if open {
                assert!(head.starts_with("HTTP/1.1 200"), "{head}");
                assert_eq!(said["lobbyEndpoint"], "203.0.113.20:39431");
                assert!(said["lobbyCa"].as_str().unwrap().starts_with("-----BEGIN CERTIFICATE-----\n"));
            } else {
                assert!(head.starts_with("HTTP/1.1 404"), "{head}");
            }
        }
    }

    #[test]
    fn the_bearer() {
        let mut h = HeaderMap::new();
        for (value, token) in
            [("Bearer abc", Some("abc")), ("bearer  abc ", Some("abc")), ("Basic abc", None), ("Bearer ", None)]
        {
            h.insert(header::AUTHORIZATION, value.parse().unwrap());
            assert_eq!(bearer(&h), token, "{value}");
        }
    }

    #[tokio::test]
    async fn only_on_this_machine() {
        assert!(listen("0.0.0.0:0".parse().unwrap()).await.is_err());
        assert!(listen("127.0.0.1:0".parse().unwrap()).await.is_ok());
    }
}
