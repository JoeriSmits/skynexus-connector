# SkyNexus Connector

An optional tray app for [SkyNexus](https://skynexus.nl), the EFB for flight-sim pilots. It reads your own aircraft (and the traffic the sim knows around you) from MSFS 2020/2024 or X-Plane 11/12 on this computer and streams it to your own SkyNexus map: about once a second in the air, four times a second while you taxi and dock, so the EFB's docking board can count down the last metres to the stop point. Without it, the map keeps matching you on the VATSIM feed as before.

**Download:** the latest installer is on the [Releases](https://github.com/JoeriSmits/skynexus-connector/releases/latest) page (Windows `-setup.exe`, per-user, no admin rights; macOS `.dmg` for X-Plane). Installed copies update themselves. [Privacy](PRIVACY.md) · [Code signing policy](CODE_SIGNING_POLICY.md)

Tauri 2, Rust core, tray only (no window). Windows first; the macOS build covers X-Plane. MIT licensed.

What it does not do: install anything in the sim, write to the sim, open a listening port, scan processes, or store frames. Connections are outbound only: the SkyNexus web app (pairing, tickets, health, GSX gate probes and the airports you have scenery for) and the relay, and on this computer the sim and the add-ons it reads (GSX Pro, TechLog). The one file of the sim's it writes is MSFS's `exe.xml` add-on list, for "Start with MSFS" (see below), and only its own entry there. It reads MSFS's `UserCfg.opt` and your packages' manifests and `.bgl` files for the airport codes of your installed scenery (see below), and changes none of them.

## Dev quick start

Needs Rust stable (`rustup default stable`) and Node 22.

```sh
npm install                 # only the Tauri CLI, local to this folder

# A whole flight without a sim, without a network: frames as JSON on stdout
npm run replay              # = --headless --offline --replay src-tauri/fixtures/eddf-departure.json

# The tray app on a replay, against a local web app and relay
cd src-tauri
cargo run -- --replay fixtures/eddf-departure.json --base-url http://localhost:3000 --relay-url ws://localhost:8003 --ephemeral --print-frames
```

Tests and lint:

```sh
npm test                    # cargo test
npm run lint                # cargo clippy --all-targets -- -D warnings
npm run build:app           # release .app (macOS) without the DMG step
CI=true npm run build       # all bundles; CI=true skips the Finder styling the DMG step needs a GUI for
```

CI (`.github/workflows/ci.yml`) runs `cargo fmt --check`, clippy and the tests on Windows for every pull request.

The Windows-only SimConnect code type-checks from a Mac with `rustup target add x86_64-pc-windows-msvc` and `cargo check --target x86_64-pc-windows-msvc`, but the Tauri build script wants `llvm-rc` for the Windows resource file. Install LLVM, or put a stub named `llvm-rc` on `PATH` for a check-only run (it never links).

## Flags

| Flag | Meaning |
|---|---|
| `--replay <file>` | Play a recording instead of looking for a sim. Loops unless `--replay-once`. `--replay-speed 10` plays faster. |
| `--headless` | No tray. Logs the tray lines to stderr and pairs on the command line (prints the link and code). |
| `--offline` | Never contact SkyNexus or the relay; implies `--print-frames`. |
| `--print-frames` | Every frame as one JSON line on stdout. Output can be replayed with `--replay`. |
| `--base-url <url>` | Web app for pairing and tickets. Default `https://app.skynexus.nl`. |
| `--relay-url <url>` | Relay base (`/v1/connector/ws` is added). Default `wss://charts.skynexus.nl`; a build can bake another in with `SKYNEXUS_CONNECTOR_RELAY_URL`. |
| `--ephemeral` | Keep the credential in memory, not in the OS keychain. |
| `--no-browser` | Do not open the browser during pairing. |
| `--hz <1-2>` | Own-aircraft frame rate in the air. Default 1. On the ground below 40 kt it is always 4 Hz (the relay allows at most 5 frames per second). |
| `--gsx-record <file>` | Record GSX Pro's local Remote API to a file until Ctrl+C. No tray, pairing or relay. |
| `--gsx-gate-test <file>` | Find out by which form of its name GSX knows your gate; see [Diagnostics](#diagnostics). No tray, pairing or relay. `--watch` after it keeps writing what changes for 30 minutes. |
| `--flight-record <path>` | Write what MSFS says around take-offs and landings to a file (or to a new file in a folder); see [Diagnostics](#diagnostics). MSFS on Windows. No tray, pairing or relay. |
| `--launched-by-msfs` | Set by the `exe.xml` entry: quit once MSFS has closed. |

The keychain entry is per web-app host, so a dev `--base-url` never touches the production credential. Release builds accept plain `http://` and `ws://` only for localhost; anything else must be `https://` or `wss://`, and a relay URL handed out in a ticket must be `wss://`. Release builds on Windows have no console, so use a debug build for `--headless` there.

## How it works

1. **Pairing** (RFC 8628 in shape; a busy or rate-limited start is waited out, and an evicted code starts over once). `POST /api/connector/pair/start` gives a code; the browser opens `/connect?code=ABCD-EFGH`; the signed-in user clicks Allow; `POST /api/connector/pair/poll` (honouring `interval` and `slow_down`) returns a long-lived `snc_...` credential, kept in Windows Credential Manager or the macOS Keychain. The code also shows in the tray, for a browser on another device.
2. **Tickets.** The credential buys a 15-minute ES256 ticket at `POST /api/connector/ticket`, refreshed 90 s before expiry. Expiry runs on the monotonic clock from `expires_in`, so a PC with a wrong clock still works; the JWT time is only used to warn about the clock. `Retry-After` on 429 and 503 is honoured. 401 means revoked (sign out); 403 `not_enabled` keeps the credential and asks again every 5 minutes.
3. **Relay.** WebSocket to `/v1/connector/ws`; the first message is `{"type":"auth","ticket":...}`, then the relay acks `ready` and the connector sends bare frames. At the refresh time it sends the new ticket as another auth message on the same socket and the relay acks `ready` again, so the stream never stops for a refresh; a relay that does not ack within 5 s (one without renewal) gets a reconnect with that ticket. The ticket never goes in the URL (the relay answers `?ticket=` with HTTP 400). Backoff with jitter; close 4001 refreshes the ticket at once, 4003 fetches a new one (it also means the clock is off), 4029 waits 45 s, 1009 means a frame was too big; an upgrade answered 429 or 503 backs off from 5 s to 60 s.
4. **Frames:** `{v:1, t, sim, own:{lat, lon, altFt, gsKt, hdg, trk, vsFpm, onGround, fuelKg?, gwKg?, zuluSec?, placedAt?, crashedAt?, callsign?}, traffic?:[{id, callsign?, lat, lon, altFt, gsKt, hdg, onGround?, type?, from?, to?}]}`. Own latitude and longitude carry 6 decimals (about 0.1 m, so the docking board's STOP within 1 m works on real positions), traffic 5. `fuelKg` is total fuel on board in whole kilograms (MSFS `FUEL TOTAL QUANTITY WEIGHT` in pounds, converted; X-Plane `sim/flightmodel/weight/m_fuel_total`); it is left out when the sim gives no finite value of 0 or more, and fuel alone never triggers a frame, so a parked aircraft with the APU running stays on its heartbeat. `gwKg`, from MSFS only, is the weight of the whole aircraft (`TOTAL WEIGHT`, converted, 1000 to 1,000,000 kg, else left out); it never triggers a frame either. `zuluSec` is the simulator's own UTC clock in whole seconds since midnight (MSFS `ZULU TIME`, X-Plane `sim/time/zulu_time_sec`), which differs from `t` (the PC's real time) when the flight is set at another hour; it never triggers a frame either. `placedAt` and `crashedAt`, from MSFS only, are when the sim last loaded a flight or moved the aircraft itself (system events `FlightLoaded` and `PositionChanged`) and when it last crashed (`Crashed`), in epoch ms as `t`; they stay on every frame of that connection to the sim, so a dropped frame loses nothing, and never trigger one. A target's `type` (an ICAO type designator from `ATC MODEL`, left out when that holds anything else), `from` and `to` (`AI TRAFFIC FROMAIRPORT` and `TOAIRPORT`) are from MSFS only, asked every 10 s in a definition of their own. Own position goes out when it changes: at most 4 times a second while the aircraft is on the ground and slower than 40 kt (taxi and docking), at most `--hz` times a second otherwise. The switch has hysteresis: back to the air rate above 45 kt or once airborne, so a roll near 40 kt does not flap. A parked aircraft sends only a 5 s heartbeat (the map calls a stream stale after 10 s). Traffic rides along at most every 2 s: the nearest 150 (the relay rejects more), cut further to stay under 15 KB (first `from` and `to`, then `type`, then the farthest aircraft) (the relay's limit is 16 KB). Target ids and callsigns are trimmed printable ASCII; a non-ASCII callsign is left out rather than mangled.
5. **GSX** rides on the frames of MSFS as `gsx` (the block, or `null` for 15 s once GSX went away), `gsxParkings` and `gsxBills`; see [GSX Pro](#gsx-pro-msfs-on-windows).
6. **Sign out** revokes the device (`DELETE /api/connector/devices` with the credential) and forgets the credential.

All web app request and response shapes live in `src-tauri/src/api.rs`; the relay protocol in `src-tauri/src/relay.rs`. Frames only ever go from your connector to your own map: the relay forwards them to the browser tabs of the same account and never back to a connector.

## Simulators

Auto-detect tries, every 5 s until one answers: MSFS, the X-Plane web API, X-Plane UDP.

- **MSFS 2020/2024 (Windows):** SimConnect, with `SimConnect.dll` loaded at runtime from an absolute path beside the exe only (`LoadLibraryExW` with `LOAD_LIBRARY_SEARCH_APPLICATION_DIR | LOAD_LIBRARY_SEARCH_SYSTEM32`; never the current directory or `PATH`). It is loaded once and never unloaded: its pipe I/O completes on the thread pool, also after a connection is closed (`tests/simconnect_close.rs` tests that against a fake server). `SimConnect_Open` is called only when MSFS's pipe exists (or a `SimConnect.cfg` or the registry points elsewhere), as each failed call leaves handles open. Without the DLL the tray says "SimConnect.dll missing next to the app; reinstall". The DLL is in `src-tauri/vendor/` (Microsoft's, from the MSFS SDK, under its EULA and not MIT; see the README there); the installer places it next to the exe. For a debug build, copy it next to `target/debug/skynexus-connector.exe`. Own aircraft with the changed-only flag (position epsilon 0.000001°, about 0.1 m): once per second in the air (every 11th visual frame at `--hz 2`), every 3rd visual frame on the ground below 40 kt (5 Hz even at 15 fps; the driver sends 4). The request is replaced only when the aircraft changes between those states, so the airborne part of a flight costs no more SimConnect traffic than at 1 Hz; traffic (aircraft and helicopters within 80 km) every 2 s. GSX's L:vars, its de-icing fluid and the aircraft's weight have a data definition each, asked every 5 s, so one that is refused leaves the others as they are. vPilot never sets the on-ground flag for injected aircraft, so it is inferred from height above ground and speed. Every 2 s it also asks the "Sim" system state: 1 is a flight, 0 the menus or loading (tray: "MSFS running, no flight loaded", nothing streamed). MSFS 2024 answers nothing at all while it starts, and a connection opened too early can stay mute for good, so one with no "Sim" answer 45 s after opening is replaced; after that, 15 s of silence in a flight or 120 s outside one counts as gone.
- **X-Plane 12.1.1+:** the built-in web API on `localhost:8086`. If X-Plane answers 403, untick "Disable incoming traffic" in Settings > Network. X-Plane pushes changed values at about 10 Hz, enough for the 4 Hz taxi rate. Traffic comes from the TCAS target datarefs that xPilot (XPMP2), LiveTraffic and X-Plane AI fill.
- **X-Plane 11 and 12.0:** UDP RREF to port 49000 from an ephemeral local port, own aircraft at 10 Hz (so each 4 Hz taxi frame has a fresh sample) and the multiplayer slots at 5 Hz. Traffic from the 19 legacy multiplayer slots, without callsigns.

## GSX Pro (MSFS on Windows)

While MSFS is connected, the connector looks for GSX Pro and reads its local Remote API (a WebSocket on `127.0.0.1`, wire protocol 1; the port is `remote_server_port` in `CouatlAddons.ini`, 8744 without it). "Read GSX" in the tray and the ticket's `features` turn reading off. All of it is in `src-tauri/src/gsx/`.

- **Health:** `POST /api/connector/gsx` with `{health: {code, connectorVersion, schema: 1, reading}}`, only when it changed; a GSX that starts or stops, once that held for 5 s. GSX's port answers before GSX runs and says so; that is `GSX_NOT_RUNNING`, and the socket is kept until GSX runs. After a socket drops, and for 90 s after GSX said that it restarts, a port that is closed is `GSX_NOT_RUNNING` too, not `GSX_NO_API`. There is no GSX version to report.
- **Block:** `gsx: {v: 1, apt?, gate?, gateType?, svc: [{id, s, c}], pax?: {board, total}, cargo?: {done, total}, cargoPct?, done?, last?, wait?: [{id, t, at}], planErr?, deice?: {at, type?}, msg?: {t, at}}`, at most 1500 bytes (over that `planErr` goes first, then `msg`, then the last waits). `s` is GSX's raw state 1 to 7. `pax` and `cargo` come from Boarding's detail (passengers also from the sim's L:vars), `cargoPct` only exists as an L:var; GSX's progress text switches unit and is not used. GSX shows a service as completed for 10 s only, so `done` keeps when Boarding, Refueling and Catering were completed, until that turnaround is over (the pushback moves, deboarding starts, another gate, airport or aircraft, a minute without an airport), for 3 hours, until MSFS had no flight for 5 minutes, or until its connection was lost for 90 s before the flight was back.
- **Waits:** `wait` is what a service that runs (state 4, 5 or 7) or says it is completed (6: Boarding can stand there over a door) waits for the pilot to do, `detail.waitConditions` in GSX's own words (at most 48 characters, at most 3, the oldest first), and since when. `waitingFor`, another vehicle, is never read. GSX drops such a text for a moment and gives it again, so the same service and text keep their `at` when they are back within 5 s, also over a dropped socket. A text that only differs in its numbers (a countdown) is the same one; a word with a capital in it ("1L") is a name, not a number. A door that opens by itself is in it too, for a few seconds: what to show is up to the EFB.
- **Messages:** `msg` is the last text GSX showed (`/message`) that asks for something: one with "please", "cannot", "can't", "unable" or "must" in it, and no "invoice" or "receipt"; at most 100 characters, and since when. It goes out while GSX shows it and for 60 s after, and is gone with GSX, at another airport, or with the next such text. The same text (but for its numbers) that GSX shows again within 5 s, or within 60 s after a dropped socket, keeps its `at`.
- **Another plan:** `planErr` is `simbrief.error` (at most 120 characters) while that is the status, but for "No SimBrief plan loaded", which every turnaround starts with.
- **De-icing:** `deice.at` is when DeIce was completed (6, or 7 that falls back to 1; from 5 to 1 it was cancelled), and `type` the fluid, 1 to 4, from `L:FSDT_GSX_DEICING_TYPE` then, or while it was performed (an L:var nobody set reads 0, and it is left out). It stays over the push and goes with the next Boarding that is performed, another airport or aircraft, a minute without an airport, after 3 hours, and with MSFS as `done` does. A GSX or socket that stops while it de-ices completed nothing.
- **Receipts:** `gsxBills: [{at, apt, k, op, cur, amt}]`, at most 8, the newest last, when they change and every 60 s. `/receipt` is an HTML document, mostly a logo and styles; it is read as text on arrival (scripts, styles, comments and tags removed) and only what its title says before RECEIPT or INVOICE ("CATERING", else "Service"), the operator, the number and the amount in the table row "Total" are kept ("€47.25", "9.876,50 €", "USD 7"; a currency sign, an ISO 4217 code or a known abbreviation). That is the first cell of the row with a digit, its text read over inline tags and comments; when it is no clear amount (no such row, two that differ, a minus, two digits with only a tag between them, a number that can be read two ways) nothing is sent. One per receipt number, so one GSX gives again is no second one. A number as GSX makes them ("GSX-20260102T030405Z-XAAA") says the airport, and the time when that is within a day of now; else they are GSX's and the moment it came. They stay until another account or sim, or MSFS is gone as for `done`.
- **Bills GSX is making:** also on `gsxBills`, one for each of `/billing.builders` with a subtotal over 0. `k` is its name in capitals, `op` who does it according to `/operators` when it first goes out (ground handling: `handling`), else its name, `apt` GSX's airport, and `at` when the builder was first seen in this turnaround, also over a dropped socket. GSX's amounts are dollars: with a rate in `fxSnapshot` they are sent in the local currency, by its ISO code (receipts keep theirs as printed), rounded to cents, else as `USD`, and not at all when GSX's own currency (`canonicalCurrency`) is another one. GSX sends all of it every second while a timer runs; what did not change is not sent. A subtotal that changes sends the bill again with the same `at`, `k` and `op`; when the builder goes (GSX takes it away or stops, or has no airport) its last amount stays. Back within 10 min at the same airport with as much or more it is the same bill, else another one. At most 32 are followed in a turnaround. A receipt for the same (the same words of what is sent, the same airport) takes its place, under the bill's `at`, `k` and `op`, and after a receipt there is no bill for the same in that turnaround: never both. That is a bill of the turnaround that runs, or by the time in the receipt's number one of the turnaround that falls in (from 10 min before its first bill until 30 min after it ended). A time that falls in no turnaround that ended is of the one that runs, as GSX's clock may be the sim's; any other receipt is a bill of its own, also when its bill is not one of the last 8 any more. Boarding or Deboarding that is asked for after one of them ended (one that a GSX restart cuts short did not), and another airport, start new bills; a builder that is still there then only does when its first line is about something else (at another airport: also when its subtotal changes), so that no amount counts twice. A change of only the amount, the currency or the rate is never a new bill at the same airport.
- **Gate names:** `gsxParkings: {apt, names, spans?}`, when the airport changes and every 60 s. Each name as often as GSX has it, so the EFB sees which are ambiguous; one over 24 characters is left out. A list of more than 400 names or 8 KB is not sent at all. `spans` has the largest wingspan of each (`maxWingspan`) in whole metres, 0 when it is unknown or 200 and up (GSX says 999 for no limit); it is left out when all are 0, and when the list is over 8 KB with it.
- **Commands** from the account's own EFB, over the relay: `gsx.gate` (`gate.select` with `force: false`, which only prepares the gate; an answer that names another gate is `wrong_gate`), `gsx.simbrief` and `gsx.read`. Nothing else reaches GSX but the gate probe's `gate.select` (below): no services, no pushback.
- **The gate** is asked for by one identifier of GSX's parking after the other, the next only when GSX answers `not_found`: `uiGateName` as GSX has it and trimmed, `uiName` the same two ways, `bglName`, `number`. When GSX does not say the `bglName`, the one in the airport's profile is used (`customizedParkings`: the entry, or the rule of a whole letter, whose template with `#` for the number and `§` for the suffix letter gives the gate's `uiName`, when it is the only one), and last, when that says nothing of the gate, the one the gate name implies ("Gate H 2" of "Gate H2"; with a profile that can be the only name GSX finds it by), unless the profile has that letter and number already, or a rule for that letter that is not understood. Nothing is sent that the profile says is another listed gate's BGL name; what it does not say clearly holds nothing back that GSX itself calls the gate. Digits alone are not sent as text when they could be another parking's number. Last of all, when GSX says neither the `bglName` nor the `number`, a gate name with one word of digits and no other digit ("Stand 142", not "Gate K35") is asked for by that number, sent as a number, unless another parking may have it: GSX knows a parking by its number when it does not say it (seen at LPPT). A value GSX could take for another parking too is left out, as is one with `*` or `?`. Between two tries what GSX said meanwhile goes first, and after 6 s there is no new one. Whatever it was asked by, the gate in GSX's ok is compared with the one SkyNexus asked for.
- **Hands off:** a gate the pilot chooses in GSX is not overridden. GSX does not say which gate it prepares while the aircraft taxies, so its menu pages are looked at (the entries' texts, no titles): one that lists the airport's gates, or names one in brackets that is not the one GSX took from SkyNexus, and from then on `gsx.gate` is refused with `already_selected`, also between two tries. A page that comes before its airport's gates is judged when they are there, by the lines that can name a gate (seen at no airport they are kept until an airport they match, or until GSX stops); a page of one airport never counts at another. A gate of the arrival that is chosen while GSX still has the departure is not noticed. The same goes for the airport in the first data of a GSX that ran before the Connector looked, as its pages were not seen, unless the aircraft is parked there or the Connector followed that airport until at most 30 s before. It ends when GSX has another airport (or none, for 10 s) or stops; a dropped socket does not end it. Parked at a gate (GSX named that one for 20 s, on this socket) GSX's own guards hold. A gate picked on GSX's map without such a page is not noticed.
- **Gate probe:** parked at a gate, the Connector asks GSX for that same gate once, to learn which identifier GSX finds it by at that airport and scenery. Parked there, GSX refuses it (`already_parked`) and changes nothing, and its refusal names the gate's `bglName` and `number`. Only while GSX is read and runs, its `state` is 5, its `parking` key is that gate, no service is requested, running or completing, GSX says its menu is not shown (one it does not speak of counts as shown), no EFB command runs and hands are not off, and only once all that held for 20 s without a break. Once per airport and gate in a run (also over a new socket), at most 10 in a run. It asks by the identifiers of **The gate** above, in that order and with the same rules (a gate whose name is not unique is not asked for), at least 300 ms apart, and right before every message hears GSX and looks at all of it again; what broke ends it. It stops at the first answer that is not `not_found`; an ok (GSX prepared a gate after all) ends it at once and says so in the log, with the gate GSX took. Never `force`, `revokeServices`, a menu command or a pattern. An EFB command goes first: one that waits when the probe is due runs before it, and one that comes while the probe waits to send its next message ends the probe (what was tried is posted) and runs. Only one that comes while GSX answers a probe message is `busy`. The probe's answers never go to the EFB as `last` or count for hands off. `POST /api/connector/gsx-gate` with `{v: 1, ver, apt, parkings, profile, gate, ui, tries: [{f, v, c}], found}`, at most 4096 bytes and 12 tries: GSX's airport, how many parkings it lists there, `profile` (the first 8 bytes of SHA-256 over its parking names, sorted, in hex, which tells sceneries apart), the gate's `uiGateName` and `uiName`, every try (the field, the value sent, GSX's code, `timeout` without an answer) and `found`, the `bglName` and `number` of the gate in an `already_parked` or `already_selected` answer, else null. It is posted in the background, once more after 30 s when that failed; a 404 or 503 ends probing for the run, and what still waits to be posted is dropped. A failed post never touches reading GSX.
- **Messages are cut down on arrival** to the fields above, each parking to the identifiers it can be asked for by, a menu page to the texts of its entries, billing to its builders' names, amounts and first lines, and a receipt to its few texts and its total (a message can be 1.7 MB), and a malformed one changes nothing.
- **Log:** one line per change, such as `gsx timeline Boarding 5 pax 4/11 cargo 1/2 pct 35`, at most one a second. Also every gate SkyNexus asked for, with GSX's airport and whether the aircraft was on the ground, and every try of it (the identifier, its value, and GSX's code, with the names of the candidates of an ambiguous one, or the code and gate of its ok), the outcome of a SimBrief reload and the `gen` and status of GSX's plan, when GSX has a gate and which, which service waits for the pilot, for what, and how long that stood, every text GSX shows that asks for something (the rule of `msg`, at most 100 characters, once per showing; no other text), the gross weight and the fuel of the sim when Boarding completes and when the push starts, whether the plan GSX does not take differs in aircraft or airports, that the aircraft was de-iced and the fluid type, of a receipt what it is for and the total, of a bill GSX is making what it is for and the amount (of each kind at most one a minute, and the last), that and why SkyNexus keeps its hands off, one line per gate probe (the airport, the gate, every try with GSX's answer, and what was found), and why GSX stopped (the engine event, a hello, or how the socket went) with the verb last sent to it and how long before. It stays on this computer.

The tests replay two sanitised recordings (`src-tauri/tests/fixtures/gsx/turnaround-*.jsonl`) over a local WebSocket through all of that. What the frames carried is in `turnaround-*.blocks.jsonl`; `GSX_UPDATE_GOLDEN=1 cargo test golden` writes those again. `--gsx-record <file>` records the Remote API; keep recordings out of the repo.

## Installed scenery (MSFS on Windows)

The Connector tells SkyNexus which airports you have scenery for in MSFS 2020 and 2024, so the booking map of a virtual airline can mark them. It sends the sim and a list of airport codes (ICAO), nothing else of your packages.

- **Where it looks:** `InstalledPackagesPath` in `UserCfg.opt`, then the packages in `Community` and the `Official` folders. Only packages whose `manifest.json` says scenery; base, model library and navdata packages and any package with more than 500 airports are skipped.
- **How:** the airport idents in each package's `.bgl` files, read with seeks only. Where those give nothing (encrypted Marketplace files), ICAO-shaped words in the package title and folder name.
- **When:** 20 s after start once paired, then at most every 6 hours. `installed-scenery.json` in the settings folder keeps each package's result, so a rescan reads only changed packages.
- **Sent:** `POST /api/connector/scenery` with `{sim, icaos}`, one post per sim found. SkyNexus stores it only for accounts linked to a virtual airline.

X-Plane and macOS: nothing is scanned or sent.

## Start with MSFS (Windows)

MSFS 2020 and 2024 start the add-on programs listed in `exe.xml` (FSUIPC, GSX and Fenix use it too). On every normal start the tray app makes sure that file holds one entry named `SkyNexus Connector` pointing at the running exe with `--launched-by-msfs`, in each MSFS install it finds: `%APPDATA%\Microsoft Flight Simulator[ 2024]\` (Steam) and `%LOCALAPPDATA%\Packages\Microsoft.FlightSimulator_8wekyb3d8bbwe\LocalCache\` or `...\Microsoft.Limitless_8wekyb3d8bbwe\LocalCache\` (Microsoft Store). An existing `exe.xml` is updated; a new one is only created in a folder that holds MSFS's `UserCfg.opt`, so a folder left behind by an uninstalled MSFS stays untouched.

- On by default; the tray's "Start with MSFS" turns it off (the entry is removed) and on. The choice lives in `start-with-msfs` in the app's config folder (`%APPDATA%\nl.skynexus.connector`).
- Only that entry is added, updated (a moved exe) or removed. Everything else in the file stays byte for byte, the previous file is kept as `exe.xml.skynexus-backup` before each change, and a file without `</SimBase.Document>` is left alone.
- Replays, `--offline` and a dev `--base-url` never touch `exe.xml`.
- Started by MSFS, the connector quits 30 s after MSFS has gone (after having been connected at least once; before that it waits however long MSFS takes to start). Started by hand or at login, it keeps running.
- If a connector is already running, the copy MSFS starts exits at once (single instance). The running one then takes over: it quits when MSFS closes, unless "Start at login" started it (`--at-login`), which keeps running.
- Uninstalling removes the entry: the installer's `PREUNINSTALL` hook (`src-tauri/windows/hooks.nsh`) runs the exe with `--remove-msfs-entry`, which does only that and exits.

All of it is in `src-tauri/src/msfs_launch.rs`.

## Logs

Release builds on Windows have no console, so every log line (but of `--gsx-record` and `--gsx-gate-test`, which run next to the tray app) also goes to `connector.log`: `%LOCALAPPDATA%\nl.skynexus.connector\logs` on Windows, `~/Library/Logs/nl.skynexus.connector` on macOS. Past 5 MB it is rotated at start-up (three files kept). "Open logs" in the tray writes `diagnostics.txt` there (version, OS, status, sim and relay state, the start options and which `exe.xml` files hold the entry, the last 300 log lines) and opens the folder; that file is what to attach to a bug report. No credential, ticket, pairing code or frame is ever logged; of GSX only the states and counts of its services, the gates SkyNexus asked it for (with the airport and whether the aircraft was on the ground) with its answers, the gate probes, the gate it has, the status of its SimBrief plan and what it differs in, which service waits for the pilot, de-icing, what its receipts are for with the total, and why it stopped are. `RUST_LOG` still sets the level.

Every ending is in the log: Quit, each other exit and a panic (source line and fixed text only, never a formatted message) write a line. A native crash, a kill or a power loss cannot, so while the tray app runs a file `running.txt` next to the log holds its version and start time; the next start that still finds it logs that the previous run ended without closing. Nothing is uploaded.

## Diagnostics

`--gsx-gate-test <file>` is for a GSX that answers `not_found` to a gate it lists itself. It talks to GSX's Remote API only (no SimConnect, no sign-in, nothing goes to SkyNexus) and works while the tray app runs. Park at a gate with GSX running and its menu closed, then in PowerShell:

```powershell
& "$env:LOCALAPPDATA\SkyNexus Connector\skynexus-connector.exe" --gsx-gate-test "$env:USERPROFILE\Desktop\gsx-gate-test.txt" --watch | Out-Host
```

(with the folder the Connector is installed in). It asks `gate.select` for that one gate by every form of its name, at least 300 ms apart: with the menu as it is, with it open (`menu.open`), and closed again (`menu.close`). That takes under 90 s. `force` is false and nothing is revoked, picked, searched or repositioned and no service is called, so a match is refused (`already_parked`, `already_selected`) and nothing changes. A form another parking could be meant by is skipped, and if GSX answers ok all the same, the test stops at once and says so in capitals. Right before every message it looks whether GSX still says that the aircraft is parked there (state 5, the `parking` key that gate, no service requested or running); if not, it sends nothing more. It only closes the menu it opened, as long as that one still has the title and the entries it had then: GSX redraws its menu now and then (gone and back within 300 ms), but another menu can also take its place without a sign. While the menu is away nothing is sent. Run it parked; leave the GSX menu closed and alone, and do not press Ctrl+C, until it says "watching" (without `--watch`: "done"). A menu that is opened meanwhile ends the test, as a gate may have been picked in it; one that is open at the start, or that GSX does not speak of, does too. If a menu stays open after the test, the file says so.

With `--watch` it then writes what changes in GSX for 30 minutes, or until Ctrl+C: taxi and pick a gate in GSX by hand. That also goes for a run that did not start because the aircraft was not parked.

The file has GSX's capabilities, the airport, the number of its parkings and how it is customised, the gate's names, every try with GSX's answer, and the changes of GSX's small values: flags, small numbers and gate names, of other text only whether a gate name is in it, and of what changes in the airport's gates the names of the fields. GSX's answers to the test are there with their code and gate; their other text the same way. Nothing of the flight, the aircraft, the airline or billing. Every line is in the file at once.

`--flight-record <path>` finds out which variables an aircraft fills, before the Connector relies on them: add-ons often leave the simulator's own autopilot, autobrake or spoiler variables alone and use their own. It has a SimConnect connection of its own, works while the tray app runs, only reads, and sends nothing. The `flight-record` workflow builds a folder with the program and `Start recording.cmd`: unpack it, start that before the flight and leave the window open until MSFS closes. The file has the aircraft's title, about 140 variables (`src-tauri/src/sim/flight_vars.rs`) with each change once per second, and every simulation frame below 300 ft or rolling above 25 kt: position, height, speeds, attitude, G and whether it is on the ground. An add-on variable the aircraft does not have reads 0. The format is described at the top of `flight_vars.rs`.

## Replay files

Either a document, `{"description": "...", "samples": [{"t": <ms from start>, "own": {...}, "traffic"?: [...]}]}`, or JSON Lines of frames as `--print-frames` writes them. The checked-in `fixtures/eddf-departure.json` is synthetic (a made-up runway 25C departure; callsigns `DEMO01` and `TEST11` to `TEST33`), and a test fails if a fixture carries any other callsign. Keep real recordings out of the repo.

## Layout

```
package.json              Tauri CLI only
scripts/                  release config for CI (release-config.mjs) and its tests
ui/index.html             placeholder frontendDist (the app has no window)
.github/workflows/        ci.yml (tests on every PR), release.yml (v* tags)
src-tauri/
  tauri.conf.json         bundle, NSIS per-user install, updater (public key placeholder)
  windows/hooks.nsh       uninstaller hook: removes the exe.xml entry
  fixtures/               synthetic replay
  icons/
  src/
    main.rs, lib.rs       entry, logging, headless mode, Tauri builder, updater loop
    config.rs             flags, base and relay URLs
    api.rs                web app routes and shapes
    pairing.rs            start, open browser, poll, store
    credentials.rs        keychain and memory stores
    ticket.rs             ticket cache and refresh
    relay.rs              WebSocket uplink, auth, renewal, backoff, close codes
    frame.rs              frame schema, validation, size budget
    engine.rs             lifetimes of the sim thread, pairing and relay; tray status lines
    tray.rs               tray menu
    msfs_launch.rs        Start with MSFS: the exe.xml entry, quit when MSFS closes
    run_log.rs            how a run ended: exits, panics, the running.txt marker
    logs.rs               the log file, rotation, diagnostics.txt
    gsx/                  GSX Pro: detection, health, read loop, block, commands
    techlog/              TechLog: presence, snapshots
    sim/
      mod.rs              Sim trait, auto-detect, pacing driver
      rate.rs             own-aircraft rate: 4 Hz taxiing, the air rate otherwise
      replay.rs           replay sim
      xplane.rs           shared dataref handling
      xplane_web.rs       X-Plane web API
      xplane_udp.rs       X-Plane UDP RREF
      msfs_proto.rs       SimConnect constants, layouts, decoding (all platforms, tested)
      msfs.rs             SimConnect FFI (Windows only)
      msfs_probe.rs       is there an MSFS to connect to (Windows only)
```

## Updates and releases

The Tauri updater checks every 6 hours, downloads in the background and installs only while no sim is connected, or on Quit. Checks run only in release builds (debug builds never check). The public key in `tauri.conf.json` is the real one; its private half signs the releases in CI.

Releases come from `.github/workflows/release.yml` on `v*` tags: `scripts/release-config.mjs` writes `src-tauri/tauri.release.conf.json` (updater artifacts on, the real public key from the `TAURI_UPDATER_PUBKEY` variable, `SimConnect.dll` beside the exe on Windows, Authenticode only when configured), and `tauri-action` uploads to a draft release. `npm run test:release` tests that script. The checklist is in [RELEASING.md](RELEASING.md).

## Security

See [SECURITY.md](SECURITY.md) for how to report a vulnerability.

## Licence

[MIT](LICENSE), except `src-tauri/vendor/SimConnect.dll`, which is Microsoft's (MSFS SDK EULA; see `src-tauri/vendor/README.md`).
