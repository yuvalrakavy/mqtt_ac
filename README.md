# mqtt_ac v2 — the CoolMaster bridge

`mqtt_ac` bridges a CoolMaster (CoolMasterNet) air-conditioning controller to MQTT for the Store.
Version 2 is the CoolMaster's protocol as a `DeviceDriver` on the shared **Bridge Runtime**
(tracing-init `mqtt-bridge-kit`), speaking the **Bridge Kit** topic grammar.

> **v2 is incompatible with v1 on purpose.** The old home system keeps using v1: branch `v1`,
> tag `v0.2.1` (critical fixes only). v2 serves only the new Store. The two systems use separate
> brokers, so v2 keeps `Aircondition` as its default root. v1 and v2 cannot drive the same
> CoolMaster at once: a site moves from v1 to v2 as a cutover.

## The contract

The wire contract is the Bridge Kit's, owned by the Store:

- **The grammar, the lanes and the request rules:** Store
  `docs/superpowers/specs/2026-10-04-sdl-bridge-kit-design.md` §3 (topic grammar), §4 (the
  `Desired` lane) and §9 (this pilot); the mandated contract is Store
  `docs/guides/mqtt-bridge-contract.md`, "The CoolMaster pair".
- **What the bridge side does with them:** tracing-init
  `docs/superpowers/specs/2026-10-04-bridge-runtime-design.md` §4–§6 (the driver API, what the
  runtime owns, the wire details fixed while building it).

One process fronts one CoolMaster: the controller is the `{instance}`, an indoor unit's address
(`L7.400`) the `{target}`. `{Root}` is `Aircondition` unless `--root` says otherwise.

| Topic | Direction | Retained | Payload |
|---|---|---|---|
| `{Root}/Active/{controller}` | bridge → Store | yes; last will `false` | `true` / `false` (plain text) |
| `{Root}/Status/{controller}` | bridge → Store | yes | `connecting` · `connected` · `unreachable` (plain text): the TCP link to the CoolMaster |
| `{Root}/Version/{controller}` | bridge → Store | yes | `mqtt_ac 2.0.0` (plain text) |
| `{Root}/State/{controller}/{unit}` | bridge → Store | yes | the unit document (below) |
| `{Root}/Desired/{controller}/{unit}` | Store → bridge | no | one JSON object containing one or more settings, 30 s message expiry, and a `request-id` user property |
| `{Root}/Command/{controller}` | Store → bridge | never; 30 s expiry | `{"target": unit, "command": "ResetFilter"}`; the standard `refresh` and `assume` |
| `{Root}/Config/{controller}/{unit}` | Store → bridge | yes | accepted; the CoolMaster needs no setup per unit |
| `{Root}/Event/{controller}` | bridge → Store | no | `{"kind": "unit_lost_power", "target": unit}`, `{"kind": "unit_power_restored", "target": unit, "down_for_ms": N}` (plus `"since_restart": true` when the loss began before a restart of the bridge); replies to commands that ask for one (`"kind": "reply"`) |
| `{Root}/Error/{controller}` | bridge → Store | no | `{error, reason, target?, property?, command?}` |

QoS 1 everywhere. The Store sends one target-level Desired per accepting transaction. The runtime
can hold a received packet while the CoolMaster link is down, until its MQTT expiry. The broker
does not keep the packet for a bridge that is offline. The runtime still accepts legacy property
topics as independent requests. Send a target-level Desired once.

### The unit document (`State`)

v1's field names and value strings, so the Store's driver maps them as it did:

```json
{"unit": "L7.400", "power": true, "target_temperature": 23.5, "temperature": 24.1,
 "fan_speed": "High", "operation_mode": "Heat", "failure_code": null,
 "filter_change": false, "demand": true, "powered": true}
```

