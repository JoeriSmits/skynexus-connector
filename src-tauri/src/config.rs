//! Runtime configuration: the SkyNexus base URL, the relay URL and dev
//! flags, plus the little state kept on disk (the last GSX health posted).

use std::path::{Path, PathBuf};
use std::time::Duration;

use clap::Parser;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

use crate::gsx::detect::GsxCode;
use crate::logs::IDENTIFIER;

/// The file in the app config folder that keeps the last GSX health posted.
pub const GSX_POSTED_FILE: &str = "gsx-health.json";

/// The GSX health SkyNexus last accepted, kept next to the credential it was
/// posted with (by fingerprint, never the credential itself), so a restart
/// without a change posts nothing and a new sign-in posts once.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GsxPosted {
    /// [`credential_fingerprint`] of the credential it was posted with.
    pub credential: String,
    pub code: GsxCode,
    /// The version of the Connector that posted it, so an update posts once.
    #[serde(default)]
    pub version: String,
    pub reading: bool,
}

/// The first 16 hex digits of the credential's SHA-256.
pub fn credential_fingerprint(credential: &str) -> String {
    hex::encode(Sha256::digest(credential.as_bytes()))[..16].to_string()
}

/// None when there is no file or it does not parse.
pub fn load_gsx_posted(file: &Path) -> Option<GsxPosted> {
    serde_json::from_str(&std::fs::read_to_string(file).ok()?).ok()
}

pub fn save_gsx_posted(file: &Path, p: &GsxPosted) -> std::io::Result<()> {
    if let Some(dir) = file.parent() {
        std::fs::create_dir_all(dir)?;
    }
    let tmp = file.with_extension("json.tmp");
    std::fs::write(&tmp, serde_json::to_vec(p)?)?;
    std::fs::rename(tmp, file)
}

/// The folder Tauri's `app_config_dir` names, also for headless runs:
/// `%APPDATA%`, `~/Library/Application Support` or `~/.config`, then the
/// identifier.
pub fn app_config_dir() -> Option<PathBuf> {
    let base = if cfg!(windows) {
        PathBuf::from(std::env::var_os("APPDATA")?)
    } else if cfg!(target_os = "macos") {
        PathBuf::from(std::env::var_os("HOME")?).join("Library/Application Support")
    } else {
        match std::env::var_os("XDG_CONFIG_HOME") {
            Some(x) => PathBuf::from(x),
            None => PathBuf::from(std::env::var_os("HOME")?).join(".config"),
        }
    };
    Some(base.join(IDENTIFIER))
}

/// Production web app. Overridable with `--base-url` for dev.
pub const DEFAULT_BASE_URL: &str = "https://app.skynexus.nl";

/// Ceiling for the air rate (`--hz`). On the ground and slow the connector
/// sends 4 Hz whatever `--hz` says (`sim::rate`), under the relay's 5 frames
/// per second.
pub const MAX_HZ: u32 = 2;

/// The relay that passes frames to the map. Order of
/// precedence: `--relay-url`, a `relay_url` in the ticket answer (not sent
/// today, kept so a Cloudflare relay can take over without a client
/// release), the build-time `SKYNEXUS_CONNECTOR_RELAY_URL`, then this.
pub const DEFAULT_RELAY_URL: &str = "wss://charts.skynexus.nl";
pub const BUILD_RELAY_URL: Option<&str> = option_env!("SKYNEXUS_CONNECTOR_RELAY_URL");

#[derive(Debug, Clone, Parser)]
#[command(
    name = "skynexus-connector",
    version,
    about = "Streams your simulator aircraft to your SkyNexus map"
)]
pub struct Cli {
    /// SkyNexus web app base URL (pairing and tickets).
    #[arg(long, value_name = "URL")]
    pub base_url: Option<String>,

    /// Relay base URL, for example ws://localhost:8787 (the /v1/connector/ws path is added).
    /// Default: wss://charts.skynexus.nl.
    #[arg(long, value_name = "URL")]
    pub relay_url: Option<String>,

    /// Play a recorded flight instead of looking for a simulator.
    #[arg(long, value_name = "FILE")]
    pub replay: Option<PathBuf>,

    /// Play the replay once instead of looping it.
    #[arg(long)]
    pub replay_once: bool,

