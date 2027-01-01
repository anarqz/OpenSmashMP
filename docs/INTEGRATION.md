# How SmashMP's pieces fit together

SmashMP is four projects that meet on this server:

| Piece | Where | What it is |
| --- | --- | --- |
| The server | this repository (`rust/`) | the lobby and relay both games join, behind Infinity's sign-in |
| PC game | InfinityMP's fork of OpenSmash-Ultimate | the recompiled game, installed and started by Infinity Launcher (`infinity.json`) |
| PS5 game | anarqz's fork of SmashStation-Ultimate, branch `infinity` | geeohgeesus' PS5 port of OpenSmash, with an Infinity sign-in |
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

### Where SmashStation stands

SmashStation is a snapshot of OpenSmash **v0.6.0**, with no shared git history. Against v0.6.0 it:

- removes OpenSmash's PC launchers, tests and docs;
- adds 190 PS5-only files, about 39,000 lines (`runtime/ps5`, `tools/ps5`, `sce_sys`, and PS5 libraries under
  `third_party`);
- changes 66 shared runtime files (about 5,400 lines added, 700 removed), mostly behind PS5 guards, with `gpu_vk.c`,
  `host.c`, `hle_fs.c`, `gpu_menu.c`, `hle_skyline.c`, `linux/win32.c`, `kernel.c` and `net_relay.c` carrying most of it;
- changes about 170 tools files (mods, stages, build), and adds PS5 tests under `tools/dev`.

Unlike MKWRecompMP, the console compiles each player's game on first launch, so it needs no PC helper installer.

The `infinity` branch adds the Infinity network: the SDK in the PS5 launcher, the SDK's own account page (`infinity_page`,
phone mode: a QR code, then Infinity's Discord sign-in), as MKWRecompMP's, the ticket from
`POST /signin/v1/ticket`, and `SSBU_OFFICIAL_LOBBY` pointing at this server.

### The gap: one simulation

This server pairs only games that compute the same fights: the same build, simulation version, mods and code.
SmashStation is at OpenSmash's simulation **1**, and the PC fork, now at upstream 0.6.7, is at **5**. So today PS5 players
meet PS5 players, and PC players meet PC players.

A separate fork can't close that gap. It closes when the PS5 is built from the same runtime as the PC, which is what
MKWRecompMP does.

### Recommendation

1. **Now:** ship the PS5 from the SmashStation fork (`infinity` branch). PS5 players play each other on Infinity with the
   same accounts and sign-in as PC players. The fork can become a submodule of this repository (say `clients/ps5`) once the
   branch is pushed, to pin which PS5 build goes with which server.
2. **Next, for cross-play:** bring the port into the PC fork as a platform of the same runtime, as MKWRecompMP's `ps5/` is.
   - Add SmashStation's PS5-only files unchanged.
   - Re-apply its guarded edits to the 66 runtime files on top of 0.6.7.
   - Build the PS5 with the fork's `build_game`.

   The PC build must come out unchanged, which the PC test suite checks. The PS5 side can be compile-checked here with the
   payload SDK's clang, but only a console can prove it runs. Expect several days of work plus console testing, and
   after that every upstream OpenSmash update reaches the PS5 as well.
3. Then retire the separate fork, and take geeohgeesus' later PS5 fixes into the fork as patches.

## Who does what

| | Owner |
| --- | --- |
| Infinity SDK (and its PS5 library build) | INFINITY-REVAMP |
| Infinity Launcher (network choice, OpenSmash sign-in, setup options) | INFINITY-LAUNCHER |
| The live server, its VM and DNS; NobodyPlaysLonelyNow (needed for Quickplay's max ping) | WINDOWS-INFINITY-INFRA |

## Order of a release

1. Deploy this server with the games-of-different-simulations fix first. A new PC player must not be paired with one on
   0.7.4.
2. Release Infinity Launcher with the network choice. Its version is the game's `min_launcher`.
3. Release the PC game (0.8.0) with `infinity.json`.
4. Release the PS5 build from the SmashStation fork.
