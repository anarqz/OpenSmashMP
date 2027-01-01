// SPDX-License-Identifier: GPL-3.0-or-later
//! The Switch's door: the game's own Online mode for players on a Nintendo Switch, whose game comes as the console's
//! does, with the Infinity SDK's patch for the Switch (OpenSmash-Ultimate's `nx/`).
//!
//! Such a game is in no lobby. It reaches the game server over TLS, in a WebSocket, at this door's TCP port, and signs
//! in there with the lobby ticket its seat gave it ([`crate::seats`]). It asks what its router does on the four UDP
//! ports from that number on, and the fifth sees which port it plays on: the packets that keep its router's port open
//! come there, and the game never says the port itself. Then the consoles talk to each other directly, or through the
//! relay on the sixth port when their routers keep them apart.
//!
//! The door has a game server of its own: its players never meet those of the lobby, who play through the lobby's
//! network and with a netcode the console's game has not.

use std::collections::HashMap;
use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddrV4};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use nex::{Accounts, Config, Framing, Handed, Hosted};
use opensmashmp_lobby::{ticket, Shown};
use opensmashmp_rules::Results;
use rustls_pki_types::pem::PemObject;
use rustls_pki_types::{CertificateDer, PrivateKeyDer};
use tokio::net::{TcpListener, UdpSocket};
use tokio::time::timeout;
use tokio_rustls::TlsAcceptor;
use tracing::{debug, error, info, warn};

use crate::net::Hosts;
use crate::online::{locked, ACCESS_KEY, ARENA_IDS};
use crate::seats::Seats;
use crate::services::{Answers, Services, Who};

/// Consoles at most, each with a stream to sign in and one to play.
const STREAMS: usize = 2048;
/// How long a console may take to open its connection.
const PATIENCE: Duration = Duration::from_secs(10);
/// The UDP port, counted from the door's, that sees where a game plays.
const SEEN_STEP: u16 = 4;
/// The UDP port, counted from the door's, of the relay.
const RELAY_STEP: u16 = 5;
/// The game's server id, which its relayed packets carry.
const GAME_SERVER: u32 = 0x2338_0901;
/// What every packet between two games starts with, and those that keep a router's port open.
const PIA: [u8; 4] = [0x32, 0xab, 0x98, 0x64];

pub struct Settings {
    pub bind: Ipv4Addr,
    /// The TCP port, and the first of six UDP ports.
    pub port: u16,
    /// The address consoles reach this computer at.
    pub public: Ipv4Addr,
    /// The certificate the game is shown, which is its own authority, and its key (PEM).
    pub certificate: PathBuf,
    pub key: PathBuf,
    /// The answers that may differ from the PC's.
    pub answers: Answers,
}

/// The door's game server, at `port`: it answers the NAT check on that port and the three after it, and relays on the
/// sixth.
fn config(s: &Settings, port: u16) -> Config {
    let relay = port + RELAY_STEP;
    Config {
        access_key: ACCESS_KEY.into(),
        address: s.public.to_string(),
        port,
        // (two servers at one address: each takes its port and the next)
        nat_check: vec![SocketAddrV4::new(s.bind, port), SocketAddrV4::new(s.bind, port + 2)],
        // Consoles are told this address, a number, as of kind 2, an IPv4 address, with the console stations below (1
        // would be a name: openpak/switch-nex@6e60a3d protocols/native_relay.go; PCs are told 0).
        relay: Some(nex::relay::Config {
            listen: SocketAddrV4::new(s.bind, relay).into(),
            address: s.public,
            port: relay,
            game_server: GAME_SERVER,
        }),
        public_ip: None,
        max_connections: STREAMS,
        no_common_data: Vec::new(),
        code_alphabet: ARENA_IDS.into(),
        // Real consoles behind home routers, of a Pia 5.19 title: their stations, and the relay's address as an IPv4 one.
        console_stations: Some(nex::ConsoleStations::pia_519()),
    }
}

struct Here {
    account: String,
    from: IpAddr,
}

/// The players who came through the door, by the id the game server knows them by.
#[derive(Clone)]
struct Consoles(Arc<Inner>);

