//! Presence detection and the idle gate.

pub mod gate;
pub mod monitor;
pub mod probes;

pub use gate::GateState;
pub use monitor::{
    GateStatus, KillReport, ModelControl, Monitor, MonitorSettings, Overrides, Probes, SystemClock,
};
pub use probes::WinProbes;
