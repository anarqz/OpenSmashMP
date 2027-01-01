# How SmashMP's pieces fit together

SmashMP is five projects that meet on this server:

| Piece | Where | What it is |
| --- | --- | --- |
| The server | this repository (`rust/`) | the lobby and relay the games join, behind Infinity's sign-in |
| PC game | anarqz's fork of OpenSmash-Ultimate | the recompiled game, installed and started by Infinity Launcher (`infinity.json`) |
| PS5 game | the same fork, `runtime/` with `__PROSPERO__`, `tools/ps5` | SmashStation's PS5 port on the PC's runtime, with an Infinity sign-in |
| Switch patch | the same fork, `nx/` (draft), built with infinity-sdk `switch/` | the real game on a Switch, through the Infinity app |
| HewDraw Remix | HDR-Development's releases | the gameplay overhaul, installed by the PC game's setup |

## HewDraw Remix

**Nothing to merge.** OpenSmash already installs HDR: `tools/hdr.py` downloads the release named in `tools/hdr_pin.json`
(v0.50.12), checks its size and SHA-256, and applies it through OpenSmash's own mods support (`tools/mods.py`,
`tools/os_mods.py`). HDR's source (`HewDraw-Remix`) is needed only to change HDR itself, and SmashMP changes nothing in it,
so there is no submodule: a fork of HDR would only be a copy to keep up.

What the fork adds:

- **Install HewDraw Remix**, an optional setup step in Infinity Launcher (`-Hdr`, `tools/hdr_setup.py`, Windows and Linux).
- **Play mode** (HDR or the player's own mods), in the launcher's settings and read at each start (`config/play_mode.txt`).
- **One HDR queue on this server.** OpenSmash splits HDR's Quickplay by region (`hdr1` NA, `hdr2` EU, `hdr3` SA). This server
  has no regions, so both games use the one code `hdr` here. The lobby keys players by code, so HDR players only meet HDR
  players.

Keep `hdr_pin.json` as upstream OpenSmash has it: everyone in a match must run the same HDR, and OpenSmash's players and
ours share its releases.

## SmashStation (PS5)

### What MKWRecompMP does

MKWRecompMP keeps its PS5 port inside the mod's repository (`mkwmp/ps5`). The port builds the **same mod sources as the PC**
(`native/probe`) and links the Infinity SDK in. So the PS5 and the PC are one program at one version: the same accounts,
friends and rooms, and every PC change reaches the PS5 in the same commit. A helper installer on the PC (`ps5/installer`)
builds the package from the player's game in WSL and sends it to the PS5 over FTP. The sign-in is the SDK's own account
page (`infinity_page`, from infinity-sdk `parts/`) in the game's menu: a QR code for the phone, then Infinity's Discord
sign-in.

### Where SmashStation stands: done the MKWRecompMP way

SmashStation (geeohgeesus' port, a snapshot of OpenSmash v0.6.0) is now a platform of the PC fork, as MKWRecompMP's `ps5/`
is. Its PS5-only files sit in the fork unchanged, its guarded edits were re-applied on top of upstream 0.6.8, and the PS5
is built from the same runtime as the PC. So both are at simulation **5** and rollback-netcode **18**, and this server
pairs a PC player with a PS5 player. The separate SmashStation fork is retired. The fork's `docs/PS5.md` has the
details.

- **Sign-in:** the SDK's own account page (`infinity_page`, phone mode: a QR code, then Infinity's Discord sign-in), as
  MKWRecompMP's, then the ticket from `POST /signin/v1/ticket`. **Settings → Online → Online network** picks OpenSmash,
  Infinity or Offline.
- **Install:** a setup app for Windows and Linux (`tools/ps5/installer`, Python built in), as MKWRecompMP's helper
  installer. It downloads the prebuilt PS5 app (no game files in it), sends it over FTP with the player's own game
  (`.xci`, `.nsp` or `.nsz`, update 13.0.5, `prod.keys`), and registers it with ShadowMountPlus. The console compiles
  the game on first launch.
- **PC against PS5:** the PS5 has no rollback. It says so to the games it plays with (RBW_OFF), the PC then plays that
  match on the game's own netcode at once, and the PS5 fixes its clock in online matches as the PC does.

What only a console can prove: the PS5 app running, and a PC-against-PS5 match over the network.

## Switch

A real Switch speaks NEX over TLS and PIA peer to peer, not OpenSmash's netcode, so it can't play a PC or a PS5.
Switch players meet Switch players only. This server gives them a door of their own:

- `switch.rs` (`--switch-port`, `--switch-address`, `--switch-cert`, `--switch-key`) and the `/seat/v1` routes in
  `signin.rs`, for the kit's `sign_in = "seat"`;
- the room kinds `switch-arena`, `switch-quickplay` and `switch-room`, kept out of the listing's `rooms`.

Infinity marks `opensmashmp` as "players on a Nintendo Switch only meet each other". The patch draft (`nx/`) builds with
the kit. Its first console try crashed at boot: the kit starts its seat sign-in before the game has set up its network.
The fix belongs in the kit (INFINITY-REVAMP). Until then, nothing of the Switch goes live: no patch entered, no
`switch-*` kinds on the live server.

## Who does what

| | Owner |
| --- | --- |
| Infinity SDK (and its PS5 library build) | INFINITY-REVAMP |
| Infinity Launcher (network choice, OpenSmash sign-in, setup options) | INFINITY-LAUNCHER |
| The live server, its VM and DNS; NobodyPlaysLonelyNow (needed for Quickplay's max ping) | WINDOWS-INFINITY-INFRA |

## Order of a release

1. Deploy this server first when a release needs a server change. A new player must not be paired with one whose
   simulation differs.
2. Release Infinity Launcher when the game needs a newer one. Its version is the game's `min_launcher`.
3. Release the game: the PC zips with `infinity.json`, plus the PS5 app zip and the two PS5 setup apps in the same
   release (the fork's `docs/PS5-SETUP.md`).
4. Switch: after the kit's fix and a console try, deploy the Switch door, then enter the patch at Infinity.