struct Inner {
    secret: Vec<u8>,
    seats: Arc<Seats>,
    results: Arc<Mutex<Results>>,
    here: Mutex<HashMap<u64, Here>>,
}

impl Consoles {
    fn seated(&self, account: &str) -> bool {
        self.0.seats.seated(account, Instant::now())
    }

    /// The one player whose console is at `from`. None: nobody's, or two behind one router, who cannot be told apart.
    fn at(&self, from: IpAddr) -> Option<u64> {
        let here = locked(&self.0.here);
        let mut there = here.iter().filter(|(_, h)| h.from == from.to_canonical() && self.seated(&h.account));
        there.next().map(|(pid, _)| *pid).filter(|_| there.next().is_none())
    }
}

impl Accounts for Consoles {
    /// The game's token is the lobby ticket of its seat. What else the game says of itself is not looked at.
    fn sign_in(&self, peer: IpAddr, _: &str, token: &str) -> Option<u64> {
        let now = SystemTime::now().duration_since(UNIX_EPOCH).map_or(0, |d| d.as_secs());
        let who = ticket::check(&self.0.secret, Some(token.as_bytes()), now).ok().filter(|who| self.seated(&who.account));
        let Some(who) = who else {
            info!(%peer, "a console's sign-in was refused: no ticket of a seat here");
            return None;
        };
        // (on the threads that carry the matches, which must not wait for a disk)
        let pid = tokio::task::block_in_place(|| locked(&self.0.results).pid(&who.account));
        let pid = pid.map_err(|e| error!("the players: {e}")).ok()?;
        let mut here = locked(&self.0.here);
        here.retain(|_, h| self.seated(&h.account));
        here.insert(pid, Here { account: who.account, from: peer.to_canonical() });
        info!(pid, name = who.name, "signed in to the Online mode, from a Switch");
        Some(pid)
    }

    fn may_play(&self, pid: u64) -> bool {
        locked(&self.0.here).get(&pid).is_some_and(|h| self.seated(&h.account))
    }
}

impl Who for Consoles {
    fn account(&self, pid: u64) -> Option<String> {
        locked(&self.0.here).get(&pid).map(|h| h.account.clone())
    }
}

pub struct Door {
    tcp: TcpListener,
    tls: TlsAcceptor,
    nex: Arc<Hosted>,
    seen: UdpSocket,
    consoles: Consoles,
    endpoint: SocketAddrV4,
    authority: String,
}

fn bad(file: &Path, e: &dyn std::fmt::Display) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, format!("{}: {e}", file.display()))
}

/// What the game is shown: the certificate and its key, and the certificate once more as the authority it trusts (PEM).
fn shown(certificate: &Path, key: &Path) -> io::Result<(TlsAcceptor, String)> {
    let pem = std::fs::read_to_string(certificate).map_err(|e| bad(certificate, &e))?;
    let chain: Vec<CertificateDer<'static>> =
        CertificateDer::pem_slice_iter(pem.as_bytes()).collect::<Result<_, _>>().map_err(|e| bad(certificate, &e))?;
    if chain.len() != 1 {
        return Err(bad(certificate, &"one certificate, signed with its own key: the game trusts that one and no other"));
    }
    let key = PrivateKeyDer::from_pem_file(key).map_err(|e| bad(key, &e))?;
    #[allow(deprecated)] // (the same one as NobodyPlaysLonelyNow's own listener)
    let provider = Arc::new(rustls::crypto::ring::default_provider());
    let config = rustls::ServerConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&rustls::version::TLS13, &rustls::version::TLS12])
        .map_err(io::Error::other)?
        .with_no_client_auth()
        .with_single_cert(chain, key)
        .map_err(io::Error::other)?;
    Ok((TlsAcceptor::from(Arc::new(config)), pem.replace("\r\n", "\n")))
}

