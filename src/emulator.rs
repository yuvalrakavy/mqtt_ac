//! CoolMaster protocol emulator core, shared by both the integration test harness
//! (`tests/support/coolmaster.rs`) and the standalone `coolmaster-emulator` binary.
//!
//! Speaks CoolMasterNet's ASCII protocol on `127.0.0.1`: the `>` prompt, then one reply per
//! `\r`-terminated command. `ls2` lists every unit (`ls2 <unit>` one); `on`/`off`, the mode
//! commands, `temp`, `fspeed` and `filt` change a unit, so a listing after them shows the change.
//! A `temp` outside 10–35 °C (50–95 °F) is refused (`ERROR: 4`); an unknown unit is `ERROR: 3`;
//! an unknown command is `ERROR: 1`.
//!
//! While down (`set_up(false)`) it accepts each connection and closes it at once before the
//! prompt, and cuts live connections. It enforces a connection cap (`CONNECTION_CAP` by default
//! in tests) so a runaway reconnect loop cannot exhaust ephemeral ports. Multiple clients are
//! served concurrently against the shared unit state.

use std::collections::{BTreeMap, BTreeSet};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use serde::Deserialize;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinHandle;

/// The connections the stand-in serves at most, by default (used by the test harness).
pub const CONNECTION_CAP: usize = 50;

/// Default connection cap for the standalone `coolmaster-emulator` binary.
pub const BINARY_CONNECTION_CAP: usize = 1000;

/// Default ambient temperature (°C) that off units drift towards.
pub const DEFAULT_AMBIENT_C: f64 = 26.0;

/// Default step interval (milliseconds) between room-temperature ticks.
pub const DEFAULT_STEP_INTERVAL_MS: u64 = 4_000;

/// Default temperature step (°C) per tick.
pub const DEFAULT_STEP_C: f64 = 0.1;

/// Minimum/maximum bounded room temperatures (°C).
pub const MIN_ROOM_C: f64 = 5.0;
pub const MAX_ROOM_C: f64 = 45.0;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    // WAIT: emulator-state
    mutex.lock().unwrap()
}

/// One indoor unit, as the emulator keeps it: the words `ls2` shows.
#[derive(Debug, Clone, PartialEq)]
pub struct Unit {
    pub power: bool,
    pub setpoint: f64,
    pub room: f64,
    /// `VLow`, `Low`, `Med`, `High`, `Top` or `Auto`.
    pub fan: &'static str,
    /// `Cool`, `Heat`, `Dry`, `Fan` or `Auto`.
    pub mode: &'static str,
    /// The failure code as the CoolMaster prints it (`A3`, `12`); `None` lists `OK`.
    pub failure: Option<String>,
    pub filter: bool,
    pub demand: bool,
    /// The unit's temperatures, `setpoint` and `room`, and what `temp` sets, are in °F.
    pub fahrenheit: bool,
}

impl Unit {
    /// Format this unit's `ls2` listing line.
    pub fn line(&self, unit: &str) -> String {
        let scale = if self.fahrenheit { "F" } else { "C" };
        format!(
            "{unit} {} {:.1}{scale} {:.1}{scale} {} {} {} {} {}",
            if self.power { "ON" } else { "OFF" },
            self.setpoint,
            self.room,
            self.fan,
            self.mode,
            self.failure.as_deref().unwrap_or("OK"),
            if self.filter { "#" } else { "-" },
            if self.demand { "1" } else { "0" },
        )
    }

    /// Move `room` one step towards `setpoint` when powered on, or towards `ambient_c` when off.
    /// Keeps the temperature slow, rounded to 0.1°, and bounded within [`MIN_ROOM_C`, `MAX_ROOM_C`]
    /// (or the °F equivalent).
    pub fn step_temperature(&mut self, ambient_c: f64, step_c: f64) {
        if !step_c.is_finite() || step_c <= 0.0 || !ambient_c.is_finite() {
            return;
        }
        let (min_room, max_room, ambient, step) = if self.fahrenheit {
            (MIN_ROOM_C * 9.0 / 5.0 + 32.0, MAX_ROOM_C * 9.0 / 5.0 + 32.0, ambient_c * 9.0 / 5.0 + 32.0, step_c * 9.0 / 5.0)
        } else {
            (MIN_ROOM_C, MAX_ROOM_C, ambient_c, step_c)
        };
        let active = self.power && self.failure.is_none();
        let target = if active { self.setpoint } else { ambient }.clamp(min_room, max_room);
        let diff = target - self.room;
        let delta = diff.clamp(-step, step);
        let next = (self.room + delta).clamp(min_room, max_room);
        self.room = (next * 10.0).round() / 10.0;
        self.demand = active && (target - self.room).abs() >= 0.05;
    }
}

