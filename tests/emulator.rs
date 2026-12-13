//! Integration tests for the runnable `coolmaster-emulator` binary against the `mqtt_ac` v2
//! bridge and `FakeBroker` (never the live broker at `localhost:1883`).

mod support;

use std::path::PathBuf;
use std::process::Stdio;
use std::time::{Duration, Instant};

use mqtt_ac::{Address, Coolmaster, VERSION};
use mqtt_bridge_kit::topics::Topics;
use mqtt_bridge_kit::{Bridge, MqttTiming, TimingOverrides};
use serde_json::{json, Value};
use support::*;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;

const EMU_ROOT: &str = "AcEmuTest";
const REQUEST_ID: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";

fn test_dir(name: &str) -> PathBuf {
    let dir = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(format!("emulator-{name}"));
    let _ = std::fs::remove_dir_all(&dir);
    std::fs::create_dir_all(&dir).expect("create test temp dir");
    dir
}

fn quick_mqtt() -> MqttTiming {
    MqttTiming {
        keep_alive: Duration::from_secs(5),
        retry: Duration::from_millis(500),
        poll_retry: Duration::from_millis(100),
        warn_after: Duration::from_secs(30),
        stable_after: Duration::from_secs(5),
    }
}

fn latest_state(broker: &FakeBroker, topics: &Topics, unit: &str) -> Option<Value> {
    broker.received_on(&topics.state(unit)).last().and_then(|r| serde_json::from_slice(&r.payload).ok())
}

fn latest_status(broker: &FakeBroker, topics: &Topics) -> Option<String> {
    broker.received_on(&topics.status()).last().map(|r| String::from_utf8_lossy(&r.payload).into_owned())
}

async fn spawn_emulator(args: &[&str]) -> (tokio::process::Child, String) {
    let mut child = tokio::process::Command::new(env!("CARGO_BIN_EXE_coolmaster-emulator"))
        .args(args)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .expect("spawn coolmaster-emulator");
    let stdout = child.stdout.take().expect("stdout piped");
    let mut lines = BufReader::new(stdout).lines();
    let first = tokio::time::timeout(BOUND, lines.next_line())
        .await
        .expect("timed out waiting for emulator startup line")
        .expect("read emulator stdout");
    let Some(line) = first else {
        let out = child.wait_with_output().await.expect("wait for failed emulator");
        panic!(
            "coolmaster-emulator exited before printing listen address (status {:?}): {}",
            out.status,
            String::from_utf8_lossy(&out.stderr)
        );
    };
    let addr = line
        .strip_prefix("listening on ")
        .and_then(|rest| rest.split_whitespace().next())
        .unwrap_or_else(|| panic!("unexpected emulator startup line: {line:?}"))
        .to_owned();
    (child, addr)
}