    /// Replay speed multiplier.
    #[arg(long, default_value_t = 1.0)]
    pub replay_speed: f64,

    /// Record GSX Pro's local Remote API to FILE (JSONL) until Ctrl+C. Runs
    /// without tray, pairing or relay.
    #[arg(long, value_name = "FILE")]
    pub gsx_record: Option<PathBuf>,

    /// Find out by which form of its name GSX knows the gate the aircraft is
    /// parked at, and write it to FILE. Run it parked at the gate. Runs
    /// without tray, pairing or relay.
    #[arg(long, value_name = "FILE")]
    pub gsx_gate_test: Option<PathBuf>,

    /// After --gsx-gate-test: write what changes in GSX's state for 30
    /// minutes more, or until Ctrl+C. Leave the GSX menu closed and alone,
    /// and do not press Ctrl+C, until it says "watching".
    #[arg(long, requires = "gsx_gate_test")]
    pub watch: bool,

    /// Record what MSFS says around take-offs and landings to PATH (a file, or
    /// a folder for a name of its own) until Ctrl+C or MSFS closes. Runs
    /// without tray, pairing or relay (Windows).
    #[arg(long, value_name = "PATH")]
    pub flight_record: Option<PathBuf>,

    /// Run without the tray: log status to the terminal and pair on the command line.
    #[arg(long)]
    pub headless: bool,

    /// Never contact SkyNexus or the relay; only read the sim (implies --print-frames).
    #[arg(long)]
    pub offline: bool,

    /// Print every frame as JSON on stdout.
    #[arg(long)]
    pub print_frames: bool,

    /// Keep the connector credential in memory only (nothing in the OS keychain).
    #[arg(long)]
    pub ephemeral: bool,

    /// Do not open the browser during pairing; print the link instead.
    #[arg(long)]
    pub no_browser: bool,

    /// Own-aircraft frame rate in the air, in Hz (1 or 2). On the ground below
    /// 40 kt it is always 4 Hz (the relay allows 5 frames per second).
    #[arg(long, default_value_t = 1)]
    pub hz: u32,

    /// Set by MSFS's exe.xml entry: quit again once MSFS has closed.
    #[arg(long)]
    pub launched_by_msfs: bool,

    /// Set by "Start at login": this copy keeps running when MSFS closes.
    #[arg(long, hide = true)]
    pub at_login: bool,

    /// Remove the "Start with MSFS" entry from every MSFS exe.xml and exit
    /// (the uninstaller runs this).
    #[arg(long, hide = true)]
    pub remove_msfs_entry: bool,
}

#[derive(Debug, Clone)]
pub struct Config {
    pub base_url: String,
    pub relay_url_override: Option<String>,
    pub replay: Option<PathBuf>,
    pub replay_loop: bool,
    pub replay_speed: f64,
    pub headless: bool,
    /// Capture mode: record the GSX Remote API to this file.
    pub gsx_record: Option<PathBuf>,
    /// The gate test: where it writes, and whether it watches after it.
    pub gsx_gate_test: Option<(PathBuf, bool)>,
    /// Write a flight recording to this file or folder.
    pub flight_record: Option<PathBuf>,
    pub offline: bool,
    pub print_frames: bool,
    pub ephemeral: bool,
    pub open_browser: bool,
    /// The air rate; taxiing and docking always go at 4 Hz.
    pub hz: u32,
    /// Started by MSFS (exe.xml): quit once MSFS has closed.
    pub launched_by_msfs: bool,
    /// Started by "Start at login": never hands itself to MSFS's lifetime.
    pub at_login: bool,
    /// Only remove the exe.xml entry, then exit.
    pub remove_msfs_entry: bool,
    /// Plain http/ws only to this computer (release builds). Debug builds
    /// allow it anywhere, for a dev server on the LAN.
    pub strict_transport: bool,
}

impl Default for Config {
    fn default() -> Self {
        Config::from_cli(Cli::parse_from(["skynexus-connector"]))
    }
}