/// Normalize a fan speed word from TOML into CoolMaster's `ls2` vocabulary.
pub fn parse_fan(word: &str) -> Result<&'static str, String> {
    match word {
        "VLow" => Ok("VLow"),
        "Low" => Ok("Low"),
        "Med" | "Medium" => Ok("Med"),
        "High" => Ok("High"),
        "Top" => Ok("Top"),
        "Auto" => Ok("Auto"),
        other => Err(format!("unknown fan speed `{other}` (expected VLow, Low, Med/Medium, High, Top, Auto)")),
    }
}

/// Normalize an operation mode word from TOML into CoolMaster's `ls2` vocabulary.
pub fn parse_mode(word: &str) -> Result<&'static str, String> {
    match word {
        "Cool" => Ok("Cool"),
        "Heat" => Ok("Heat"),
        "Dry" => Ok("Dry"),
        "Fan" => Ok("Fan"),
        "Auto" => Ok("Auto"),
        other => Err(format!("unknown mode `{other}` (expected Cool, Heat, Dry, Fan, Auto)")),
    }
}

/// Parsed units file configuration.
#[derive(Debug, Clone, PartialEq)]
pub struct UnitsConfig {
    pub ambient_c: f64,
    pub step_interval_ms: u64,
    pub step_c: f64,
    pub units: BTreeMap<String, Unit>,
}

fn default_ambient() -> f64 {
    DEFAULT_AMBIENT_C
}

fn default_step_interval_secs() -> f64 {
    DEFAULT_STEP_INTERVAL_MS as f64 / 1000.0
}

