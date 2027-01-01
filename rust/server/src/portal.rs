// SPDX-License-Identifier: GPL-3.0-or-later
//! What the Infinity portal reads, on the sign-in listener (this machine only, behind the HTTPS front):
//!
//! - `GET /seat/v1/lobbies`: the rooms, arenas and matches being played (the Switch's door's too), and who is in none,
//!   by gamertag, with what each plays on;
//! - `GET /seat/v1/players/{gamertag}`: a player's card, their mastery points in all and with each fighter;
//! - `GET /seat/v1/fights?after={id}`: fights under way and ended (see `fights.rs`).
//!
//! Only the portal gets an answer: the request carries the seats' stats token (`Authorization: Bearer`), and no
//! `CF-Connecting-IP`, which the HTTPS front sets on every request but the portal's. No room id, code, account id or
//! address is ever in an answer.

use std::sync::{Arc, Mutex};
use std::time::{SystemTime, UNIX_EPOCH};

use axum::extract::{Path, Request, State};
use axum::http::{header, HeaderMap, StatusCode, Uri};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::Router;
use infinity::token::SWITCH;
use opensmashmp_lobby::{Lobby, Shown};
use serde_json::{json, Value};
use tracing::error;

use crate::fights::Fights;
use crate::online::{locked, Online};
use crate::switch;

/// What the portal shows at most: lobbies, and players in one.
const MAX_LOBBIES: usize = 60;
const MAX_PLAYERS: usize = 32;
/// Players in no lobby listed at most.
const MAX_IDLE: usize = 500;
/// The longest gamertag asked for.
const MAX_NAME: usize = 64;

struct Shared {
    token: Vec<u8>,
    lobby: Arc<Mutex<Lobby>>,
    online: Arc<Online>,
    fights: Arc<Fights>,
    switch: Option<switch::Sight>,
}

type Server = State<Arc<Shared>>;

fn answer(status: StatusCode, v: &Value) -> Response {
    (status, [(header::CONTENT_TYPE, "application/json"), (header::CACHE_CONTROL, "no-store")], v.to_string()).into_response()
}

fn refused(status: StatusCode, why: &str) -> Response {
    answer(status, &json!({"error": why}))
}

/// The stats token from a file, without the end of its line.
pub fn token(file: &str) -> Result<Vec<u8>, String> {
    let mut token = std::fs::read(file).map_err(|e| format!("cannot read the portal's token {file}: {e}"))?;
    while matches!(token.last(), Some(b'\r' | b'\n' | b' ')) {
        token.pop();
    }
    if token.len() < 16 {
        return Err(format!("the portal's token {file} is shorter than 16 bytes"));
    }
    Ok(token)
}

pub fn router(
    token: Vec<u8>,
    lobby: Arc<Mutex<Lobby>>,
    online: Arc<Online>,
    fights: Arc<Fights>,
    switch: Option<switch::Sight>,
) -> Router {
    let shared = Arc::new(Shared { token, lobby, online, fights, switch });
    Router::new()
        .route("/seat/v1/lobbies", get(lobbies))
        .route("/seat/v1/players/:name", get(player))
        .route("/seat/v1/fights", get(fight_events))
        .layer(axum::middleware::from_fn_with_state(shared.clone(), only_the_portal))
        .with_state(shared)
}

/// Equal, in a time that does not depend on where they differ.
fn same(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |d, (x, y)| d | (x ^ y)) == 0
}

/// The portal, and nobody else: the token, and no address the HTTPS front names (it names every other caller's).
fn from_the_portal(token: &[u8], headers: &HeaderMap) -> bool {
    if headers.contains_key("cf-connecting-ip") {
        return false;
    }
    let Some(value) = headers.get(header::AUTHORIZATION).and_then(|v| v.to_str().ok()) else { return false };
    let Some((scheme, given)) = value.split_once(' ') else { return false };
    scheme.eq_ignore_ascii_case("bearer") && same(given.trim().as_bytes(), token)
}

async fn only_the_portal(State(shared): Server, request: Request, next: Next) -> Response {
    if !from_the_portal(&shared.token, request.headers()) {
        return refused(StatusCode::NOT_FOUND, "not found");
    }
    next.run(request).await
}

fn unix_ms() -> u64 {
    SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_millis() as u64)
}