impl Door {
    /// Port 0: any six that are free (tests).
    pub async fn open(s: &Settings, secret: Vec<u8>, seats: Arc<Seats>, results: Arc<Mutex<Results>>) -> io::Result<Door> {
        let (tls, authority) = shown(&s.certificate, &s.key)?;
        let tcp = TcpListener::bind((s.bind, s.port)).await?;
        let port = tcp.local_addr()?.port();
        if port.checked_add(RELAY_STEP).is_none() {
            let why = "the Switch's port: 65530 at most, five more follow it";
            return Err(io::Error::new(io::ErrorKind::InvalidInput, why));
        }
        let seen = UdpSocket::bind((s.bind, port + SEEN_STEP)).await?;
        let consoles = Consoles(Arc::new(Inner { secret, seats, results: results.clone(), here: Mutex::default() }));
        let services = Services::new(Arc::new(consoles.clone()), results).answering(s.answers);
        let nex = Arc::new(Hosted::new(&config(s, port), consoles.clone(), Some(Box::new(services))).await?);
        Ok(Door { tcp, tls, nex, seen, consoles, endpoint: SocketAddrV4::new(s.public, port), authority })
    }

    /// Where a console's game is sent, and the authority it is told to trust there.
    pub fn told(&self) -> (String, String) {
        (self.endpoint.to_string(), self.authority.clone())
    }

    /// What the Infinity portal sees of the door, as long as it is open.
    pub fn sight(&self) -> Sight {
        Sight { nex: self.nex.clone(), consoles: self.consoles.clone() }
    }

    pub async fn run(self) {
        let Door { tcp, tls, nex, seen, consoles, .. } = self;
        tokio::join!(streams(tcp, tls, nex.clone()), sees(seen, consoles, nex));
    }
}

/// The door as the Infinity portal sees it (`portal.rs`).
#[derive(Clone)]
pub struct Sight {
    nex: Arc<Hosted>,
    consoles: Consoles,
}

/// What [`Sight::seen`] gives: the door's arenas and matches (of the kinds [`kind`] gives), their players by account, and
/// the gamertag of each player with a seat, by account.
#[derive(Debug, Default)]
pub struct Seen {
    pub rooms: Vec<Shown>,
    pub names: HashMap<String, String>,
}

/// The kind the portal shows a room or fight of the door as, for the lobby's kind: "switch-arena", "switch-room" or
/// "switch-quickplay".
pub fn kind(of: &str) -> &'static str {
    match of {
        "arena" => "switch-arena",
        "room" => "switch-room",
        _ => "switch-quickplay",
    }
}

impl Sight {
    pub fn seen(&self) -> Seen {
        let rooms = crate::online::shown(self.nex.service().rooms(), |pid| Who::account(&self.consoles, pid));
        let rooms = rooms.into_iter().map(|s| Shown { kind: kind(s.kind), ..s }).collect();
        Seen { rooms, names: self.names() }
    }

    /// The gamertag of each player with a seat, by account.
    pub fn names(&self) -> HashMap<String, String> {
        self.consoles.0.seats.names(Instant::now())
    }

    /// The door's matches under way: started, with two or more players. (Known by their rooms, whether the consoles talk
    /// directly or through the door's relay; the Online mode's [`crate::online::Online::under_way`] goes by its relay.)
    /// Each: its room's id and when it started, its kind, and its players' accounts, in the room's order.
    pub fn under_way(&self) -> Vec<((u32, u64), &'static str, Vec<String>)> {
        let rooms = self.nex.service().rooms();
        let started = rooms.into_iter().filter_map(|r| {
            let at = r.started?;
            let players: Vec<String> = r.players.iter().filter_map(|(pid, _)| Who::account(&self.consoles, *pid)).collect();
            (players.len() >= 2).then_some(((r.session.id, at), kind(if r.made { "arena" } else { "quickplay" }), players))
        });
        started.collect()
    }
}