fn default_step_celsius() -> f64 {
    DEFAULT_STEP_C
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawUnitsFile {
    #[serde(default = "default_ambient")]
    ambient: f64,
    #[serde(default = "default_step_interval_secs")]
    step_interval_secs: f64,
    #[serde(default = "default_step_celsius")]
    step_celsius: f64,
    #[serde(default)]
    units: Vec<RawUnit>,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct RawUnit {
    name: String,
    #[serde(alias = "power")]
    on: bool,
    setpoint: f64,
    room: Option<f64>,
    mode: String,
    fan: String,
    #[serde(default)]
    filter: bool,
    #[serde(default)]
    failure: Option<String>,
    #[serde(default)]
    fahrenheit: bool,
}

/// Load a TOML units file into [`UnitsConfig`].
pub fn parse_units_toml(text: &str) -> Result<UnitsConfig, String> {
    let raw: RawUnitsFile = toml::from_str(text).map_err(|e| format!("invalid units TOML: {e}"))?;
    if !raw.ambient.is_finite() || !(MIN_ROOM_C..=MAX_ROOM_C).contains(&raw.ambient) {
        return Err(format!("`ambient` must be between {MIN_ROOM_C} and {MAX_ROOM_C} °C, got {}", raw.ambient));
    }
    if !raw.step_interval_secs.is_finite() || raw.step_interval_secs <= 0.0 {
        return Err(format!("`step_interval_secs` must be positive, got {}", raw.step_interval_secs));
    }
    let step_interval_ms = (raw.step_interval_secs * 1000.0).round() as u64;
    if step_interval_ms < 10 {
        return Err(format!("`step_interval_secs` is too small ({} ms < 10 ms)", step_interval_ms));
    }
    if !raw.step_celsius.is_finite() || raw.step_celsius <= 0.0 || raw.step_celsius > 10.0 {
        return Err(format!("`step_celsius` must be in (0, 10], got {}", raw.step_celsius));
    }
    let mut units = BTreeMap::new();
    for entry in raw.units {
        if !crate::protocol::valid_unit(&entry.name) {
            return Err(format!("`{}` is not a valid CoolMaster unit address", entry.name));
        }
        if units.contains_key(&entry.name) {
            return Err(format!("duplicate unit `{}`", entry.name));
        }
        let mode = parse_mode(&entry.mode)?;
        let fan = parse_fan(&entry.fan)?;
        let (sp_min, sp_max, room_min, room_max, default_room) = if entry.fahrenheit {
            (50.0, 95.0, MIN_ROOM_C * 9.0 / 5.0 + 32.0, MAX_ROOM_C * 9.0 / 5.0 + 32.0, raw.ambient * 9.0 / 5.0 + 32.0)
        } else {
            (10.0, 35.0, MIN_ROOM_C, MAX_ROOM_C, raw.ambient)
        };
        if !entry.setpoint.is_finite() || !(sp_min..=sp_max).contains(&entry.setpoint) {
            return Err(format!("unit `{}` setpoint {} outside {sp_min}..={sp_max}", entry.name, entry.setpoint));
        }
        let room = entry.room.unwrap_or(default_room);
        if !room.is_finite() || !(room_min..=room_max).contains(&room) {
            return Err(format!("unit `{}` room temperature {room} outside {room_min:.1}..={room_max:.1}", entry.name));
        }
        let failure = match entry.failure {
            None => None,
            Some(ref s) if s.is_empty() || s == "OK" => None,
            Some(s) if s.split_whitespace().count() != 1 => {
                return Err(format!("unit `{}` failure code `{s}` must not contain whitespace", entry.name));
            }
            Some(s) => Some(s),
        };
        let demand = entry.on && failure.is_none() && (entry.setpoint - room).abs() >= 0.05;
        units.insert(
            entry.name,
            Unit {
                power: entry.on,
                setpoint: (entry.setpoint * 10.0).round() / 10.0,
                room: (room * 10.0).round() / 10.0,
                fan,
                mode,
                failure,
                filter: entry.filter,
                demand,
                fahrenheit: entry.fahrenheit,
            },
        );
    }
    Ok(UnitsConfig { ambient_c: raw.ambient, step_interval_ms, step_c: raw.step_celsius, units })
}

/// Runtime control state read from an optional TOML control file.
#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ControlConfig {
    #[serde(default)]
    pub down: bool,
    #[serde(default)]
    pub refuse: Vec<String>,
    #[serde(default)]
    pub faults: BTreeMap<String, String>,
    #[serde(default)]
    pub omit: Vec<String>,
}

/// Parse a TOML control file.
pub fn parse_control_toml(text: &str) -> Result<ControlConfig, String> {
    let cfg: ControlConfig = toml::from_str(text).map_err(|e| format!("invalid control TOML: {e}"))?;
    for (unit, code) in &cfg.faults {
        if !code.is_empty() && code.split_whitespace().count() != 1 {
            return Err(format!("fault code `{code}` for `{unit}` must not contain whitespace"));
        }
    }
    Ok(cfg)
}

/// Validate that a listen address is strictly on `127.0.0.1` (owner hard rule: never bind LAN).
pub fn parse_loopback_listen(text: &str) -> Result<SocketAddr, String> {
    let addr: SocketAddr = text.parse().map_err(|e| format!("`{text}` is not a valid socket address: {e}"))?;
    if addr.ip() != IpAddr::V4(Ipv4Addr::LOCALHOST) {
        return Err(format!("listen address `{text}` must be on 127.0.0.1 only"));
    }
    Ok(addr)
}

/// The units a stand-in starts with: `L1.001` off, cooling; `L1.002` on, heating, its filter due.
pub fn units() -> BTreeMap<String, Unit> {
    BTreeMap::from([
        (
            "L1.001".to_owned(),
            Unit {
                power: false,
                setpoint: 22.0,
                room: 25.0,
                fan: "High",
                mode: "Cool",
                failure: None,
                filter: false,
                demand: false,
                fahrenheit: false,
            },
        ),
        (
            "L1.002".to_owned(),
            Unit {
                power: true,
                setpoint: 24.0,
                room: 21.5,
                fan: "Low",
                mode: "Heat",
                failure: None,
                filter: true,
                demand: true,
                fahrenheit: false,
            },
        ),
    ])
}

/// How the stand-in answers a command, in place of its own answer.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Answer {
    /// `OK`, after a body that is not text: nothing the bridge can use, and not a refusal either.
    Unusable,
    /// An error status: the CoolMaster refused the command.
    Rejected,
    /// No answer: the connection is closed.
    Close,
    /// The usual answer, once the test lets it go (`open_gate`).
    Gated,
    /// A reply that never ends: 100 KiB with no prompt, then nothing, the connection held open.
    Flood,
}

