# Privacy

What the SkyNexus Connector sends, where, and how to stop it. It sends nothing until you pair it with your SkyNexus account.

## What leaves your computer

| What | To | When |
|---|---|---|
| Your computer's name (for example `DESKTOP-ABC123`), to label the device in your account | SkyNexus (`app.skynexus.nl`) | Once, when you pair |
| The device credential, to get relay tickets | SkyNexus (`app.skynexus.nl`) | About every 15 minutes while it runs |
| Your own aircraft: position, altitude, ground speed, heading, track, vertical speed, on-ground, the fuel and (MSFS) the weight of the aircraft, the time on the simulator's clock, when the simulator last loaded a flight, moved the aircraft or had it crash (MSFS), and the callsign set in the sim | The SkyNexus relay (`charts.skynexus.nl`), which passes it to **your own** SkyNexus map only | About once a second while a flight is loaded and you are signed in |
| Traffic the sim knows within 80 km (AI, or other pilots from a network client): position, altitude, speed, heading and callsign, and (MSFS) its aircraft type, departure and destination where the simulator has them | The same relay, to your own map only | At most every 2 seconds, with your own position |
| Whether GSX Pro is installed, running and read by the Connector, with the Connector's version (MSFS on Windows only) | SkyNexus (`app.skynexus.nl`) | When one of them changes, and once after you sign in or the Connector updates |
| From GSX Pro, while "Read GSX" is on and GSX runs: the airport, your gate and the airport's gate names with the largest wingspan of each, the state of its services, what they wait for you to do, the last message in which GSX asks you for something, why GSX does not take the SimBrief plan (its own words, which can name the aircraft type and the airports), when the aircraft was de-iced and with which fluid, of its (fictitious) receipts and of the bills it is making the kind, the operator, the airport and the total, boarding and cargo counts, when boarding, refuelling and catering were completed, and the result of the last thing SkyNexus asked GSX | The relay, to your own map only | With your own position: when it changes, and at least every 5 seconds |
| When you stand at a gate with GSX Pro read (MSFS on Windows only): GSX's airport, how many gates it lists there and a short fingerprint of their names, the name of the gate you are parked at, the names SkyNexus asked GSX for that same gate by, GSX's answers, and the name and number GSX itself has for that gate. Nothing of you, your flight, the aircraft or the airline. SkyNexus keeps what GSX answered per airport and gate, without your account, to set gates in GSX for every pilot; the report itself stays with your account for 90 days, like other Connector events | SkyNexus (`app.skynexus.nl`) | Once per gate each time the Connector runs, at most 10 times |
| Which airports your MSFS 2020 and 2024 have as installed add-on or official airport scenery: the sim and a list of airport codes (ICAO), nothing else of your packages (MSFS on Windows only) | SkyNexus (`app.skynexus.nl`), to mark those airports on your booking map | Once after start when signed in, at most every 6 hours |
| Around your take-off and landing (MSFS on Windows only): from the start of the roll until 4 minutes after lift-off, and from 8 minutes before the touchdown until the aircraft is slow: the title of the aircraft, position, height, speeds, attitude, g and heading, and the state of its controls and systems (such as gear, flaps, autopilot, brakes and reverse) | SkyNexus (`app.skynexus.nl`), for a debrief of the flight. It is kept with your account for 30 days. The SkyNexus administrator can open these flights as a debrief, to check that it is right on each aircraft, and sees the flight there without your name or account | Once per take-off and once per landing, while SkyNexus asks for it |
| After a flight (MSFS on Windows only): the title of the aircraft, and for each value the Connector tried to read whether it came in, its lowest and highest, and how many seconds after take-off it changed. No position, airport, date or time. SkyNexus keeps it for 30 days without your account, to know which values work on which aircraft | SkyNexus (`app.skynexus.nl`) | Once per flight, while SkyNexus asks for it |
| A request for the latest version (no personal data) | GitHub (`github.com`) | Every 6 hours, in release builds |

As with any connection, SkyNexus and GitHub see your IP address. Requests to SkyNexus carry the app version (`SkyNexusConnector/<version>`) and nothing else about your system.