impl Config {
    pub fn from_cli(cli: Cli) -> Self {
        let strict = !cfg!(debug_assertions);
        let mut base_url = normalise_base(cli.base_url.as_deref().unwrap_or(DEFAULT_BASE_URL));
        if !transport_allowed(&base_url, strict) {
            eprintln!(
                "refusing --base-url {base_url}: use https (plain http only to localhost); using {DEFAULT_BASE_URL}"
            );
            base_url = DEFAULT_BASE_URL.to_string();
        }
        Config {
            base_url,
            strict_transport: strict,
            relay_url_override: cli.relay_url.map(|u| u.trim_end_matches('/').to_string()),
            replay: cli.replay,
            replay_loop: !cli.replay_once,
            replay_speed: if cli.replay_speed.is_finite() && cli.replay_speed > 0.0 {
                cli.replay_speed
            } else {
                1.0
            },
            headless: cli.headless,
            gsx_record: cli.gsx_record,
            gsx_gate_test: cli.gsx_gate_test.map(|f| (f, cli.watch)),
            flight_record: cli.flight_record,
            offline: cli.offline,
            print_frames: cli.print_frames || cli.offline,
            ephemeral: cli.ephemeral,
            open_browser: !cli.no_browser,
            hz: cli.hz.clamp(1, MAX_HZ),
            launched_by_msfs: cli.launched_by_msfs,
            at_login: cli.at_login,
            remove_msfs_entry: cli.remove_msfs_entry,
        }
    }

    /// A normal run against production: the only kind that may write the
    /// MSFS exe.xml entry (never a replay, an offline run or a dev web app).
    pub fn is_production_run(&self) -> bool {
        self.replay.is_none() && !self.offline && self.base_url == DEFAULT_BASE_URL
    }

    /// Parses the process arguments. Unknown arguments (an OS launcher can add
    /// some) fall back to the defaults instead of refusing to start.
    pub fn from_env_args() -> Self {
        match Cli::try_parse() {
            Ok(cli) => Config::from_cli(cli),
            Err(e)
                if matches!(
                    e.kind(),
                    clap::error::ErrorKind::DisplayHelp | clap::error::ErrorKind::DisplayVersion
                ) =>
            {
                e.exit()
            }
            Err(e) => {
                eprintln!("ignoring arguments: {e}");
                Config::default()
            }
        }
    }

    /// The air interval. The ground interval (250 ms) follows from it in
    /// `sim::rate`.
    pub fn frame_interval(&self) -> Duration {
        Duration::from_millis(1000 / u64::from(self.hz.max(1)))
    }

    /// The relay base URL: the flag, then the ticket answer, then the build, then the default.
    /// A candidate that fails the transport rules is skipped with a warning;
    /// a ticket's `relay_url` must be `wss://`.
    pub fn relay_base(&self, from_ticket: Option<&str>) -> String {
        let strict = self.strict_transport;
        let candidates: [RelayCandidate; 4] = [
            (self.relay_url_override.as_deref(), "--relay-url", transport_allowed),
            (from_ticket, "the ticket's relay_url", |u, _| ticket_relay_allowed(u)),
            (BUILD_RELAY_URL, "the build's relay URL", transport_allowed),
            (Some(DEFAULT_RELAY_URL), "the default relay URL", transport_allowed),
        ];
        candidates
            .into_iter()
            .filter_map(|(u, what, ok)| Some((u?.trim().trim_end_matches('/'), what, ok)))
            .filter(|(u, _, _)| !u.is_empty())
            .find(|(u, what, ok)| {
                let allowed = ok(u, strict);
                if !allowed {
                    log::warn!("ignoring {what} {u}: it must use TLS");
                }
                allowed
            })
            .map(|(u, _, _)| u.to_string())
            .unwrap_or_else(|| DEFAULT_RELAY_URL.to_string())
    }

    /// The keychain account name, so a dev base URL never overwrites the
    /// production credential.
    pub fn keychain_account(&self) -> String {
        url::Url::parse(&self.base_url)
            .ok()
            .and_then(|u| {
                u.host_str().map(|h| match u.port() {
                    Some(p) => format!("{h}:{p}"),
                    None => h.to_string(),
                })
            })
            .unwrap_or_else(|| self.base_url.clone())
    }
}

/// A relay URL source: the URL, what to call it in a warning, its rule.
type RelayCandidate<'a> = (Option<&'a str>, &'static str, fn(&str, bool) -> bool);

