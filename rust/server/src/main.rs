// SPDX-License-Identifier: GPL-3.0-or-later
// After OpenSmash-Ultimate's server (../../../tools/ssbu_online_lobby.py); its authors are in README.md.
//! The OpenSmashMP server: the lobby and relay on a UDP port; on the same TCP port the game's own Online mode, and the
//! players' results over HTTP.

mod beholder;
mod fights;
mod net;
mod online;
mod pages;
mod portal;
mod seats;
mod services;
mod signin;
mod switch;

use std::net::{IpAddr, SocketAddr};
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::sync::Arc;

use opensmashmp_lobby::{ticket, Options};
use opensmashmp_rules::Results;

const HELP: &str = "The OpenSmashMP server: a lobby, relay, Online mode and results for OpenSmash-Ultimate.
Built on NobodyPlaysLonelyNow by anarqz, https://github.com/InfinityMP/NobodyPlaysLonelyNow
GNU AGPL, version 3 or later. Source: https://github.com/InfinityMP/OpenSmashMP

opensmashmp --ticket-secret-file FILE [options]

  --ticket-secret-file FILE  what lobby tickets are signed with, 16 bytes or more (required)
  --bind ADDRESS             the address to listen on (default 0.0.0.0)
  --port PORT                its UDP and TCP port (default 39421)
  --db FILE                  the players' results, an SQLite file (default opensmashmp.db)
  --min-client-level N       the lowest online level of a game let in (default 2: OpenSmash 0.6.3's)
  --per-address N            players at most from one internet address (default 8)
  --flood MODE               a player who floods the server: watch (only logged: \"flooding (watch only): would
                             kick\", \"flooding ended\"), enforce (refused, kicked and timed out: 10 min, 1 h, then 24 h) or
                             off; default NEX_FLOOD's value (the Online mode's, of the same environment), else watch

Signing in with an Infinity account (off without --signin-bind):
  --signin-bind ADDRESS:PORT where POST /signin/v1/ticket turns an identity token into a lobby ticket: on this
                             machine only, behind an HTTPS front (e.g. 127.0.0.1:39422)
  --audience URL             this server as identity tokens address it (required with --signin-bind)
  --also-audience URL        another public address of this server, whose tokens are taken too; may be given several
                             times (--audience stays the one it is listed by)
  --identity URL             the Identity Provider (default https://id.infinitymp.dev)
  --also-issuer URL          (has no effect any more: Infinity's former address is known without it)
  --ticket-minutes N         how long a lobby ticket lasts (default 10)
  --portal-token-file FILE   the official seats' stats token: with it, the Infinity portal reads GET /seat/v1/lobbies,
                             GET /seat/v1/players/GAMERTAG and GET /seat/v1/fights on the sign-in listener (needs
                             --signin-bind)

Players on a Nintendo Switch, with the Infinity SDK's patch (off without --switch-port; needs --signin-bind, whose
HTTPS front must also pass on /seat/v1/status and /seat/v1/sessions; the four go together):
  --switch-port PORT         the TCP port their game's Online mode comes to, over TLS, and the first of six UDP ports
                             (PORT to PORT+4: what its router does, and which port it plays on; PORT+5: the relay, for
                             consoles whose routers keep them apart); 65530 at most
  --switch-address IPV4      the public address consoles reach this computer at
  --switch-cert FILE         the certificate their game is shown (PEM): one, signed with its own key, for the name
                             opensmashmp.game. The patch trusts it as this server gives it
  --switch-key FILE          its key (PEM)
  --switch-quickplay-check A what their game is answered before Quickplay: ours (default, as on a PC) or openpak
                             (OpenPak's server's), to try if a console refuses Quickplay
  --switch-probe A           what their game is answered when it says the kind of play it looks for: zero (default, as
                             on a PC) or echo (that kind, as OpenPak's server does)

Listing at a Beholder (off without --beholder; with --signin-bind, --endpoint and --audience are the same URL):
  --beholder URL             the Beholder (e.g. https://beholder.anarqz.dev)
  --endpoint URL             what players reach: https://host, the host the game plays on (required with --beholder)
  --name TEXT                the server's name there (default OpenSmashMP)
  --region TEXT              its region there (default none)
  --capacity N               players at most, as listed (default 1000)
  --beholder-key FILE        this server's own key, made the first time (default beholder.key beside --db). The network's
                             public keys are kept beside it, so that players get in while the network is down
  --app-secret-file FILE     the app's secret, from its page on Infinity's site (secret_opensmashmp_..., alone in the
                             file): the server is listed as an official one with it, and its own key stays as it is

RUST_LOG sets what is logged (default info).";

/// The game's id on the Infinity network.
const GAME: &str = "opensmashmp";

struct Settings {
    bind: IpAddr,
    port: u16,
    db: PathBuf,
    lobby: Options,
    signin: Option<SocketAddr>,
    audience: Option<String>,
    also_audience: Vec<String>,
    identity: String,
    ticket_minutes: u64,
    portal_token: Option<Vec<u8>>,
    beholder: Option<String>,
    endpoint: Option<String>,
    name: String,
    region: String,
    capacity: u32,
    beholder_key: Option<PathBuf>,
    /// The app's secret ("": none, the server's own key is used).
    app_secret: String,
    switch_port: Option<u16>,
    switch_address: Option<std::net::Ipv4Addr>,
    switch_cert: Option<PathBuf>,
    switch_key: Option<PathBuf>,
    switch_answers: services::Answers,
}

impl Settings {
    /// The Switch's door, if the server has one.
    fn switch(&self) -> Result<Option<switch::Settings>, String> {
        let all = (self.switch_port, self.switch_address, &self.switch_cert, &self.switch_key);
        let (port, public, certificate, key) = match all {
            (None, None, None, None) if self.switch_answers != services::Answers::default() => {
                return Err("--switch-quickplay-check and --switch-probe need --switch-port".into())
            }
            (None, None, None, None) => return Ok(None),
            (Some(port), Some(public), Some(certificate), Some(key)) => (port, public, certificate.clone(), key.clone()),
            _ => return Err("--switch-port, --switch-address, --switch-cert and --switch-key go together".into()),
        };
        if self.signin.is_none() {
            return Err("--switch-port needs --signin-bind: consoles take their seat on that listener".into());
        }
        let IpAddr::V4(bind) = self.bind else { return Err("--switch-port needs an IPv4 --bind".into()) };
        if port == 0 || port > 65530 || (port..=port + 5).contains(&self.port) {
            return Err("--switch-port: 1 to 65530, and --port is none of the six from it on".into());
        }
        Ok(Some(switch::Settings { bind, port, public, certificate, key, answers: self.switch_answers }))
    }
}

/// A URL a setting takes: https, or http on this machine (tests).
fn url(name: &str, value: &str) -> Result<String, String> {
    let ok = value.starts_with("https://") || value.starts_with("http://127.0.0.1") || value.starts_with("http://localhost");
    if !ok || value.contains(char::is_whitespace) {
        return Err(format!("{name}: an https:// URL, not {value}"));
    }
    Ok(value.trim_end_matches('/').to_string())
}

/// The [`url`] of a server: its host, and its port if it says one.
fn server_url(name: &str, value: &str) -> Result<String, String> {
    let url = url(name, value)?;
    let host = url.split_once("://").map_or("", |(_, host)| host);
    let ok = host.bytes().all(|b| b.is_ascii_alphanumeric() || b"-.:[]".contains(&b));
    if !ok || host.is_empty() || host.starts_with(':') || url.len() > 200 {
        return Err(format!("{name}: https://host[:port], not {value}"));
    }
    Ok(url)
}

fn read<T: std::str::FromStr>(name: &str, value: &str) -> Result<T, String> {
    value.parse().map_err(|_| format!("{name}: not a value it takes: {value}"))
}

/// The secret in a file, without the end of its line.
fn secret(file: &str) -> Result<Vec<u8>, String> {
    let mut secret = std::fs::read(file).map_err(|e| format!("cannot read the ticket secret {file}: {e}"))?;
    while matches!(secret.last(), Some(b'\r' | b'\n')) {
        secret.pop();
    }
    if secret.len() < ticket::SECRET_MIN {
        return Err(format!("the ticket secret {file} is shorter than {} bytes", ticket::SECRET_MIN));
    }
    Ok(secret)
}

/// The app's secret in a file. What is wrong with it is said without it.
fn app_secret(file: &str) -> Result<String, String> {
    let text = std::fs::read_to_string(file).map_err(|e| format!("cannot read the app's secret {file}: {e}"))?;
    match infinity::app::server_key(&text) {
        Ok((game, _)) if game == GAME => Ok(text.trim().into()),
        Ok((game, _)) => Err(format!("{file}: the secret of another app ({game})")),
        Err(e) => Err(format!("{file}: {e}")),
    }
}

fn settings(args: impl IntoIterator<Item = String>) -> Result<Settings, String> {
    let mut key = None;
    let mut s = Settings {
        bind: [0, 0, 0, 0].into(),
        port: 39421,
        db: "opensmashmp.db".into(),
        // (NobodyPlaysLonelyNow's pairing asks each player's max ping: online.rs, Lobbied::meets)
        lobby: Options { max_ping: true, ..Options::new(Vec::new()) },
        signin: None,
        audience: None,
        also_audience: Vec::new(),
        identity: "https://id.infinitymp.dev".into(),
        ticket_minutes: 10,
        portal_token: None,
        beholder: None,
        endpoint: None,
        name: "OpenSmashMP".into(),
        region: String::new(),
        capacity: 1000,
        beholder_key: None,
        app_secret: String::new(),
        switch_port: None,
        switch_address: None,
        switch_cert: None,
        switch_key: None,
        switch_answers: services::Answers::default(),
    };
    if let Ok(mode) = std::env::var("NEX_FLOOD") {
        s.lobby.flood = mode.parse().unwrap_or_default();
    }
    let mut args = args.into_iter();
    while let Some(name) = args.next() {
        let value = args.next().ok_or_else(|| format!("{name}: its value is missing"))?;
        match name.as_str() {
            "--ticket-secret-file" => key = Some(secret(&value)?),
            "--bind" => s.bind = read(&name, &value)?,
            "--port" => s.port = read(&name, &value)?,
            "--db" => s.db = value.into(),
            "--min-client-level" => s.lobby.min_client_level = read(&name, &value)?,
            "--per-address" => s.lobby.per_host = read(&name, &value)?,
            "--flood" => s.lobby.flood = read(&name, &value)?,
            "--signin-bind" => s.signin = Some(read(&name, &value)?),
            "--audience" => s.audience = Some(url(&name, &value)?),
            "--also-audience" => {
                let also = server_url(&name, &value)?;
                if !s.also_audience.contains(&also) {
                    s.also_audience.push(also);
                }
            }
            "--identity" => s.identity = url(&name, &value)?,
            "--also-issuer" => drop(url(&name, &value)?),
            "--ticket-minutes" => s.ticket_minutes = read(&name, &value)?,
            "--portal-token-file" => s.portal_token = Some(portal::token(&value)?),
            "--beholder" => s.beholder = Some(url(&name, &value)?),
            "--endpoint" => s.endpoint = Some(url(&name, &value)?),
            "--name" => s.name = value,
            "--region" => s.region = value,
            "--capacity" => s.capacity = read(&name, &value)?,
            "--beholder-key" => s.beholder_key = Some(value.into()),
            "--app-secret-file" => s.app_secret = app_secret(&value)?,
            "--switch-port" => s.switch_port = Some(read(&name, &value)?),
            "--switch-address" => s.switch_address = Some(read(&name, &value)?),
            "--switch-cert" => s.switch_cert = Some(value.into()),
            "--switch-key" => s.switch_key = Some(value.into()),
            "--switch-quickplay-check" => s.switch_answers.quickplay_check = read(&name, &value)?,
            "--switch-probe" => s.switch_answers.probe = read(&name, &value)?,
            _ => return Err(format!("{name}: no such option (--help lists them)")),
        }
    }
    s.lobby.secret = key.ok_or("--ticket-secret-file is required: only signed-in players can join")?;
    if s.signin.is_some() && s.audience.is_none() {
        return Err("--signin-bind needs --audience: tokens addressed to this server".into());
    }
    if s.signin.is_none() && !s.also_audience.is_empty() {
        return Err("--also-audience needs --signin-bind: tokens are taken on that listener".into());
    }
    s.also_audience.retain(|a| Some(a) != s.audience.as_ref());
    if s.portal_token.is_some() && s.signin.is_none() {
        return Err("--portal-token-file needs --signin-bind: the portal reads on that listener".into());
    }
    if !(1..=60).contains(&s.ticket_minutes) {
        return Err("--ticket-minutes: from 1 to 60".into());
    }
    if s.beholder.is_some() && s.endpoint.is_none() {
        return Err("--beholder needs --endpoint: what players reach".into());
    }
    if s.beholder.is_some() && s.signin.is_some() && s.endpoint != s.audience {
        return Err("--endpoint and --audience: the same URL, which players connect to and their passes name".into());
    }
    s.switch()?;
    Ok(s)
}

#[tokio::main]
async fn main() -> ExitCode {
    if std::env::args().skip(1).any(|a| a == "--help" || a == "-h") {
        println!("{HELP}");
        return ExitCode::SUCCESS;
    }
    let filter = tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into());
    // (colours only on a terminal, and never with NO_COLOR: a service manager's journal gets plain lines)
    let colour = std::io::IsTerminal::is_terminal(&std::io::stderr()) && std::env::var_os("NO_COLOR").is_none();
    tracing_subscriber::fmt().with_env_filter(filter).with_ansi(colour).with_writer(std::io::stderr).init();
    match run().await {
        Ok(()) => ExitCode::SUCCESS,
        Err(why) => {
            eprintln!("opensmashmp: {why}");
            ExitCode::FAILURE
        }
    }
}

async fn run() -> Result<(), String> {
    let s = settings(std::env::args().skip(1))?;
    let (secret, flood, switch) = (s.lobby.secret.clone(), s.lobby.flood, s.switch()?);
    let infinity = match s.audience.clone().filter(|_| s.signin.is_some()).or(s.endpoint.clone()) {
        Some(address) if s.signin.is_some() || s.beholder.is_some() => infinity_servers(&s, address)?,
        _ => Vec::new(),
    };
    let results = Results::open(&s.db).map_err(|e| format!("cannot open {}: {e}", s.db.display()))?;
    let server = net::Server::bind(s.bind, s.port, s.lobby, results)
        .await
        .map_err(|e| format!("cannot listen on {} port {}: {e}", s.bind, s.port))?;
    tracing::info!(at = %server.at(), db = %s.db.display(), "lobby open (UDP), Online mode, results and status (TCP)");
    tracing::info!(mode = ?flood, "flooding: every caller's calls counted, 300 at once and 10 a second");
    let mut beside = tokio::task::JoinSet::new();
    // (the seats of the players on a Switch, if the server has its door)
    let mut seats = None;
    if let Some(at) = s.signin {
        let tcp = signin::listen(at).await.map_err(|e| format!("cannot listen for sign-ins on {at}: {e}"))?;
        let players = Arc::new(signin::Players::new(infinity.clone(), s.ticket_minutes * 60));
        tracing::info!(%at, audience = s.audience, identity = s.identity, "sign-in open (HTTP, this machine only): POST /signin/v1/ticket");
        let (mut door, mut sight) = (None, None);
        if let Some(switch) = &switch {
            let seats = Arc::<seats::Seats>::default();
            let results = server.watch().1.results();
            let opened = switch::Door::open(switch, secret.clone(), seats.clone(), results).await;
            let opened = opened.map_err(|e| format!("cannot open the Switch's door on port {}: {e}", switch.port))?;
            let (endpoint, authority) = opened.told();
            let answers = switch.answers;
            tracing::info!(endpoint, ?answers, "the Switch's door is open (TLS; UDP here and on the five after: the relay last)");
            door = Some(signin::Door { seats, endpoint, authority });
            sight = Some(opened.sight());
            beside.spawn(opened.run());
        }
        seats = door.as_ref().map(|d| d.seats.clone());
        let mut router = signin::router(players.clone(), secret, server.lobby(), door);
        if let Some(token) = s.portal_token.clone() {
            let fights = Arc::new(fights::Fights::default());
            beside.spawn(fights.clone().keep(server.lobby(), server.watch().1, sight.clone()));
            router = router.merge(portal::router(token, server.lobby(), server.watch().1, fights, sight));
            tracing::info!(%at, "the Infinity portal's pages (its token only): GET /seat/v1/lobbies, \
                /seat/v1/players/GAMERTAG, /seat/v1/fights");
        }
        beside.spawn(signin::serve(tcp, router));
        beside.spawn(players.keep(server.lobby(), seats.clone()));
    }
    if let (Some(beholder), Some(infinity)) = (&s.beholder, infinity.first().cloned()) {
        let listing = beholder::Settings {
            name: s.name.clone(),
            region: s.region.clone(),
            capacity: s.capacity,
            port: server.at().port(),
        };
        tracing::info!(beholder, endpoint = s.endpoint, "listed every 30 s");
        let (status, online) = server.watch();
        beside.spawn(listing.keep(infinity, status, online, seats));
    }
    tokio::select! {
        () = server.run() => {}
        () = stopped() => tracing::info!("stopped"),
    }
    Ok(())
}

/// This server as the Infinity network knows it, by the address players connect to; then one for each other address it has,
/// which only takes that one's passes and is never listed. Those must not keep the server from starting: one that cannot be
/// opened is left out, and the log says so.
fn infinity_servers(s: &Settings, address: String) -> Result<Vec<Arc<infinity::server::Server>>, String> {
    let beside_db = || s.db.parent().unwrap_or(Path::new("")).join("beholder.key");
    let key_file = s.beholder_key.clone().unwrap_or_else(beside_db);
    let open = |address: String, key_file: PathBuf| {
        let of = address.clone();
        let config = infinity::server::Config {
            secret_key: s.app_secret.clone(),
            game: GAME.into(),
            version: env!("CARGO_PKG_VERSION").into(),
            address,
            key_file,
            identity: s.identity.clone(),
            beholder: s.beholder.clone().unwrap_or_default(),
            log: infinity::Log::new(move |line| tracing::info!(address = of, "infinity: {line}")),
            ..Default::default()
        };
        infinity::server::Server::open(config).map(Arc::new)
    };
    let beside = |end: &str| {
        let mut file = key_file.clone().into_os_string();
        file.push(end);
        PathBuf::from(file)
    };
    // (the network's public keys from the last run, before the server fetches them anew: players of every address get in
    // while the network is down)
    let network = std::fs::read(beside(".network"));
    let mut all = vec![open(address, key_file.clone())?];
    for (n, also) in s.also_audience.iter().enumerate() {
        // (a key of its own, new each time: a server keeps its key's file locked, and passes name the address, not the key)
        let own = format!(".also{}", n + 1);
        let _ = std::fs::remove_file(beside(&own));
        if let Ok(network) = &network {
            let _ = std::fs::write(beside(&format!("{own}.network")), network);
        }
        match open(also.clone(), beside(&own)) {
            Ok(server) => {
                tracing::info!(address = also, "sign-ins for this address are taken too");
                all.push(server);
            }
            Err(why) => tracing::error!(address = also, "sign-ins for this address are NOT taken: {why}"),
        }
    }
    Ok(all)
}

/// Ctrl+C, or a service manager's SIGTERM.
async fn stopped() {
    #[cfg(unix)]
    {
        use tokio::signal::unix::{signal, SignalKind};
        if let Ok(mut term) = signal(SignalKind::terminate()) {
            tokio::select! {
                _ = term.recv() => {}
                _ = tokio::signal::ctrl_c() => {}
            }
            return;
        }
    }
    let _ = tokio::signal::ctrl_c().await;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn with(args: &[&str]) -> Result<Settings, String> {
        settings(args.iter().map(ToString::to_string))
    }

    #[test]
    fn never_open_to_all() {
        assert!(with(&[]).is_err());
        assert!(with(&["--ticket-secret-file", "no such file"]).is_err());
        let file = std::env::temp_dir().join(format!("opensmashmp-secret-{}", std::process::id()));
        let name = file.to_str().unwrap();
        for short in [&b""[..], b"\n", b"fifteen bytes..\r\n"] {
            std::fs::write(&file, short).unwrap();
            assert!(with(&["--ticket-secret-file", name]).is_err());
        }
        std::fs::write(&file, b"sixteen bytes...\r\n").unwrap();
        let s = with(&["--port", "5", "--ticket-secret-file", name, "--min-client-level", "3"]).ok().unwrap();
        assert_eq!((s.port, s.lobby.min_client_level, &s.lobby.secret[..]), (5, 3, &b"sixteen bytes..."[..]));
        let s = with(&["--ticket-secret-file", name, "--flood", "enforce"]).ok().unwrap();
        assert_eq!(s.lobby.flood, opensmashmp_lobby::flood::Mode::Enforce);
        assert!(with(&["--ticket-secret-file", name, "--flood", "kick"]).is_err());
        for bad in [&["--port"][..], &["--port", "x"], &["--open", "1"]] {
            assert!(with(bad).is_err());
        }
        std::fs::remove_file(file).unwrap();
    }

    #[test]
    fn other_addresses_never_keep_the_server_from_starting() {
        let dir = std::env::temp_dir().join(format!("opensmashmp-also-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let (secret, db) = (dir.join("secret"), dir.join("results.db"));
        std::fs::write(&secret, b"sixteen bytes...").unwrap();
        let (me, also) = ("https://a.example.net", "https://b.example.net");
        let given = |more: &[&str]| {
            let always = ["--ticket-secret-file", secret.to_str().unwrap(), "--db", db.to_str().unwrap()];
            with(&[&always[..], more].concat())
        };
        let signin = ["--signin-bind", "127.0.0.1:0", "--identity", "http://127.0.0.1:9", "--audience", me];
        assert!(given(&["--also-audience", also]).err().unwrap().contains("--signin-bind"));
        for bad in ["b.example.net", "https://", "https://:80", "https://b.example.net/smash", "https://b_example.net"] {
            assert!(given(&[&signin[..], &["--also-audience", bad]].concat()).err().unwrap().contains(bad));
        }
        assert!(given(&signin).ok().unwrap().also_audience.is_empty());
        let more = ["--also-audience", "https://b.example.net/", "--also-audience", me, "--also-audience", also];
        let s = given(&[&signin[..], &more].concat()).ok().unwrap();
        assert_eq!((s.audience.as_deref(), &s.also_audience[..]), (Some(me), &[also.to_string()][..]));

        let file = |end: &str| dir.join(format!("beholder.key{end}"));
        std::fs::write(file(""), "not a key").unwrap();
        std::fs::write(file(".also1"), "left over").unwrap();
        assert!(infinity_servers(&s, me.into()).is_err());
        assert_eq!(std::fs::read(file(".also1")).unwrap(), b"left over", "the server itself comes first");
        std::fs::remove_file(file("")).unwrap();

        // The network is down, and was there when the server last ran.
        let issuer = identity_token::Issuer::new(&s.identity, "k1", ed25519_dalek::SigningKey::from_bytes(&[7; 32]), 600);
        let key = serde_json::json!({"kid": "k1", "publicKey": issuer.public_key_b64()});
        let keys = serde_json::json!({"identity": s.identity, "keys": [key]});
        std::fs::write(file(".network"), keys.to_string()).unwrap();
        let all = infinity_servers(&s, me.into()).unwrap();
        assert_eq!(all.len(), 2);
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_secs();
        for (server, address) in all.iter().zip([me, also]) {
            assert_eq!(server.check(&issuer.sign("ann", "id-ann", "Ann", address, now)).unwrap().id, "id-ann", "{address}");
        }
        drop(all);

        std::fs::remove_file(file(".also1")).unwrap();
        std::fs::create_dir(file(".also1")).unwrap();
        assert_eq!(infinity_servers(&s, me.into()).unwrap().len(), 1, "without the one that cannot be opened");
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[test]
    fn the_switchs_door_is_whole_or_not_there() {
        let file = std::env::temp_dir().join(format!("opensmashmp-switch-secret-{}", std::process::id()));
        std::fs::write(&file, b"sixteen bytes...").unwrap();
        let given = |more: &[&str]| with(&[&["--ticket-secret-file", file.to_str().unwrap()][..], more].concat());
        let signin = ["--signin-bind", "127.0.0.1:0", "--audience", "https://a.example.net"];
        let door = ["--switch-port", "39431", "--switch-address", "203.0.113.20", "--switch-cert", "c.pem", "--switch-key", "c.key"];
        assert!(given(&signin).ok().unwrap().switch().unwrap().is_none());
        let s = given(&[&signin[..], &door].concat()).ok().unwrap().switch().unwrap().unwrap();
        assert_eq!((s.port, s.public, s.bind), (39431, [203, 0, 113, 20].into(), [0, 0, 0, 0].into()));
        assert_eq!(s.answers, services::Answers::default(), "as on a PC");
        assert!(given(&door).err().unwrap().contains("--signin-bind"));
        assert!(given(&[&signin[..], &door[..6]].concat()).err().unwrap().contains("go together"));
        for (option, bad) in [
            ("--switch-port", "39419"),
            ("--switch-port", "39416"),
            ("--switch-port", "65531"),
            ("--switch-address", "host"),
            ("--bind", "::"),
            ("--switch-quickplay-check", "pc"),
            ("--switch-probe", "2"),
        ] {
            assert!(given(&[&signin[..], &door, &[option, bad]].concat()).is_err(), "{option} {bad}");
        }
        assert!(given(&[&signin[..], &door, &["--switch-port", "65530"]].concat()).is_ok());
        let theirs = ["--switch-quickplay-check", "openpak", "--switch-probe", "echo"];
        let s = given(&[&signin[..], &door, &theirs].concat()).ok().unwrap().switch().unwrap().unwrap();
        use services::{Answers, Probe, QuickplayCheck};
        assert_eq!(s.answers, Answers { quickplay_check: QuickplayCheck::OpenPak, probe: Probe::Echo });
        assert!(given(&[&signin[..], &theirs[..2]].concat()).err().unwrap().contains("--switch-port"), "no door to answer");
        std::fs::remove_file(file).unwrap();
    }

    #[test]
    fn the_apps_secret_is_read_and_never_said() {
        let file = std::env::temp_dir().join(format!("opensmashmp-app-secret-{}", std::process::id()));
        let name = file.to_str().unwrap();
        let seed = "A".repeat(43);
        assert!(app_secret("no such file").is_err());
        for bad in [String::new(), seed.clone(), format!("secret_mkwmp_{seed}"), format!("secret_opensmashmp_{}", &seed[1..])] {
            std::fs::write(&file, &bad).unwrap();
            let why = app_secret(name).unwrap_err();
            assert!(!why.contains("AAAA"), "{why}");
        }
        std::fs::write(&file, format!("secret_opensmashmp_{seed}\r\n")).unwrap();
        assert_eq!(app_secret(name).unwrap(), format!("secret_opensmashmp_{seed}"));
        std::fs::remove_file(file).unwrap();
    }
}