struct Rule {
    prefix: String,
    answer: Answer,
    remaining: Option<usize>,
}

struct Shared {
    up: AtomicBool,
    units: Mutex<BTreeMap<String, Unit>>,
    /// Units whose listing line is this, verbatim, in place of their state.
    lines: Mutex<BTreeMap<String, String>>,
    /// Units whose line in the next full listing only is this, verbatim.
    once: Mutex<BTreeMap<String, String>>,
    /// Units hidden from `ls2` by the runtime control file.
    omitted: Mutex<BTreeSet<String>>,
    /// Commands answered otherwise, by the prefix they start with; the first match wins. A rule
    /// with a count answers that many commands, and is then gone.
    answers: Mutex<Vec<Rule>>,
    /// Command prefixes refused by the runtime control file (`ERROR: 1`).
    control_refuse: Mutex<Vec<String>>,
    /// Units whose `failure` was injected by the runtime control file, with their original fault.
    control_faults: Mutex<BTreeMap<String, Option<String>>>,
    gate: tokio::sync::Semaphore,
    /// Connections served: taken while up, under the cap.
    served: AtomicUsize,
    /// Every connection accepted, served or closed at once.
    accepted: AtomicUsize,
    cap: AtomicUsize,
    commands: Mutex<Vec<String>>,
    connections: Mutex<Vec<JoinHandle<()>>>,
}

/// A running CoolMaster TCP emulator on `127.0.0.1`.
pub struct FakeCoolmaster {
    pub address: String,
    shared: Arc<Shared>,
    task: JoinHandle<()>,
}

impl Drop for FakeCoolmaster {
    fn drop(&mut self) {
        self.task.abort();
        self.cut();
    }
}