| Field | Values |
|---|---|
| `unit` | the unit address (also the topic's `{unit}`) |
| `power` | `true` / `false` |
| `target_temperature`, `temperature` | numbers, °C. A unit the CoolMaster lists in °F is converted to °C here, and a setpoint asked for it (in °C) is sent to it in °F. For a unit whose scale is not known yet the unit is read first; if that cannot tell, the setpoint is refused (`rejected`, "scale unknown"), never sent on a guess |
| `fan_speed` | `VLow` `Low` `Medium` `High` `Top` `Auto` |
| `operation_mode` | `Cool` `Heat` `Dry` `Fan` `Auto` |
| `failure_code` | `null` when the unit is `OK`; otherwise the code exactly as the CoolMaster prints it, a string (`"A3"`, `"U4"`, `"12"`) |
| `filter_change` | `true` when the filter wants changing |
| `demand` | `true` / `false` |
| `powered` | `true` in every document read from the CoolMaster; `false` once the unit has lost its power (below) |

For a Mode request on a known unit, a post-outcome read can attach the MQTT v5 user property
`answered-requests` to State. Its JSON value is
`{"operation_mode":{"id":"<64 lowercase hex digits>","changed":false}}`. The id comes from the
Desired packet. A later physical Mode transition changes `changed` to `true` for that id, including
on the first read after a device reconnect.

**A unit the CoolMaster stops listing has lost its power** (owner, 2026-10-09) — normal life, not a
unit gone: its `State` is never retracted.
- **Loss:** once two usable full listings in a row have omitted an established unit (one named by
  at least two usable full listings; 8 s at the default poll; with `--poll off`, two connects or
  refreshes), its State is published with `"powered": false`, its last known values kept; one
  Event `unit_lost_power` and one WARN `unit_lost_power` per episode.
- **Requests** to it go out as usual; the CoolMaster's refusal is an `Error` for that property.
- **Return:** listed again (by any listing: a poll, a `refresh`, the read-back after a command),
  its fresh State with `"powered": true` goes out first, then one Event `unit_power_restored`, with
  `down_for_ms` counted from the first listing that omitted it, and an INFO.
- **What changes nothing:** an empty listing, one with no readable line, or one with a garbled unit
  address never takes a unit for unpowered. A unit seen by fewer than two usable full listings — a
  garble that read as an address (`L1.0O2` for `L1.002`) in one listing — is a ghost: when it
  vanishes its State is retracted quietly, with no Event and no WARN. A garble that reads as an
  address in two listings or more cannot be told from a real unit.
- **`powered` in State is authoritative; the Events are best-effort notifications.** An Event can
  be lost: the runtime keeps at most 64 waiting while MQTT is out, the oldest displaced. The State
  is retained and republished on every reconnect.
- **A controller reboot** that lists only part of its line for two polls or more (while it scans)
  shows as a burst of `unit_lost_power` Events and WARNs, then `unit_power_restored` ones: expected.
- **Across a restart of the bridge:** the driver is seeded from the runtime's read-back of the
  previous run's retained State (the previous run's reports, not evidence from the CoolMaster),
  once, at the first listing after the read-back is complete (checked at each poll until it is).
  A unit retained `"powered": false` starts in an open episode: when it is listed, its fresh State
  with `"powered": true` goes out, then one Event `unit_power_restored` with `down_for_ms` counted
  from the restart and `"since_restart": true`, and an INFO; no new `unit_lost_power` for it. A unit
  retained `"powered": true` counts as established, so a unit that lost power while the bridge was
  down is reported lost like any other, once usable full listings keep omitting it. Retained values
  never produce a restored Event for a unit that was not `powered: false`.

### What a request can set (`Desired`)

`power` (`true`/`false`), `operation_mode`, `fan_speed` and `target_temperature` (a number), with the
document's own vocabulary. A target-level write sends its properties together, in the order the
CoolMaster needs: **power on first**; then the mode, the setpoint and the fan speed (the mode decides
whether the others apply); **power off last**. Each is one CoolMaster command (`on`/`off`,
`cool`/`heat`/`dry`/`fan`/`auto`, `temp <unit> <t>`, `fspeed <unit> v|l|m|h|t|a`); the unit is read
back afterwards (`ls2 <unit>`). For a modelled target, the runtime also reads after the write
outcome to answer the request. Both exchanges are reads. The bridge polls every unit every
four seconds (`ls2`) and uses those samples when the targeted reads yield no fresh State.

### The command

`ResetFilter` (`filt <unit>`), momentary: refused while the CoolMaster is down, never retried.

### Errors

Every `Error` carries a `reason`:

| Reason | When |
|---|---|
| `rejected` | the CoolMaster answered a command with an error status (a setpoint its unit cannot take, an unknown unit); a value outside its property's vocabulary; a target that is not a unit address |
| `unusable` | the CoolMaster's reply could not be read (not text, no status) — reported and passed over, never a reason to reconnect |
| `unsupported` | a property no request can set, or a command the bridge does not have |
| `refused` | a momentary command while the CoolMaster is down |
| `superseded` | a unit changed at the wall during an outage won over a request made in the same outage |
| `link_lost` | the link failed while a command ran (it is not retried) |
| `malformed` | a payload or topic the bridge cannot read |

A property that fails on its own is passed over and the rest of the request still sent: a refused
setpoint does not cost a power-off. Each property is a CoolMaster command of its own, confirmed or
refused alone, with nothing rolled back — so the `Error` names only the failed property, and the
rest are confirmed through `State`. One `ls2` line that cannot be read costs only its own unit.

## Running it

```text
mqtt_ac --instance <controller> --broker <host[:port]> --coolmaster <host[:port]> [--root Aircondition]
```