fn is_local_host(host: &url::Host<&str>) -> bool {
    match host {
        url::Host::Domain(d) => d.eq_ignore_ascii_case("localhost"),
        url::Host::Ipv4(ip) => ip.is_loopback(),
        url::Host::Ipv6(ip) => ip.is_loopback(),
    }
}

/// Whether credentials, tickets or positions may travel to `url`: https and
/// wss always; http and ws only to localhost when `strict` (release builds),
/// anywhere otherwise. Every other scheme is refused.
pub fn transport_allowed(url: &str, strict: bool) -> bool {
    let Ok(u) = url::Url::parse(url) else {
        return false;
    };
    match u.scheme() {
        "https" | "wss" => u.host().is_some(),
        "http" | "ws" => u.host().is_some_and(|h| !strict || is_local_host(&h)),
        _ => false,
    }
}

/// A relay URL handed out in a ticket answer: `wss://` only, in every build.
pub fn ticket_relay_allowed(url: &str) -> bool {
    url::Url::parse(url).is_ok_and(|u| u.scheme() == "wss" && u.host().is_some())
}

fn normalise_base(raw: &str) -> String {
    raw.trim().trim_end_matches('/').to_string()
}

/// `{relay}/v1/connector/ws`. Accepts http(s) and ws(s) bases. The ticket
/// goes in the first message, never in the URL.
pub fn relay_socket_url(relay_base: &str) -> Result<url::Url, url::ParseError> {
    let base = relay_base.trim_end_matches('/');
    let base = if let Some(rest) = base.strip_prefix("https://") {
        format!("wss://{rest}")
    } else if let Some(rest) = base.strip_prefix("http://") {
        format!("ws://{rest}")
    } else {
        base.to_string()
    };
    let path = if base.ends_with("/v1/connector/ws") {
        base
    } else {
        format!("{base}/v1/connector/ws")
    };
    url::Url::parse(&path)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn cfg(args: &[&str]) -> Config {
        let mut all = vec!["skynexus-connector"];
        all.extend_from_slice(args);
        Config::from_cli(Cli::parse_from(all))
    }

    #[test]
    fn the_gate_test_takes_a_file_and_watch_only_comes_with_it() {
        let of = |args: &[&str]| Cli::try_parse_from([&["x"], args].concat()).map(Config::from_cli);
        let got = of(&["--gsx-gate-test", "a b.txt", "--watch"]).unwrap().gsx_gate_test;
        assert_eq!(got, Some(("a b.txt".into(), true)));
        let got = of(&["--gsx-gate-test", "x"]).unwrap().gsx_gate_test;
        assert_eq!(got, Some(("x".into(), false)));
        assert_eq!(of(&[]).unwrap().gsx_gate_test, None);
        assert!(of(&["--watch"]).is_err());
    }

    #[test]
    fn defaults() {
        let c = cfg(&[]);
        assert_eq!(c.base_url, DEFAULT_BASE_URL);
        assert_eq!(c.keychain_account(), "app.skynexus.nl");
        assert_eq!(c.frame_interval(), Duration::from_secs(1));
        assert!(c.replay_loop && c.open_browser && !c.offline);
        assert!(c.is_production_run() && !c.launched_by_msfs);
        assert!(cfg(&["--launched-by-msfs"]).launched_by_msfs);
        assert!(cfg(&["--at-login"]).at_login && !c.at_login);
        assert!(cfg(&["--remove-msfs-entry"]).remove_msfs_entry && !c.remove_msfs_entry);
        assert!(!cfg(&["--offline"]).is_production_run());
        assert!(!cfg(&["--base-url", "http://localhost:3000"]).is_production_run());
    }

    #[test]
    fn dev_overrides() {
        let c = cfg(&[
            "--base-url",
            "http://localhost:3000/",
            "--relay-url",
            "ws://localhost:8787/",
            "--hz",
            "9",
            "--offline",
        ]);
        assert_eq!(c.base_url, "http://localhost:3000");
        assert_eq!(c.keychain_account(), "localhost:3000");
        assert_eq!(c.relay_base(Some("wss://other")), "ws://localhost:8787");
        assert_eq!(c.hz, 2, "--hz is clamped to the air ceiling");
        assert_eq!(c.frame_interval(), Duration::from_millis(500));
        assert_eq!(cfg(&["--hz", "0"]).hz, 1);
        assert_eq!(
            cfg(&["--hz", "4"]).hz,
            2,
            "4 Hz is the ground rate, never asked in the air"
        );
        assert!(c.print_frames);
    }

    #[test]
    fn relay_precedence_without_flag() {
        let c = cfg(&[]);
        assert_eq!(c.relay_base(Some("wss://relay.example/")), "wss://relay.example");
        if BUILD_RELAY_URL.is_none() {
            assert_eq!(c.relay_base(None), DEFAULT_RELAY_URL);
        }
    }

    #[test]
    fn transport_rules() {
        for ok in [
            "https://app.skynexus.nl",
            "wss://charts.skynexus.nl",
            "http://localhost:3000",
            "ws://127.0.0.1:8787",
            "http://[::1]:3000",
        ] {
            assert!(transport_allowed(ok, true), "{ok}");
        }
        for bad in [
            "http://192.168.1.5:3000",
            "ws://relay.example",
            "ftp://x",
            "not a url",
            "file:///etc",
        ] {
            assert!(!transport_allowed(bad, true), "{bad}");
        }
        assert!(
            transport_allowed("http://192.168.1.5:3000", false),
            "debug builds allow LAN dev"
        );
        assert!(!transport_allowed("ftp://x", false));

        assert!(ticket_relay_allowed("wss://relay.example"));
        for bad in ["ws://localhost:8787", "https://relay.example", "wss://"] {
            assert!(!ticket_relay_allowed(bad), "{bad}");
        }
    }

    #[test]
    fn strict_config_skips_plain_relays() {
        let mut c = cfg(&["--relay-url", "ws://10.0.0.2:8787"]);
        c.strict_transport = true;
        assert_eq!(c.relay_base(None), relay_or_default(), "a plain LAN relay is refused");
        let c = cfg(&[]);
        assert_eq!(
            c.relay_base(Some("ws://evil.example")),
            relay_or_default(),
            "tickets must say wss"
        );
        assert_eq!(c.relay_base(Some("wss://cf.example/")), "wss://cf.example");
        let mut c = cfg(&["--relay-url", "ws://localhost:8787"]);
        c.strict_transport = true;
        assert_eq!(c.relay_base(None), "ws://localhost:8787", "localhost dev still works");
    }

    fn relay_or_default() -> String {
        BUILD_RELAY_URL.unwrap_or(DEFAULT_RELAY_URL).to_string()
    }

    fn temp_file(name: &str) -> PathBuf {
        let d = std::env::temp_dir().join(format!("snx-config-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&d);
        d.join(GSX_POSTED_FILE)
    }

    #[test]
    fn gsx_posted_round_trips_and_a_bad_file_is_none() {
        use crate::gsx::detect::GsxCode;
        let f = temp_file("posted");
        assert_eq!(load_gsx_posted(&f), None, "no file yet");
        let p = GsxPosted {
            credential: credential_fingerprint("snc_1"),
            code: GsxCode::Ok,
            version: "0.1.9".into(),
            reading: true,
        };
        save_gsx_posted(&f, &p).unwrap();
        assert_eq!(load_gsx_posted(&f), Some(p));
        std::fs::write(&f, "not json").unwrap();
        assert_eq!(load_gsx_posted(&f), None);
        let raw = std::fs::read_to_string(&f).unwrap();
        assert!(!raw.contains("snc_1"));
    }

    #[test]
    fn the_fingerprint_never_holds_the_credential() {
        let a = credential_fingerprint("snc_secret");
        assert_eq!(a.len(), 16);
        assert!(!a.contains("secret"));
        assert_ne!(a, credential_fingerprint("snc_other"));
    }

    #[test]
    fn socket_url_shapes() {
        let u = relay_socket_url("https://relay.example").unwrap();
        assert_eq!(u.as_str(), "wss://relay.example/v1/connector/ws");
        let u = relay_socket_url("ws://localhost:8787/v1/connector/ws").unwrap();
        assert_eq!(u.as_str(), "ws://localhost:8787/v1/connector/ws");
        assert_eq!(
            relay_socket_url(DEFAULT_RELAY_URL).unwrap().as_str(),
            "wss://charts.skynexus.nl/v1/connector/ws"
        );
    }
}