/// The lobbies as the portal's games.toml reads them: kind "arena", "quickplay" or "room"; state "waiting" or "playing".
/// Those of the Switch's door, if the server has one, are "switch-arena", "switch-quickplay" or "switch-room" (see
/// [`switch::kind`]), and the players on a Switch, in one or not, carry the Switch's platform.
pub fn lobbies_json(seen: opensmashmp_lobby::Seen, online: Vec<Shown>, switch: Option<switch::Seen>, at: u64) -> Value {
    let switch = switch.unwrap_or_default();
    let name = |account: &String| seen.names.get(account).cloned();
    let switch_name = |account: &String| switch.names.get(account).cloned();
    // (the Online modes' players are accounts; the lobby's are gamertags already)
    let online = online.into_iter().map(|s| (Shown { players: s.players.iter().filter_map(name).collect(), ..s }, None));
    let lobby = seen.lobbies.into_iter().map(|s| (s, None));
    let door = (switch.rooms.into_iter())
        .map(|s| (Shown { players: s.players.iter().filter_map(switch_name).collect(), ..s }, Some(SWITCH)));
    let mut all: Vec<(Shown, Option<u8>)> = online.chain(lobby).chain(door).filter(|(s, _)| !s.players.is_empty()).collect();
    // (the busiest first, then those being played)
    all.sort_by(|(a, _), (b, _)| {
        b.players.len().cmp(&a.players.len()).then((a.state != "playing").cmp(&(b.state != "playing")))
    });
    let in_lobbies: usize = all.iter().map(|(s, _)| s.players.len()).sum();
    let in_one: std::collections::HashSet<&String> = all.iter().flat_map(|(s, _)| &s.players).collect();
    let idle = seen.idle.iter().filter(|i| !in_one.contains(&i.name)).map(|i| (&i.name, i.searching, None));
    // (a player on a Switch in no arena or match; one the lobby knows too is its)
    let mut switch_idle: Vec<(&String, bool, Option<u8>)> = (switch.names.iter())
        .filter(|(account, name)| !in_one.contains(name) && !seen.names.contains_key(*account))
        .map(|(_, name)| (name, false, Some(SWITCH)))
        .collect();
    switch_idle.sort();
    let idle: Vec<_> = idle.chain(switch_idle).collect();
    let searching = seen.idle.iter().filter(|i| i.searching).count();
    let on_switch = switch.names.keys().filter(|account| !seen.names.contains_key(*account)).count();
    // (what a player plays on, for its icon: left out when not known)
    let with_platform = |mut player: Value, name: &String, on: Option<u8>| {
        if let Some(platform) = on.or_else(|| seen.platforms.get(name).copied()) {
            player["platform"] = json!(platform);
        }
        player
    };
    let lobbies: Vec<Value> = all
        .iter()
        .take(MAX_LOBBIES)
        .map(|(s, on)| {
            let players = s.players.iter().take(MAX_PLAYERS);
            let players: Vec<Value> = players.map(|n| with_platform(json!({"name": n, "players": 1}), n, *on)).collect();
            json!({"kind": s.kind, "state": s.state, "capacity": s.capacity, "players": players})
        })
        .collect();
    let idle = idle.iter().take(MAX_IDLE);
    let idle: Vec<Value> = idle.map(|(n, searching, on)| with_platform(json!({"name": n, "searching": searching}), n, *on)).collect();
    json!({"at": at, "players": {"online": seen.names.len() + on_switch, "inLobbies": in_lobbies, "searching": searching},
        "lobbies": lobbies, "idle": idle})
}

async fn lobbies(State(shared): Server) -> Response {
    // (the lobby's lock first, then the Online mode's: the order every lock here is taken in; the door's under none)
    let seen = locked(&shared.lobby).seen();
    let online = shared.online.shown();
    let switch = shared.switch.as_ref().map(switch::Sight::seen);
    answer(StatusCode::OK, &lobbies_json(seen, online, switch, unix_ms()))
}

/// `after=N` of a query, if it is there and a number.
fn after(query: Option<&str>) -> Option<u64> {
    query?.split('&').find_map(|pair| pair.strip_prefix("after=")?.parse().ok())
}

async fn fight_events(State(shared): Server, uri: Uri) -> Response {
    answer(StatusCode::OK, &shared.fights.page(after(uri.query())))
}

