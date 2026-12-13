//! Re-exports the shared CoolMaster emulator core (`mqtt_ac::emulator`) for the test harness.
//! One protocol implementation serves both the test suite and the `coolmaster-emulator` binary.

pub use mqtt_ac::emulator::{units, Answer, FakeCoolmaster, Unit, CONNECTION_CAP};
