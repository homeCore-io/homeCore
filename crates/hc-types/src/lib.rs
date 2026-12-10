//! `hc-types` — shared domain types for the homeCore platform.
//!
//! This crate is the single source of truth for all types that cross crate
//! boundaries: device state, events, automation rules, and MQTT messages.
//! Every other crate in the workspace depends on this one; it intentionally
//! has no internal (homeCore) dependencies.

/// Wire-protocol version this build emits and consumes — the SemVer of
/// `hc-types` itself. Used by core's startup log and `state_bridge`'s
/// SDK-compat check (component versioning plan, Phase B). Plugins emit
/// their `plugin-sdk-rs` version in heartbeats; core compares against
/// this constant. Treats MINOR as breaking for 0.x and MAJOR as breaking
/// for 1.0+, matching `state_bridge::sdk_versions_compatible`.
pub const PROTOCOL_VERSION: &str = env!("CARGO_PKG_VERSION");

pub mod alert;
/// The config-descriptor vocabulary, shared by plugins (through the SDK, which
/// re-exports this module) and by core, which describes `homecore.toml` with
/// it. Behind a feature because a wasm client never needs the builders.
#[cfg(feature = "descriptor")]
pub mod config_descriptor;
pub mod device;
/// Device ids, the plugin that provides each, and the topics that follow:
/// `<instance>.<local id>` and `homecore/devices/<instance>/<local id>/…`.
pub mod device_id;
/// The names devices report and take: one name, one meaning, one unit.
pub mod device_vocabulary;
pub mod event;
/// Where the house is, as core publishes it to plugins.
pub mod location;
pub mod log_line;
pub mod mqtt;
pub mod plugin_capabilities;
pub mod plugin_instance;
pub mod plugin_notice;
pub mod plugin_ui;
pub mod rotation;
pub mod rule;
pub mod schema;
/// Which attributes are temperatures, the scales they arrive in, and how to
/// show one in the household's unit.
pub mod temperature;

/// The rule vocabulary, derived from the rule types rather than written down.
/// See [`vocabulary`] for why that distinction is the whole point.
#[cfg(feature = "schema")]
pub mod vocabulary;

pub use log_line::LogLine;
pub use plugin_capabilities::{Action, Capabilities, Concurrency, ItemOp, RequiresRole};
pub use plugin_notice::{NoticeLevel, PluginNotice};
pub use schema::{AttributeKind, AttributeOption, AttributeSchema, DeviceSchema};
