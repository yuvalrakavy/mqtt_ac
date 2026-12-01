//! CoolMaster's Mode coverage, through the live driver's public MQTT contract.

mod support;

use std::time::Duration;

use serde_json::{json, Value};
use support::*;

const UNIT: &str = "L1.001";
const HEAT: &str = "0123456789abcdef0123456789abcdef0123456789abcdef0123456789abcdef";
const COOL: &str = "fedcba9876543210fedcba9876543210fedcba9876543210fedcba9876543210";

fn request_mode(h: &Harness, mode: &str, id: &str) {
    assert!(h.broker.send_with(
        &h.topics.desired_target(UNIT),
        json!({"operation_mode": mode}).to_string(),
        &SendOptions::default().expiry(30).user_property("request-id", id),
    ));
}

fn latest_coverage(h: &Harness) -> Option<Value> {
    let packets = h.broker.received_on(&h.topics.state(UNIT));
    let packet = packets.last()?;
    assert!(packet.user_property("request-id").is_none(), "State must not carry the Desired request-id directly");
    packet.user_property("answered-requests").map(|raw| serde_json::from_str(raw).expect("answered-requests is JSON"))
}

fn coverage(id: &str, changed: bool) -> Option<Value> {
    Some(json!({"operation_mode":{"id":id,"changed":changed}}))
}

// holds: 2026-11-27-commanded-properties-c-coolmaster.md D2, key: Desired request-id on a confirmation State
#[tokio::test(flavor = "multi_thread")]
async fn mode_confirmation_carries_the_original_id_in_the_state_user_property() {
    let h = Harness::start("mode-confirmation").await;
    assert!(h.connected().await);
    assert_eq!(latest_coverage(&h), None, "startup State has no answered Mode");
    request_mode(&h, "Heat", HEAT);
    assert!(
        h.eventually(BOUND, |h| h.coolmaster.unit(UNIT).is_some_and(|u| u.mode == "Heat")).await,
        "the modelled CoolMaster received the Heat command"
    );
    let observed = h.eventually(BOUND, |h| latest_coverage(h) == coverage(HEAT, false)).await;
    assert!(
        observed && h.state(UNIT).is_some_and(|s| s["operation_mode"] == "Heat"),
        "D2 Heat confirmation carries the exact Desired request-id and changed=false, got {:?}",
        latest_coverage(&h)
    );
    assert!(h.stop().await);
}

// holds: 2026-11-27-commanded-properties-c-coolmaster.md D2, key: later device mode overtakes answered State
#[tokio::test(flavor = "multi_thread")]
async fn remote_mode_change_marks_existing_confirmation_overtaken() {
    let h = Harness::start_with("mode-overtaken", quick(Some(Duration::from_millis(150)))).await;
    assert!(h.connected().await);
    request_mode(&h, "Heat", HEAT);
    assert!(h.eventually(BOUND, |h| h.state(UNIT).is_some_and(|s| s["operation_mode"] == "Heat")).await);
    // Give the real post-outcome read a chance to publish the bracket. Even on the
    // baseline, continue to the remote State so the failure shows the missing flag.
    h.eventually(BOUND, |h| latest_coverage(h) == coverage(HEAT, false)).await;
    h.coolmaster.change(UNIT, |u| u.mode = "Dry");
    assert!(h.eventually(BOUND, |h| h.state(UNIT).is_some_and(|s| s["operation_mode"] == "Dry")).await);
    assert_eq!(latest_coverage(&h), coverage(HEAT, true), "D2 a later remote Mode marks the covered request changed=true");
    assert!(h.stop().await);
}

// holds: 2026-11-27-commanded-properties-c-coolmaster.md D2 and RK §1 Rule 3, key: order survives link reconnect
#[tokio::test(flavor = "multi_thread")]
async fn first_proving_read_after_reconnect_can_overtake_an_answered_mode() {
    let h = Harness::start("mode-link-reconnect").await;
    assert!(h.connected().await);
    request_mode(&h, "Heat", HEAT);
    assert!(h.eventually(BOUND, |h| h.state(UNIT).is_some_and(|s| s["operation_mode"] == "Heat")).await);
    h.eventually(BOUND, |h| latest_coverage(h) == coverage(HEAT, false)).await;

    // Startup and both Heat reads have already sampled this field. The first
    // reconnect proof must beat their samples, even with the poll turned off.
    h.coolmaster.answer_once("ls2 L1.002", Answer::Close);
    h.coolmaster.change(UNIT, |u| {
        u.mode = "Dry";
        u.room = 27.5;
    });
    assert!(h.command(json!({"target": "L1.002", "command": "ResetFilter"})));
    assert!(
        h.eventually(BOUND, |h| h.coolmaster.served() == 2 && h.state(UNIT).is_some_and(|s| s["temperature"] == 27.5)).await,
        "the replacement link supplied a new physical sample"
    );
    assert_eq!(
        (h.state(UNIT).unwrap()["operation_mode"].clone(), latest_coverage(&h)),
        (json!("Dry"), coverage(HEAT, true)),
        "D2 the first sample after reconnect supersedes the previous field order and preserves its answered ID"
    );
    request_mode(&h, "Cool", COOL);
    let answered = h.eventually(BOUND, |h| latest_coverage(h) == coverage(COOL, false)).await;
    assert!(answered, "D2 a request after reconnect earns fresh coverage with changed=false");
    assert!(h.stop().await);
}