impl FakeCoolmaster {
    /// Start an emulator on `127.0.0.1:0` with the default test units (`L1.001`, `L1.002`).
    pub async fn start() -> FakeCoolmaster {
        let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, 0));
        FakeCoolmaster::start_on(addr, units(), CONNECTION_CAP).await.expect("bind the fake CoolMaster")
    }

    /// Start an emulator on a specific `127.0.0.1:<port>` address with custom units and cap.
    pub async fn start_on(listen: SocketAddr, initial_units: BTreeMap<String, Unit>, cap: usize) -> std::io::Result<FakeCoolmaster> {
        if listen.ip() != IpAddr::V4(Ipv4Addr::LOCALHOST) {
            return Err(std::io::Error::new(
                std::io::ErrorKind::InvalidInput,
                format!("CoolMaster emulator listens on 127.0.0.1 only, got {listen}"),
            ));
        }
        // WAIT: emulator-io
        let listener = TcpListener::bind(listen).await?;
        let address = listener.local_addr()?.to_string();
        let shared = Arc::new(Shared {
            up: AtomicBool::new(true),
            units: Mutex::new(initial_units),
            lines: Mutex::new(BTreeMap::new()),
            once: Mutex::new(BTreeMap::new()),
            omitted: Mutex::new(BTreeSet::new()),
            answers: Mutex::new(Vec::new()),
            control_refuse: Mutex::new(Vec::new()),
            control_faults: Mutex::new(BTreeMap::new()),
            gate: tokio::sync::Semaphore::new(0),
            served: AtomicUsize::new(0),
            accepted: AtomicUsize::new(0),
            cap: AtomicUsize::new(cap),
            commands: Mutex::new(Vec::new()),
            connections: Mutex::new(Vec::new()),
        });
        let serving = shared.clone();
        let task = tokio::spawn(async move {
            loop {
                // WAIT: emulator-io
                let Ok((stream, _)) = listener.accept().await else {
                    return;
                };
                // Every connection counts, refused or not; past the cap the listener is dropped, so
                // the operating system refuses the rest and no accept-and-close churn goes on.
                if serving.accepted.fetch_add(1, Ordering::SeqCst) + 1 > serving.cap.load(Ordering::SeqCst) {
                    return;
                }
                if !serving.up.load(Ordering::SeqCst) {
                    drop(stream);
                    continue;
                }
                serving.served.fetch_add(1, Ordering::SeqCst);
                let connection = tokio::spawn(serve(stream, serving.clone()));
                let mut conns = lock(&serving.connections);
                conns.retain(|h| !h.is_finished());
                conns.push(connection);
            }
        });
        Ok(FakeCoolmaster { address, shared, task })
    }

    /// Bring the CoolMaster up, or take it down: its connections are cut and new ones closed.
    pub fn set_up(&self, up: bool) {
        self.shared.up.store(up, Ordering::SeqCst);
        if !up {
            self.cut();
        }
    }

    /// Step every unit's room temperature once towards its setpoint (when on) or `ambient_c` (when off).
    pub fn step_temperatures(&self, ambient_c: f64, step_c: f64) {
        for unit in lock(&self.shared.units).values_mut() {
            unit.step_temperature(ambient_c, step_c);
        }
    }

    /// Apply a runtime [`ControlConfig`] snapshot (down, refuse prefixes, unit faults, omitted units).
    pub fn apply_control(&self, control: &ControlConfig) {
        let want_up = !control.down;
        if self.shared.up.load(Ordering::SeqCst) != want_up {
            self.set_up(want_up);
        }
        *lock(&self.shared.control_refuse) = control.refuse.clone();
        *lock(&self.shared.omitted) = control.omit.iter().cloned().collect();

        let mut units = lock(&self.shared.units);
        let mut injected = lock(&self.shared.control_faults);
        let cleared: Vec<String> = injected.keys().filter(|name| !control.faults.contains_key(*name)).cloned().collect();
        for name in cleared {
            if let Some(original) = injected.remove(&name) {
                if let Some(unit) = units.get_mut(&name) {
                    unit.failure = original;
                }
            }
        }
        for (name, code) in &control.faults {
            if let Some(unit) = units.get_mut(name) {
                injected.entry(name.clone()).or_insert_with(|| unit.failure.clone());
                unit.failure = if code.is_empty() || code == "OK" { None } else { Some(code.clone()) };
            }
        }
    }

    /// Take a unit off the CoolMaster's list (unbound at the controller); its state, to put back.
    pub fn remove_unit(&self, unit: &str) -> Option<Unit> {
        lock(&self.shared.units).remove(unit)
    }

    /// Put a unit on the CoolMaster's list.
    pub fn add_unit(&self, unit: &str, state: Unit) {
        lock(&self.shared.units).insert(unit.to_owned(), state);
    }

    /// Every command the CoolMaster has received, in order.
    pub fn commands(&self) -> Vec<String> {
        lock(&self.shared.commands).clone()
    }

    /// The commands received since the first `skip`.
    pub fn commands_since(&self, skip: usize) -> Vec<String> {
        self.commands().into_iter().skip(skip).collect()
    }

    /// A unit as the CoolMaster has it now.
    pub fn unit(&self, unit: &str) -> Option<Unit> {
        lock(&self.shared.units).get(unit).cloned()
    }

    /// Change a unit at the CoolMaster, as a person at the wall does.
    pub fn change(&self, unit: &str, change: impl FnOnce(&mut Unit)) {
        change(lock(&self.shared.units).get_mut(unit).expect("a unit of the stand-in"));
    }

    /// List `unit` as `line`, verbatim, in the next full listing only (a one-poll garble).
    pub fn garble_next_listing(&self, unit: &str, line: &str) {
        lock(&self.shared.once).insert(unit.to_owned(), line.to_owned());
    }

    /// Whether a one-poll garble is still waiting for its listing.
    pub fn garble_pending(&self) -> bool {
        !lock(&self.shared.once).is_empty()
    }

    /// List `unit` as `line`, verbatim, in place of its state; `None` lists its state again.
    pub fn set_line(&self, unit: &str, line: Option<&str>) {
        let mut lines = lock(&self.shared.lines);
        match line {
            Some(line) => lines.insert(unit.to_owned(), line.to_owned()),
            None => lines.remove(unit),
        };
    }

    /// From now on, answer the commands that start with `prefix` (every one, for `""`) so.
    pub fn answer(&self, prefix: &str, answer: Answer) {
        lock(&self.shared.answers).push(Rule { prefix: prefix.to_owned(), answer, remaining: None });
    }

    /// Answer the next command that starts with `prefix` so, and the ones after it as before.
    pub fn answer_once(&self, prefix: &str, answer: Answer) {
        lock(&self.shared.answers).push(Rule { prefix: prefix.to_owned(), answer, remaining: Some(1) });
    }

    /// Let one `Answer::Gated` reply go.
    pub fn open_gate(&self) {
        self.shared.gate.add_permits(1);
    }

    /// Accept at most `cap` connections in all (`CONNECTION_CAP` by default), then stop listening.
    pub fn cap_connections(&self, cap: usize) {
        self.shared.cap.store(cap, Ordering::SeqCst);
    }

    /// How many connections it has served (taken while up).
    pub fn served(&self) -> usize {
        self.shared.served.load(Ordering::SeqCst)
    }

    /// How many connections it has accepted, served or closed at once: every attempt.
    pub fn accepted(&self) -> usize {
        self.shared.accepted.load(Ordering::SeqCst)
    }

    fn cut(&self) {
        for connection in lock(&self.shared.connections).drain(..) {
            connection.abort();
        }
    }
}