async fn streams(tcp: TcpListener, tls: TlsAcceptor, nex: Arc<Hosted>) {
    let hosts = Hosts::default();
    loop {
        let (stream, from) = match tcp.accept().await {
            Ok(got) => got,
            Err(e) => {
                warn!("the Switch's door: {e}");
                tokio::time::sleep(Duration::from_millis(50)).await;
                continue;
            }
        };
        let Some(place) = hosts.enter(from.ip()) else { continue };
        let (tls, nex) = (tls.clone(), nex.clone());
        tokio::spawn(async move {
            let _place = place;
            let _ = stream.set_nodelay(true);
            let Ok(Ok(stream)) = timeout(PATIENCE, tls.accept(stream)).await else {
                return debug!(%from, "a console's connection was not opened");
            };
            let handed = Handed { peer: from, framing: Framing::WebSocket, admitted: None };
            if let Err(e) = nex.serve(stream, handed).await {
                debug!(%from, "a console's stream: {e}");
            }
        });
    }
}

/// The game server is told the port a console's game plays on, each time the game keeps its router's port open.
async fn sees(seen: UdpSocket, consoles: Consoles, nex: Arc<Hosted>) {
    let mut packet = [0; 64];
    loop {
        // (an error here is about an earlier packet)
        let Ok((n, from)) = seen.recv_from(&mut packet).await else {
            tokio::task::yield_now().await;
            continue;
        };
        if packet[..n].starts_with(&PIA) {
            if let Some(pid) = consoles.at(from.ip()) {
                nex.service().plays_on(pid, from.port());
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use infinity::token::Player;

    const SECRET: &[u8] = b"a test secret, of these tests only";

    fn consoles() -> Consoles {
        let results = Arc::new(Mutex::new(Results::in_memory().unwrap()));
        Consoles(Arc::new(Inner { secret: SECRET.to_vec(), seats: Arc::default(), results, here: Mutex::default() }))
    }

    fn seat(c: &Consoles, account: &str) -> String {
        let who = Player { id: account.into(), name: account.to_uppercase(), since: 0, until: 0, platform: 2 };
        c.0.seats.take(who, Instant::now()).unwrap();
        ticket::sign(SECRET, &format!("{account}|{}|9999999999|1|2", account.to_uppercase()))
    }

    #[test]
    fn a_seats_ticket_signs_in_and_nothing_else_does() {
        let c = consoles();
        let (home, ann) = (IpAddr::from([203, 0, 113, 5]), seat(&c, "ann"));
        let pid = c.sign_in(home, "whoever", &ann).unwrap();
        assert!(c.may_play(pid) && !c.may_play(pid + 1));
        assert_eq!((Who::account(&c, pid).as_deref(), c.sign_in(home, "", &ann)), (Some("ann"), Some(pid)), "keeps its id");
        let no_seat = ticket::sign(SECRET, "bo|BO|9999999999|1|2");
        let forged = ticket::sign(b"another secret", "ann|ANN|9999999999|1|2");
        let old = ticket::sign(SECRET, "ann|ANN|5|1|2");
        for bad in [no_seat.as_str(), &forged, &old, "", "ssbu-port.1.0123456789abcdef.Ann"] {
            assert_eq!(c.sign_in(home, "ann", bad), None, "{bad}");
        }
        assert!(c.0.seats.end("ann"));
        assert!(!c.may_play(pid) && c.sign_in(home, "", &ann).is_none(), "the seat is over: so is its ticket");
    }

    /// A console's TLS: it trusts the one certificate the seat routes told it, and no other.
    #[derive(Debug)]
    struct Told(Vec<u8>, Arc<rustls::crypto::CryptoProvider>);

    impl rustls::client::danger::ServerCertVerifier for Told {
        fn verify_server_cert(
            &self,
            shown: &CertificateDer<'_>,
            _: &[CertificateDer<'_>],
            _: &rustls_pki_types::ServerName<'_>,
            _: &[u8],
            _: rustls_pki_types::UnixTime,
        ) -> Result<rustls::client::danger::ServerCertVerified, rustls::Error> {
            let told = shown.as_ref() == &self.0[..];
            told.then(rustls::client::danger::ServerCertVerified::assertion).ok_or(rustls::Error::General("another one".into()))
        }
        fn verify_tls12_signature(
            &self,
            message: &[u8],
            cert: &CertificateDer<'_>,
            dss: &rustls::DigitallySignedStruct,
        ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
            rustls::crypto::verify_tls12_signature(message, cert, dss, &self.1.signature_verification_algorithms)
        }
        fn verify_tls13_signature(
            &self,
            message: &[u8],
            cert: &CertificateDer<'_>,
            dss: &rustls::DigitallySignedStruct,
        ) -> Result<rustls::client::danger::HandshakeSignatureValid, rustls::Error> {
            rustls::crypto::verify_tls13_signature(message, cert, dss, &self.1.signature_verification_algorithms)
        }
        fn supported_verify_schemes(&self) -> Vec<rustls::SignatureScheme> {
            self.1.signature_verification_algorithms.supported_schemes()
        }
    }

    /// The door on this computer, with a certificate as the deployment's guide makes one: where it is, and what it tells.
    async fn door(name: &str) -> (Door, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("opensmashmp-door-{name}-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let key = rcgen::KeyPair::generate().unwrap();
        let mut made = rcgen::CertificateParams::new(vec!["opensmashmp.game".to_string()]).unwrap();
        made.is_ca = rcgen::IsCa::Ca(rcgen::BasicConstraints::Unconstrained);
        let (certificate, key_file) = (dir.join("switch.pem"), dir.join("switch.key"));
        std::fs::write(&certificate, made.self_signed(&key).unwrap().pem()).unwrap();
        std::fs::write(&key_file, key.serialize_pem()).unwrap();
        let s = settings(0, certificate, key_file);
        let results = Arc::new(Mutex::new(Results::in_memory().unwrap()));
        // (the port is any free one for TCP: the six for UDP from it on may not all be)
        for _ in 0..20 {
            if let Ok(door) = Door::open(&s, SECRET.to_vec(), Arc::default(), results.clone()).await {
                return (door, dir);
            }
        }
        panic!("no six free ports");
    }

    fn settings(port: u16, certificate: PathBuf, key: PathBuf) -> Settings {
        let public = [203, 0, 113, 20].into();
        Settings { bind: Ipv4Addr::LOCALHOST, port, public, certificate, key, answers: Answers::default() }
    }

    #[test]
    fn the_door_relays_on_its_sixth_port() {
        let config = config(&settings(39431, "c.pem".into(), "c.key".into()), 39431);
        let relay = config.relay.unwrap();
        let at = |a: &str| a.parse::<SocketAddrV4>().unwrap();
        assert_eq!((relay.listen, relay.port), (at("127.0.0.1:39436").into(), 39436));
        assert_eq!(relay.address, Ipv4Addr::new(203, 0, 113, 20), "the public address, a number");
        assert_eq!(relay.game_server, 0x2338_0901);
        assert_eq!(config.nat_check, [at("127.0.0.1:39431"), at("127.0.0.1:39433")]);
        assert_eq!((config.address.as_str(), config.port), ("203.0.113.20", 39431));
        let stations = config.console_stations.unwrap();
        assert_eq!((stations.relay_address_type, stations.public_type), (2, 0x0B), "an IPv4 address; Pia 5.19's stations");
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_console_comes_through_the_door() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let (door, dir) = door("through").await;
        let (endpoint, authority) = door.told();
        let port = door.endpoint.port();
        assert_eq!(endpoint, format!("203.0.113.20:{port}"));
        let (consoles, service) = (door.consoles.clone(), door.nex.service());
        assert!(UdpSocket::bind((Ipv4Addr::LOCALHOST, port + RELAY_STEP)).await.is_err(), "the relay listens");
        tokio::spawn(door.run());

        // The game server, over TLS and in a WebSocket: a game's first packet (SYN, to the sign-in stream) is answered.
        #[allow(deprecated)]
        let provider = Arc::new(rustls::crypto::ring::default_provider());
        let told = Told(CertificateDer::from_pem_slice(authority.as_bytes()).unwrap().to_vec(), provider.clone());
        let config = rustls::ClientConfig::builder_with_provider(provider).with_safe_default_protocol_versions().unwrap();
        let config = config.dangerous().with_custom_certificate_verifier(Arc::new(told)).with_no_client_auth();
        let tcp = tokio::net::TcpStream::connect((Ipv4Addr::LOCALHOST, port)).await.unwrap();
        let name = rustls_pki_types::ServerName::try_from("opensmashmp.game").unwrap();
        let mut game = tokio_rustls::TlsConnector::from(Arc::new(config)).connect(name, tcp).await.unwrap();
        game.write_all(b"GET / HTTP/1.1\r\nUpgrade: websocket\r\nSec-WebSocket-Key: a\r\n\r\n").await.unwrap();
        let mut head = Vec::new();
        while !head.ends_with(b"\r\n\r\n") {
            head.push(game.read_u8().await.unwrap());
        }
        assert!(head.starts_with(b"HTTP/1.1 101"));
        const SYN: [u8; 18] = [0x80, 6, 0, 0, 0xaa, 31, 1, 0, 0x40, 0, 0, 0, 0, 4, 5, 0, 0, 0];
        game.write_all(&[&[0x82, 0x80 | SYN.len() as u8, 0, 0, 0, 0][..], &SYN].concat()).await.unwrap();
        let mut frame = [0; 2];
        game.read_exact(&mut frame).await.unwrap();
        let mut answer = vec![0; frame[1].into()];
        game.read_exact(&mut answer).await.unwrap();
        assert_eq!((frame[0], answer[0], answer[5], answer[6], answer[8]), (0x82, 0x80, 1, 31, 0x10), "SYN acknowledged");

        // What its router does: asked on the door's port, the answer says from where the question came.
        let udp = UdpSocket::bind((Ipv4Addr::LOCALHOST, 0)).await.unwrap();
        let mine = udp.local_addr().unwrap().port();
        udp.send_to(&[&101u32.to_be_bytes()[..], &[0; 12]].concat(), (Ipv4Addr::LOCALHOST, port)).await.unwrap();
        let mut said = [0; 16];
        let (n, from) = timeout(Duration::from_secs(3), udp.recv_from(&mut said)).await.unwrap().unwrap();
        assert_eq!((n, from.port(), &said[..12]), (16, port, &[&[0, 0, 0, 101][..], &u32::from(mine).to_be_bytes(), &[127, 0, 0, 1]].concat()[..]));

        // Which port it plays on: seen when it keeps its router's port open. (The game server learns it once the game
        // registered, which this one has not: that it is told is NobodyPlaysLonelyNow's own test.)
        let pid = consoles.sign_in(Ipv4Addr::LOCALHOST.into(), "", &seat(&consoles, "ann")).unwrap();
        udp.send_to(&[&PIA[..], &[0; 12]].concat(), (Ipv4Addr::LOCALHOST, port + SEEN_STEP)).await.unwrap();
        assert_eq!(consoles.at(Ipv4Addr::LOCALHOST.into()), Some(pid));
        service.plays_on(pid, mine);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[tokio::test]
    async fn the_door_shows_one_certificate_of_its_own() {
        let (door, dir) = door("shows").await;
        assert!(door.told().1.starts_with("-----BEGIN CERTIFICATE-----\n"));
        let (certificate, key) = (dir.join("switch.pem"), dir.join("switch.key"));
        let one = std::fs::read_to_string(&certificate).unwrap();
        std::fs::write(&certificate, format!("{one}{one}")).unwrap();
        assert!(shown(&certificate, &key).is_err(), "a chain: the game would trust only its first");
        assert!(shown(&key, &key).is_err() && shown(&dir.join("none.pem"), &key).is_err());
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_console_is_known_by_its_address_when_it_is_alone_there() {
        let c = consoles();
        let (home, other) = (IpAddr::from([203, 0, 113, 5]), IpAddr::from([203, 0, 113, 6]));
        let ann = c.sign_in(home, "", &seat(&c, "ann")).unwrap();
        assert_eq!((c.at(home), c.at(other)), (Some(ann), None));
        let bo = c.sign_in(home, "", &seat(&c, "bo")).unwrap();
        assert_ne!(ann, bo);
        assert_eq!(c.at(home), None, "two behind one router");
        c.0.seats.end("bo");
        assert_eq!(c.at(home), Some(ann));
    }
}