- `--instance` — the controller's name: the `{instance}` of every topic.
- `--broker` — the MQTT broker (port 1883 by default).
- `--coolmaster` — the CoolMaster (port 10102 by default).
- `--root` — the topics' root (default `Aircondition`).
- The runtime's timing options: `--connect-timeout` (10 s), `--operation-timeout` (10 s), `--retry`
  (5 s), `--outage-warn` (30 s), `--poll` (4 s, or `off`), `--device-stable`, and the MQTT side's
  `--mqtt-*`.
  `--log-config <path>` names tracing-init's `logging.toml` (otherwise it is found upward from the
  working directory). `--help` lists them all.

On the Pi it runs under systemd (`ac.service`, made from `ac_Template.service` by `install_to_pi`).
SIGTERM and SIGINT stop it within its bound (`Active=false`, then DISCONNECT).

## Running the CoolMaster emulator

To develop or feed the Store without touching a real CoolMaster, run `coolmaster-emulator` on
loopback (`127.0.0.1` only — non-loopback listen addresses are refused) and point `mqtt_ac` at it:

```bash
cargo build --release --target aarch64-apple-darwin
./target/aarch64-apple-darwin/release/coolmaster-emulator \
  --listen 127.0.0.1:10102 \
  --units emulator/tlv-units.toml \
  [--control /tmp/coolmaster-control.toml]
./target/aarch64-apple-darwin/release/mqtt_ac \
  --instance CoolMaster \
  --broker localhost:1883 \
  --coolmaster 127.0.0.1:10102
```

- **Units file (`--units`)**: TOML defining `ambient` (°C), `step_interval_secs`, `step_celsius`, and
  `[[units]]` (`name`, `on`, `setpoint`, optional `room`, `mode`, `fan`, optional `filter`, `failure`,
  `fahrenheit`). Room temperatures move slowly towards `setpoint` while on and towards `ambient` while
  off. `emulator/tlv-units.toml` carries the TLV apartment's six units from `TLV.xdo` (`L7.001`–`L7.006`).
- **Fault / outage injection (`--control <file>` or `--down`)**: an optional TOML file polled every
  200 ms. Supports `down = true` (accept-then-close, cuts live connections), `refuse = ["temp L7.001"]`
  (returns `ERROR: 1`), `[faults]` (`"L7.001" = "U4"`), and `omit = ["L7.002"]` (simulates power loss).
  Removing the file restores normal operation.
- **Safety & concurrency**: listens on `127.0.0.1` only, serves multiple concurrent TCP clients, and
  enforces `--connection-cap` (default 1000) so a runaway reconnect loop cannot exhaust ephemeral ports.
  The emulator and test suite share one protocol core in `src/emulator.rs`.

## Building and testing

```bash
cargo build --release                         # the Pi: armv7-unknown-linux-musleabihf (.cargo/config.toml); install_to_pi copies this one
cargo test --target aarch64-apple-darwin      # on the Mac
cargo clippy --target aarch64-apple-darwin --all-targets
```

The tests run the real bridge against the fleet's `FakeBroker` and a stand-in CoolMaster on
127.0.0.1 — never the house broker, the LAN or a real CoolMaster. The runtime's own behaviour is
covered by its conformance suite; these cover the driver. Negative controls:
`docs/v2-driver-controls.toml`. Every wait is registered: `docs/wait-registry.md`.

## From v1 to v2

| v1 (old system) | v2 |
|---|---|
| `mqtt_ac <name> <mqtt> <coolmaster> [--polling n]` | `--instance`, `--broker`, `--coolmaster`, `--root`, the runtime's timing options |
| `Aircondition/` hard-coded | `--root` (default `Aircondition`) |
| `Aircondition/Coolmaster/{ctrl}` `true`/`false` | `Status/{ctrl}` `connected` / `connecting` / `unreachable` |
| `Command/{ctrl}`: `SetPower`, `TargetTemperature`, `SetMode`, `SetFanSpeed`, `ResetFilter` (`{"unit", "operation"}`) | `Desired/{ctrl}/{unit}` with a JSON object of accepted settings; `Command` keeps only `ResetFilter` (`{"target", "command"}`) |
| `Error/{ctrl}` retained, a bare string | not retained, `{error, reason, target, property?, command?}` |
| a request while the CoolMaster is down: held only while the bridge runs | held until its MQTT expiry by the running bridge |
| one bad `ls2` line failed the whole listing | it costs only its own unit |
| `failure_code` a number: an alphanumeric code (`A3`) made the line unusable | a string, exactly as the CoolMaster prints it, or `null` |
| `Version/{ctrl}` `mqtt_ac: 0.2.1 (built at …)` | `Version/{ctrl}` `mqtt_ac 2.0.0`, retained |
| its own pump, mailbox, reports and process code | the Bridge Runtime; what remains is the CoolMaster protocol as a `DeviceDriver` |