/// How to answer `command`: the first rule whose prefix it starts with, counted down.
fn answer_for(shared: &Shared, command: &str) -> Option<Answer> {
    {
        let mut answers = lock(&shared.answers);
        if let Some(i) = answers.iter().position(|rule| command.starts_with(rule.prefix.as_str())) {
            let answer = answers[i].answer;
            if let Some(remaining) = &mut answers[i].remaining {
                *remaining -= 1;
                if *remaining == 0 {
                    answers.remove(i);
                }
            }
            return Some(answer);
        }
    }
    if lock(&shared.control_refuse).iter().any(|prefix| command.starts_with(prefix.as_str())) {
        return Some(Answer::Rejected);
    }
    None
}

/// Execute one CoolMaster ASCII command against `units` (plus optional line overrides / omissions).
pub fn execute_command(
    units: &mut BTreeMap<String, Unit>,
    lines: &BTreeMap<String, String>,
    once: &mut BTreeMap<String, String>,
    omitted: &BTreeSet<String>,
    command: &str,
) -> String {
    let words: Vec<&str> = command.split_whitespace().collect();
    let ok = |body: String| if body.is_empty() { "OK\r\n".to_owned() } else { format!("{body}\r\nOK\r\n") };
    match words[..] {
        ["ls2"] | ["ls2", _] => {
            let wanted = words.get(1).copied();
            if wanted.is_some_and(|u| !units.contains_key(u) || omitted.contains(u)) {
                return "ERROR: 3\r\n".to_owned();
            }
            let listing: Vec<String> = units
                .iter()
                .filter(|(u, _)| !omitted.contains(u.as_str()))
                .filter(|(u, _)| wanted.is_none_or(|w| w == u.as_str()))
                .map(|(u, unit)| {
                    let garbled = if wanted.is_none() { once.remove(u) } else { None };
                    garbled.or_else(|| lines.get(u).cloned()).unwrap_or_else(|| unit.line(u))
                })
                .collect();
            ok(listing.join("\r\n"))
        }
        [verb, unit, ref rest @ ..] => {
            if omitted.contains(unit) {
                return "ERROR: 3\r\n".to_owned();
            }
            let Some(state) = units.get_mut(unit) else {
                return "ERROR: 3\r\n".to_owned();
            };
            match (verb, rest) {
                ("on", []) => state.power = true,
                ("off", []) => state.power = false,
                ("cool", []) => state.mode = "Cool",
                ("heat", []) => state.mode = "Heat",
                ("dry", []) => state.mode = "Dry",
                ("fan", []) => state.mode = "Fan",
                ("auto", []) => state.mode = "Auto",
                ("filt", []) => state.filter = false,
                ("temp", [t]) => match t.parse::<f64>() {
                    // The unit's own scale: 10–35 °C, 50–95 °F.
                    Ok(t) if (if state.fahrenheit { 50.0..=95.0 } else { 10.0..=35.0 }).contains(&t) => state.setpoint = t,
                    _ => return "ERROR: 4\r\n".to_owned(),
                },
                ("fspeed", [speed]) => {
                    state.fan = match *speed {
                        "v" => "VLow",
                        "l" => "Low",
                        "m" => "Med",
                        "h" => "High",
                        "t" => "Top",
                        "a" => "Auto",
                        _ => return "ERROR: 4\r\n".to_owned(),
                    }
                }
                _ => return "ERROR: 1\r\n".to_owned(),
            }
            ok(String::new())
        }
        _ => "ERROR: 1\r\n".to_owned(),
    }
}