async fn player(State(shared): Server, Path(name): Path<String>) -> Response {
    if name.is_empty() || name.len() > MAX_NAME {
        return refused(StatusCode::NOT_FOUND, "no such player");
    }
    let results = shared.online.results();
    let card = tokio::task::spawn_blocking(move || locked(&results).card(&name).map_err(|e| e.to_string())).await;
    match card {
        Ok(Ok(Some(mut card))) => {
            card["at"] = json!(unix_ms());
            answer(StatusCode::OK, &card)
        }
        Ok(Ok(None)) => refused(StatusCode::NOT_FOUND, "no such player"),
        Ok(Err(e)) => {
            error!("the results: {e}");
            refused(StatusCode::SERVICE_UNAVAILABLE, "try again later")
        }
        Err(e) => {
            error!("the results: {e}");
            refused(StatusCode::SERVICE_UNAVAILABLE, "try again later")
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use axum::http::HeaderValue;
    use opensmashmp_lobby::{Idle, Seen};

    #[test]
    fn only_the_portal_is_answered() {
        let token = b"a token of the seats".to_vec();
        let mut h = HeaderMap::new();
        assert!(!from_the_portal(&token, &h));
        h.insert(header::AUTHORIZATION, HeaderValue::from_static("Bearer a token of the seat"));
        assert!(!from_the_portal(&token, &h));
        h.insert(header::AUTHORIZATION, HeaderValue::from_static("Basic a token of the seats"));
        assert!(!from_the_portal(&token, &h));
        h.insert(header::AUTHORIZATION, HeaderValue::from_static("bearer a token of the seats"));
        assert!(from_the_portal(&token, &h));
        h.insert("cf-connecting-ip", HeaderValue::from_static("203.0.113.9"));
        assert!(!from_the_portal(&token, &h), "anybody else, through the HTTPS front");
    }

    #[test]
    fn after_of_the_query() {
        assert_eq!(after(None), None);
        assert_eq!(after(Some("after=42")), Some(42));
        assert_eq!(after(Some("x=1&after=7")), Some(7));
        assert_eq!(after(Some("after=-1")), None);
        assert_eq!(after(Some("after=")), None);
    }

    #[test]
    fn lobbies_by_gamertag_only() {
        let mut seen = Seen::default();
        for (account, name) in [("acc-a", "Ann"), ("acc-b", "Bee"), ("acc-c", "Cy"), ("acc-d", "Dee")] {
            seen.names.insert(account.into(), name.into());
        }
        seen.lobbies.push(Shown { kind: "quickplay", state: "playing", capacity: 2, players: vec!["Cy".into(), "Dee".into()] });
        seen.idle = vec![
            Idle { account: "acc-a".into(), name: "Ann".into(), searching: false },
            Idle { account: "acc-b".into(), name: "Bee".into(), searching: true },
        ];
        // Ann is in an arena of the Online mode: not idle; a room of nobody the lobby knows is not shown
        let online = vec![
            Shown { kind: "arena", state: "waiting", capacity: 8, players: vec!["acc-a".into()] },
            Shown { kind: "arena", state: "waiting", capacity: 8, players: vec!["gone".into()] },
        ];
        let v = lobbies_json(seen, online, None, 5);
        assert_eq!(v["at"], 5);
        assert_eq!(v["players"], json!({"online": 4, "inLobbies": 3, "searching": 1}));
        assert_eq!(v["lobbies"].as_array().unwrap().len(), 2);
        assert_eq!(v["lobbies"][0], json!({"kind": "quickplay", "state": "playing", "capacity": 2,
            "players": [{"name": "Cy", "players": 1}, {"name": "Dee", "players": 1}]}));
        assert_eq!(v["lobbies"][1]["players"], json!([{"name": "Ann", "players": 1}]));
        assert_eq!(v["idle"], json!([{"name": "Bee", "searching": true}]));
        assert!(!v.to_string().contains("acc-"), "no account id");
        assert!(!v.to_string().contains("platform"), "nobody's is known");
    }

    #[test]
    fn what_each_plays_on() {
        let mut seen = Seen::default();
        for (account, name) in [("acc-a", "Ann"), ("acc-b", "Bee"), ("acc-c", "Cy"), ("acc-d", "Dee")] {
            seen.names.insert(account.into(), name.into());
        }
        seen.platforms = [("Ann".into(), 2), ("Cy".into(), 3)].into();
        seen.lobbies.push(Shown { kind: "room", state: "waiting", capacity: 4, players: vec!["Ann".into(), "Bee".into()] });
        seen.idle = vec![
            Idle { account: "acc-c".into(), name: "Cy".into(), searching: false },
            Idle { account: "acc-d".into(), name: "Dee".into(), searching: false },
        ];
        let v = lobbies_json(seen, Vec::new(), None, 5);
        assert_eq!(v["lobbies"][0]["players"], json!([{"name": "Ann", "players": 1, "platform": 2}, {"name": "Bee", "players": 1}]));
        assert_eq!(v["idle"], json!([{"name": "Cy", "searching": false, "platform": 3}, {"name": "Dee", "searching": false}]));
    }

    /// The lobby's: Ann and Bee in a room, Cy searching; and an arena of the Online mode with Dee.
    fn pc() -> (Seen, Vec<Shown>) {
        let mut seen = Seen::default();
        for (account, name) in [("acc-a", "Ann"), ("acc-b", "Bee"), ("acc-c", "Cy"), ("acc-d", "Dee")] {
            seen.names.insert(account.into(), name.into());
        }
        seen.lobbies.push(Shown { kind: "room", state: "waiting", capacity: 4, players: vec!["Ann".into(), "Bee".into()] });
        seen.idle = vec![Idle { account: "acc-c".into(), name: "Cy".into(), searching: true }];
        (seen, vec![Shown { kind: "arena", state: "playing", capacity: 8, players: vec!["acc-d".into()] }])
    }

    #[test]
    fn the_switchs_rooms_are_its_own_and_its_players_carry_its_platform() {
        assert_eq!(SWITCH, 2);
        assert_eq!([switch::kind("arena"), switch::kind("quickplay"), switch::kind("room")], ["switch-arena", "switch-quickplay", "switch-room"]);
        let (seen, online) = pc();
        let mut door = switch::Seen::default();
        for (account, name) in [("nx-e", "Eve"), ("nx-f", "Fay"), ("nx-g", "Gus"), ("nx-h", "Hal")] {
            door.names.insert(account.into(), name.into());
        }
        door.rooms = vec![
            Shown { kind: "switch-quickplay", state: "playing", capacity: 2, players: vec!["nx-e".into(), "nx-f".into()] },
            Shown { kind: "switch-arena", state: "waiting", capacity: 8, players: vec!["nx-g".into()] },
            // (a player whose seat is over is not shown: nor is a room of only them)
            Shown { kind: "switch-arena", state: "waiting", capacity: 8, players: vec!["nx-gone".into()] },
        ];
        let v = lobbies_json(seen, online, Some(door), 5);
        assert_eq!(v["players"], json!({"online": 8, "inLobbies": 6, "searching": 1}));
        let lobbies = v["lobbies"].as_array().unwrap();
        assert_eq!(lobbies.len(), 4);
        assert_eq!(lobbies[0], json!({"kind": "switch-quickplay", "state": "playing", "capacity": 2,
            "players": [{"name": "Eve", "players": 1, "platform": 2}, {"name": "Fay", "players": 1, "platform": 2}]}));
        assert_eq!(lobbies[1], json!({"kind": "room", "state": "waiting", "capacity": 4,
            "players": [{"name": "Ann", "players": 1}, {"name": "Bee", "players": 1}]}), "the lobby's: no platform known");
        assert_eq!(lobbies[2], json!({"kind": "arena", "state": "playing", "capacity": 8, "players": [{"name": "Dee", "players": 1}]}));
        assert_eq!(lobbies[3], json!({"kind": "switch-arena", "state": "waiting", "capacity": 8,
            "players": [{"name": "Gus", "players": 1, "platform": 2}]}));
        assert_eq!(v["idle"], json!([{"name": "Cy", "searching": true}, {"name": "Hal", "searching": false, "platform": 2}]));
        assert!(!v.to_string().contains("acc-") && !v.to_string().contains("nx-"), "no account id");
    }

    #[test]
    fn without_the_door_nothing_changes() {
        let (seen, online) = pc();
        let today = lobbies_json(seen, online, None, 5).to_string();
        assert_eq!(
            today,
            r#"{"at":5,"idle":[{"name":"Cy","searching":true}],"lobbies":[{"capacity":4,"kind":"room","players":[{"name":"Ann","players":1},{"name":"Bee","players":1}],"state":"waiting"},{"capacity":8,"kind":"arena","players":[{"name":"Dee","players":1}],"state":"playing"}],"players":{"inLobbies":3,"online":4,"searching":1}}"#
        );
        let (seen, online) = pc();
        assert_eq!(lobbies_json(seen, online, Some(switch::Seen::default()), 5).to_string(), today, "a door nobody came through");
    }
}