#[tokio::test(flavor = "multi_thread")]
async fn emulator_binary_serves_toml_units_to_v2_bridge_over_fake_broker() {
    let dir = test_dir("bridge-e2e");
    let units_path = dir.join("units.toml");
    std::fs::write(
        &units_path,
        r#"
ambient = 28.0
step_interval_secs = 0.1
step_celsius = 0.4

[[units]]
name = "L7.001"
on = true
setpoint = 22.0
room = 26.0
mode = "Cool"
fan = "Med"

[[units]]
name = "L7.002"
on = false
setpoint = 23.0
room = 23.0
mode = "Heat"
fan = "Low"
filter = true
"#,
    )
    .expect("write units.toml");

    let units_str = units_path.to_str().unwrap();
    let (mut emu, addr) = spawn_emulator(&["--listen", "127.0.0.1:0", "--units", units_str]).await;

    let broker = FakeBroker::start().await;
    broker.cap_connections(50);
    let topics = Topics::new(EMU_ROOT, "tlv").expect("topics");
    let timing = TimingOverrides {
        connect: Some(Duration::from_millis(1000)),
        operation: Some(Duration::from_millis(1000)),
        retry: Some(Duration::from_millis(250)),
        outage_warn: Some(Duration::from_secs(30)),
        poll: Some(Some(Duration::from_millis(150))),
        probe_interval: None,
        probe_deadline: None,
    };
    let operation = timing.apply(mqtt_ac::info().timing).operation;
    let running = Bridge::new(EMU_ROOT)
        .instance("tlv")
        .broker(&broker.address())
        .timing(timing)
        .mqtt_timing(quick_mqtt())
        .version(VERSION)
        .start(Coolmaster::new(Address::parse(&addr).unwrap()).operation_bound(operation))
        .expect("start v2 bridge");

    assert!(broker.wait_for_subscription(&topics.command(), BOUND).await, "bridge never subscribed");
    assert!(
        broker
            .wait_until(BOUND, |b| {
                latest_status(b, &topics).as_deref() == Some("connected")
                    && latest_state(b, &topics, "L7.001").is_some()
                    && latest_state(b, &topics, "L7.002").is_some()
            })
            .await,
        "bridge did not publish initial emulator units"
    );

    // Room temperatures drift: L7.001 (ON) cools towards 22.0; L7.002 (OFF) warms towards 28.0.
    assert!(
        broker
            .wait_until(BOUND, |b| {
                let t1 = latest_state(b, &topics, "L7.001").and_then(|s| s["temperature"].as_f64());
                let t2 = latest_state(b, &topics, "L7.002").and_then(|s| s["temperature"].as_f64());
                t1.is_some_and(|t| (22.0..25.5).contains(&t)) && t2.is_some_and(|t| t > 23.5 && t <= 28.0)
            })
            .await,
        "room temperatures did not move as expected: L7.001={:?}, L7.002={:?}",
        latest_state(&broker, &topics, "L7.001"),
        latest_state(&broker, &topics, "L7.002")
    );

    // Desired write and ResetFilter command reach the emulator and reflect in State.
    assert!(broker.send_with(
        &topics.desired_target("L7.002"),
        json!({"power": true, "operation_mode": "Cool", "target_temperature": 21.5, "fan_speed": "High"}).to_string(),
        &SendOptions::default().expiry(30).user_property("request-id", REQUEST_ID),
    ));
    assert!(
        broker
            .wait_until(BOUND, |b| {
                latest_state(b, &topics, "L7.002").is_some_and(|s| {
                    s["power"] == true && s["operation_mode"] == "Cool" && s["target_temperature"] == 21.5 && s["fan_speed"] == "High"
                })
            })
            .await,
        "Desired change did not reflect in State: {:?}",
        latest_state(&broker, &topics, "L7.002")
    );

    assert!(broker.send_with(
        &topics.command(),
        json!({"target": "L7.002", "command": "ResetFilter"}).to_string(),
        &SendOptions::default().expiry(30),
    ));
    assert!(
        broker.wait_until(BOUND, |b| latest_state(b, &topics, "L7.002").is_some_and(|s| s["filter_change"] == false)).await,
        "ResetFilter did not clear filter_change"
    );

    // A second TCP client can connect and query `ls2` concurrently while the bridge stays connected.
    let mut second = TcpStream::connect(&addr).await.expect("connect second TCP client");
    let (rd, mut wr) = second.split();
    let mut rd = BufReader::new(rd);
    let mut prompt = Vec::new();
    tokio::time::timeout(BOUND, rd.read_until(b'>', &mut prompt)).await.expect("second client prompt").expect("read prompt");
    assert_eq!(prompt, b">");
    wr.write_all(b"ls2\r").await.expect("send ls2 on second client");
    let mut reply = Vec::new();
    tokio::time::timeout(BOUND, rd.read_until(b'>', &mut reply)).await.expect("second client ls2").expect("read ls2");
    let text = String::from_utf8_lossy(&reply);
    assert!(text.contains("L7.001") && text.contains("L7.002") && text.contains("OK"), "second client ls2 reply: {text:?}");

    assert!(tokio::time::timeout(BOUND, running.stop()).await.unwrap_or(false));
    let _ = emu.start_kill();
    let _ = emu.wait().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn emulator_control_file_triggers_fault_refusal_and_down_mode() {
    let dir = test_dir("control-file");
    let units_path = dir.join("units.toml");
    let control_path = dir.join("control.toml");
    std::fs::write(
        &units_path,
        r#"
[[units]]
name = "L7.001"
on = true
setpoint = 23.0
room = 24.0
mode = "Cool"
fan = "Med"
"#,
    )
    .expect("write units.toml");

    let (mut emu, addr) =
        spawn_emulator(&["--listen", "127.0.0.1:0", "--units", units_path.to_str().unwrap(), "--control", control_path.to_str().unwrap()])
            .await;

    let broker = FakeBroker::start().await;
    broker.cap_connections(50);
    let topics = Topics::new(EMU_ROOT, "ctrl").expect("topics");
    let timing = TimingOverrides {
        connect: Some(Duration::from_millis(1000)),
        operation: Some(Duration::from_millis(1000)),
        retry: Some(Duration::from_millis(250)),
        outage_warn: Some(Duration::from_secs(30)),
        poll: Some(Some(Duration::from_millis(150))),
        probe_interval: None,
        probe_deadline: None,
    };
    let operation = timing.apply(mqtt_ac::info().timing).operation;
    let running = Bridge::new(EMU_ROOT)
        .instance("ctrl")
        .broker(&broker.address())
        .timing(timing)
        .mqtt_timing(quick_mqtt())
        .version(VERSION)
        .start(Coolmaster::new(Address::parse(&addr).unwrap()).operation_bound(operation))
        .expect("start v2 bridge");

    assert!(
        broker
            .wait_until(BOUND, |b| latest_status(b, &topics).as_deref() == Some("connected")
                && latest_state(b, &topics, "L7.001").is_some())
            .await
    );

    // 1. Report a unit fault + refuse a command via the control file.
    std::fs::write(&control_path, "refuse = [\"temp L7.001\"]\n\n[faults]\n\"L7.001\" = \"U4\"\n").expect("write control.toml");
    assert!(
        broker.wait_until(BOUND, |b| latest_state(b, &topics, "L7.001").is_some_and(|s| s["failure_code"] == "U4")).await,
        "control file fault U4 did not appear in State: {:?}",
        latest_state(&broker, &topics, "L7.001")
    );

    assert!(broker.send_with(
        &topics.desired_target("L7.001"),
        json!({"target_temperature": 21.0}).to_string(),
        &SendOptions::default().expiry(30).user_property("request-id", REQUEST_ID),
    ));
    assert!(
        broker
            .wait_until(BOUND, |b| {
                b.received_on(&topics.error()).iter().any(|r| {
                    serde_json::from_slice::<Value>(&r.payload)
                        .is_ok_and(|e| e["target"] == "L7.001" && e["property"] == "target_temperature" && e["reason"] == "rejected")
                })
            })
            .await,
        "refused temp command did not produce rejected Error"
    );

    // 2. Take the emulator down via control file -> bridge reports unreachable.
    std::fs::write(&control_path, "down = true\n").expect("write down control.toml");
    assert!(
        broker.wait_until(BOUND, |b| latest_status(b, &topics).as_deref() == Some("unreachable")).await,
        "taking emulator down did not make bridge report unreachable"
    );

    // 3. Remove control file -> emulator comes back up and clears the fault.
    std::fs::remove_file(&control_path).expect("remove control.toml");
    assert!(
        broker
            .wait_until(BOUND, |b| {
                latest_status(b, &topics).as_deref() == Some("connected")
                    && latest_state(b, &topics, "L7.001").is_some_and(|s| s["failure_code"].is_null())
            })
            .await,
        "removing control file did not restore connection and clear fault"
    );

    assert!(tokio::time::timeout(BOUND, running.stop()).await.unwrap_or(false));
    let _ = emu.start_kill();
    let _ = emu.wait().await;
}

#[tokio::test(flavor = "multi_thread")]
async fn emulator_rejects_non_loopback_listen_address_and_bad_args() {
    let dir = test_dir("bad-args");
    let units_path = dir.join("units.toml");
    std::fs::write(&units_path, "[[units]]\nname = \"L7.001\"\non = false\nsetpoint = 22.0\nmode = \"Cool\"\nfan = \"Low\"\n")
        .expect("write units.toml");

    let non_loopback = tokio::process::Command::new(env!("CARGO_BIN_EXE_coolmaster-emulator"))
        .args(["--listen", "0.0.0.0:10102", "--units", units_path.to_str().unwrap()])
        .output()
        .await
        .expect("run emulator with 0.0.0.0");
    assert_eq!(non_loopback.status.code(), Some(2), "stderr: {}", String::from_utf8_lossy(&non_loopback.stderr));
    assert!(
        String::from_utf8_lossy(&non_loopback.stderr).contains("127.0.0.1"),
        "expected 127.0.0.1 error, got: {}",
        String::from_utf8_lossy(&non_loopback.stderr)
    );

    let missing_units = tokio::process::Command::new(env!("CARGO_BIN_EXE_coolmaster-emulator"))
        .args(["--listen", "127.0.0.1:0"])
        .output()
        .await
        .expect("run emulator without --units");
    assert_eq!(missing_units.status.code(), Some(2), "stderr: {}", String::from_utf8_lossy(&missing_units.stderr));
}

#[tokio::test(flavor = "multi_thread")]
async fn emulator_enforces_connection_cap() {
    let dir = test_dir("conn-cap");
    let units_path = dir.join("units.toml");
    std::fs::write(&units_path, "[[units]]\nname = \"L7.001\"\non = false\nsetpoint = 22.0\nmode = \"Cool\"\nfan = \"Low\"\n")
        .expect("write units.toml");

    let (mut emu, addr) =
        spawn_emulator(&["--listen", "127.0.0.1:0", "--units", units_path.to_str().unwrap(), "--connection-cap", "2"]).await;

    for i in 0..2 {
        let mut s = TcpStream::connect(&addr).await.unwrap_or_else(|e| panic!("conn {i} failed: {e}"));
        let (rd, _) = s.split();
        let mut rd = BufReader::new(rd);
        let mut buf = Vec::new();
        tokio::time::timeout(BOUND, rd.read_until(b'>', &mut buf)).await.expect("prompt timeout").expect("read prompt");
        assert_eq!(buf, b">");
    }

    // Past the cap of 2: the listener drops and subsequent connections fail or close without prompt.
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut capped = false;
    while Instant::now() < deadline {
        match TcpStream::connect(&addr).await {
            Err(_) => {
                capped = true;
                break;
            }
            Ok(mut s) => {
                let (rd, _) = s.split();
                let mut rd = BufReader::new(rd);
                let mut buf = Vec::new();
                if matches!(tokio::time::timeout(Duration::from_millis(500), rd.read_until(b'>', &mut buf)).await, Ok(Ok(0)) | Ok(Err(_))) {
                    capped = true;
                    break;
                }
            }
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(capped, "emulator did not enforce --connection-cap 2");

    let _ = emu.start_kill();
    let _ = emu.wait().await;
}