/// The CoolMaster's own answer to `command`: a body and a status.
fn reply(shared: &Shared, command: &str) -> String {
    let mut units = lock(&shared.units);
    let lines = lock(&shared.lines);
    let mut once = lock(&shared.once);
    let omitted = lock(&shared.omitted);
    execute_command(&mut units, &lines, &mut once, &omitted, command)
}

async fn serve(stream: TcpStream, shared: Arc<Shared>) {
    let (rd, mut wr) = stream.into_split();
    let mut rd = BufReader::new(rd);
    // WAIT: emulator-io
    if wr.write_all(b">").await.is_err() {
        return;
    }
    let mut line = Vec::new();
    loop {
        line.clear();
        // WAIT: emulator-io
        match rd.read_until(b'\r', &mut line).await {
            Ok(0) | Err(_) => return,
            Ok(_) => {}
        }
        let command = String::from_utf8_lossy(&line).trim().to_owned();
        lock(&shared.commands).push(command.clone());
        let answer = answer_for(&shared, &command);
        if let Some(Answer::Gated) = answer {
            // WAIT: emulator-gate
            match shared.gate.acquire().await {
                Ok(permit) => permit.forget(),
                Err(_) => return,
            }
        }
        let reply = match answer {
            Some(Answer::Close) => return,
            Some(Answer::Flood) => {
                // WAIT: emulator-io
                let _ = wr.write_all(&vec![b'x'; 100 * 1024]).await;
                // WAIT: emulator-gate
                std::future::pending::<()>().await;
                return;
            }
            Some(Answer::Unusable) => b"\xff\xfe\r\nOK\r\n>".to_vec(),
            Some(Answer::Rejected) => b"ERROR: 1\r\n>".to_vec(),
            None | Some(Answer::Gated) => format!("{}>", reply(&shared, &command)).into_bytes(),
        };
        // WAIT: emulator-io
        if wr.write_all(&reply).await.is_err() {
            return;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn protocol_core_covers_ls2_commands_and_errors_1_3_4() {
        let mut map = units();
        let lines = BTreeMap::new();
        let mut once = BTreeMap::new();
        let omitted = BTreeSet::new();
        let mut run = |cmd: &str| execute_command(&mut map, &lines, &mut once, &omitted, cmd);

        let all = run("ls2");
        assert!(all.contains("L1.001 OFF 22.0C 25.0C High Cool OK - 0") && all.ends_with("OK\r\n"), "{all}");
        assert_eq!(run("on L1.001"), "OK\r\n");
        assert_eq!(run("heat L1.001"), "OK\r\n");
        assert_eq!(run("temp L1.001 24.5"), "OK\r\n");
        assert_eq!(run("fspeed L1.001 m"), "OK\r\n");
        assert_eq!(run("filt L1.002"), "OK\r\n");
        let one = run("ls2 L1.001");
        assert_eq!(one, "L1.001 ON 24.5C 25.0C Med Heat OK - 0\r\nOK\r\n");
        assert_eq!(run("ls2 L9.999"), "ERROR: 3\r\n");
        assert_eq!(run("on L9.999"), "ERROR: 3\r\n");
        assert_eq!(run("temp L1.001 99"), "ERROR: 4\r\n");
        assert_eq!(run("fspeed L1.001 z"), "ERROR: 4\r\n");
        assert_eq!(run("bogus"), "ERROR: 1\r\n");
    }

    #[test]
    fn toml_units_file_parses_and_rejects_invalid_entries() {
        let toml = r#"
ambient = 27.5
step_interval_secs = 2.0
step_celsius = 0.2

[[units]]
name = "L7.001"
on = true
setpoint = 22.0
room = 25.4
mode = "Cool"
fan = "Medium"

[[units]]
name = "L7.002"
on = false
setpoint = 24.0
mode = "Heat"
fan = "Low"
filter = true
"#;
        let cfg = parse_units_toml(toml).expect("valid TOML units file");
        assert_eq!(cfg.ambient_c, 27.5);
        assert_eq!(cfg.step_interval_ms, 2000);
        assert_eq!(cfg.step_c, 0.2);
        assert_eq!(cfg.units.len(), 2);
        let u1 = &cfg.units["L7.001"];
        assert!(u1.power && u1.setpoint == 22.0 && u1.room == 25.4 && u1.mode == "Cool" && u1.fan == "Med");
        let u2 = &cfg.units["L7.002"];
        assert!(!u2.power && u2.room == 27.5 && u2.mode == "Heat" && u2.fan == "Low" && u2.filter);

        // Reject invalid unit name, duplicate name, bad mode, out-of-range setpoint.
        assert!(parse_units_toml("[[units]]\nname = \"bad unit\"\non = false\nsetpoint = 22.0\nmode = \"Cool\"\nfan = \"Low\"\n").is_err());
        assert!(parse_units_toml("[[units]]\nname = \"L7.001\"\non = false\nsetpoint = 99.0\nmode = \"Cool\"\nfan = \"Low\"\n").is_err());
        assert!(parse_units_toml("[[units]]\nname = \"L7.001\"\non = false\nsetpoint = 22.0\nmode = \"Turbo\"\nfan = \"Low\"\n").is_err());
        assert!(parse_units_toml(
            "[[units]]\nname = \"L7.001\"\non = false\nsetpoint = 22.0\nmode = \"Cool\"\nfan = \"Low\"\n\
                 [[units]]\nname = \"L7.001\"\non = true\nsetpoint = 23.0\nmode = \"Cool\"\nfan = \"Low\"\n"
        )
        .is_err());

        // The shipped TLV units file parses cleanly with the 6 TLV.xdo indoor units.
        let tlv_text = include_str!("../emulator/tlv-units.toml");
        let tlv = parse_units_toml(tlv_text).expect("emulator/tlv-units.toml must parse");
        assert_eq!(tlv.units.len(), 6);
        for id in ["L7.001", "L7.002", "L7.003", "L7.004", "L7.005", "L7.006"] {
            assert!(tlv.units.contains_key(id), "missing TLV unit {id}");
        }
    }

    #[test]
    fn room_temperature_moves_slowly_towards_setpoint_when_on_and_ambient_when_off_and_stays_bounded() {
        let mut on_unit = Unit {
            power: true,
            setpoint: 22.0,
            room: 25.0,
            fan: "Med",
            mode: "Cool",
            failure: None,
            filter: false,
            demand: false,
            fahrenheit: false,
        };
        on_unit.step_temperature(28.0, 0.2);
        assert_eq!(on_unit.room, 24.8, "ON unit must cool slowly towards setpoint");
        assert!(on_unit.demand, "ON unit away from setpoint should show demand");
        for _ in 0..100 {
            on_unit.step_temperature(28.0, 0.2);
        }
        assert_eq!(on_unit.room, 22.0, "ON unit must stop at setpoint, never overshoot");
        assert!(!on_unit.demand, "ON unit at setpoint should clear demand");

        let mut off_unit = Unit { power: false, setpoint: 22.0, room: 23.0, ..on_unit.clone() };
        off_unit.step_temperature(27.0, 0.2);
        assert_eq!(off_unit.room, 23.2, "OFF unit must drift towards ambient");
        assert!(!off_unit.demand, "OFF unit must never show demand");
        for _ in 0..100 {
            off_unit.step_temperature(27.0, 0.2);
        }
        assert_eq!(off_unit.room, 27.0, "OFF unit must stop at ambient");

        // Extreme ambient stays within bounds.
        let mut clamped = Unit { power: false, setpoint: 22.0, room: 44.9, ..on_unit };
        clamped.step_temperature(100.0, 5.0);
        assert!(clamped.room <= MAX_ROOM_C, "room temperature must stay bounded <= {MAX_ROOM_C}, got {}", clamped.room);
    }
}