## What it does not do

- The relay does not store frames: they go to your open map tabs and nowhere else, and never to another account.
- No analytics, no crash reports, no advertising. The only thing it sends to see how well it works is the log after a flight, above, which SkyNexus keeps without your account.
- It does not read anything from your computer except the simulator data above, GSX Pro's local remote control (and whether GSX is installed, and its port), TechLog if you switch on "Read TechLog", MSFS's `UserCfg.opt` (only where your packages are) and the manifests and scenery files (`.bgl`) of your MSFS packages (only for airport codes), and its own settings.
- Of what GSX sends, it passes on only what is listed above. While it runs it also keeps how GSX identifies the airport's gates, the status of GSX's SimBrief plan, the numbers of its receipts (to know one that GSX gives again), what the first line of each bill it is making is about (to know one that goes on), and the lines of GSX's menu pages that can name a gate (only to see that you choose a gate in it); those are not sent anywhere, and the lines are not logged. It asks GSX for two things when your own SkyNexus does: to prepare your gate, and to reload the SimBrief plan. And when you have stood at a gate for 20 seconds with no GSX service running and its menu closed, it asks GSX once for that same gate, which GSX refuses because you are already parked there, so nothing changes in GSX; it stops at once when anything else happens. The gate test (`--gsx-gate-test`), which only runs when you start it, also opens and closes GSX's menu.

## What stays on your computer

- The device credential, in Windows Credential Manager or the macOS Keychain.
- Logs in `%LOCALAPPDATA%\nl.skynexus.connector\logs` (Windows) or `~/Library/Logs/nl.skynexus.connector` (macOS). They hold no credential, ticket, pairing code or position. With GSX they hold the states and the passenger and cargo counts of its services, the gates SkyNexus asked GSX for, with GSX's airport, whether the aircraft was on the ground, and GSX's answers (which name the gate, or the gates it could be), the gate GSX has, the status of its SimBrief plan and whether it differs in aircraft or airports, which service waits for you, for what (GSX's own words) and how long, the messages in which GSX asks you for something (its own words, no others), the gross weight and the fuel of the aircraft when boarding completes and when the push starts, that the aircraft was de-iced and the fluid type, of its receipts and of the bills it is making what they are for and the amount (nothing else of them), whether you chose a gate in GSX yourself, what GSX answered when the Connector asked it for the gate you were parked at, and when and why GSX stopped. They are never uploaded; you share `diagnostics.txt` yourself if you want help.
- The file of the GSX gate test (`--gsx-gate-test`), if you run it, where you want it: gate names, the airport and GSX's answers (their text only where it is a code or a gate) and small values, and the names of the fields of a gate that changed, without anything of you, your flight, the aircraft or the airline. The test sends nothing to SkyNexus.
- The file of a flight recording (`--flight-record`), if you run it, where you want it: the aircraft's title, the position, speeds and attitude of your simulated aircraft near a runway, and the state of its controls and systems. It is not sent to SkyNexus.
- `installed-scenery.json` in its settings folder (Windows): per MSFS package folder, when it last changed and its airport codes, so the next scan reads only changed packages, with when it last ran and a short fingerprint of the credential (never the credential itself).
- Its settings, and on Windows one entry in MSFS's `exe.xml` add-on list ("Start with MSFS").
- `running.txt` next to the logs while it runs: its version and start time, so the next start can log that a run ended without closing. Never uploaded.

## How to stop it

- **Pause:** Quit from the tray. Nothing is sent while it is not running or while no flight is loaded.
- **Stop for good:** Sign out from the tray. That revokes the device on SkyNexus and deletes the credential from this computer. You can also remove the device in your SkyNexus account.
- **Read GSX** in the tray turns reading GSX off; so does the switch in SkyNexus.
- **Start with MSFS** and **Start at login** can be switched off in the tray.
- **Uninstall** removes the app and its `exe.xml` entry.

Questions: open an issue in this repository, or use **Security > Report a vulnerability** for anything sensitive.
