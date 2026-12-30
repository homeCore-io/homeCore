//! The move out of `main.rs` has to be a *move*, not a rewrite.
//!
//! `homecore.full.toml` is the sandbox house's own config with paths
//! generalised and any secret-shaped value redacted — 186 lines exercising
//! every section the binary knows how to parse, including the nested
//! `[logging.*]` tables and an array-of-tables `[[plugins]]`. If a section ever
//! stops deserialising, this fails here rather than at somebody's next boot.

use hc_config::AppConfig;
use std::path::Path;

fn load() -> AppConfig {
    let raw = include_str!("homecore.full.toml");
    toml::from_str::<AppConfig>(raw).expect("the real config still parses")
}

#[test]
fn every_section_of_a_real_config_deserialises() {
    let c = load();

    // A spread of sections, each read from the fixture rather than a default:
    // if a struct silently stopped matching its TOML the values would fall back
    // to defaults, and a test that only checked "it parsed" would pass.
    assert_eq!(c.server.host, "0.0.0.0");
    assert_eq!(c.server.port, 8080);
    assert_eq!(c.broker.port, 1883);
    assert_eq!(c.auth.token_expiry_hours, 24);
    assert_eq!(c.location.timezone.as_deref(), Some("America/New_York"));
    assert!(!c.plugins.is_empty(), "[[plugins]] is an array of tables");
    assert!(
        !c.logging.level.is_empty(),
        "[logging] lives in hc-logging and still has to deserialise from here"
    );
}

#[test]
fn relative_paths_resolve_against_the_base_dir() {
    // The `resolve_paths` walk moved with the structs; it is the part most
    // likely to have been quietly dropped, because nothing fails to compile
    // when a section stops resolving — the paths just come out relative and
    // the process writes its database somewhere surprising.
    let mut c = load();
    c.resolve_paths(Path::new("/srv/homecore"));

    assert!(
        Path::new(&c.storage.state_db_path).is_absolute(),
        "state_db_path resolved: {}",
        c.storage.state_db_path
    );
    assert!(Path::new(&c.storage.history_db_path).is_absolute());
    assert!(Path::new(&c.rules.dir).is_absolute());
    assert!(Path::new(&c.profiles.dir).is_absolute());
}

#[test]
fn an_empty_config_is_all_defaults() {
    // Every section is `#[serde(default)]`, which is what lets a freshly
    // installed house boot on a nearly empty file.
    let c = toml::from_str::<AppConfig>("").expect("empty config parses");
    assert_eq!(c.server.port, 8080);
    assert!(c.plugins.is_empty());
    assert_eq!(c.storage.history_retention_days, 30);
    // A [storage] table that leaves it out gets the same default.
    let c = toml::from_str::<AppConfig>("[storage]\nstate_db_path = \"x\"").unwrap();
    assert_eq!(c.storage.history_retention_days, 30);
}

/// The schema is what a descriptor of these sections will be checked against,
/// so it has to actually reach the nested tables — not just the top level.
#[cfg(feature = "schema")]
#[test]
fn the_schema_covers_the_nested_sections() {
    let schema = serde_json::to_value(schemars::schema_for!(AppConfig)).unwrap();
    // `$defs` under draft 2020-12 (schemars 1.x), `definitions` under draft-07
    // (0.8). Accept either, so this asserts the schema's *content* rather than
    // which draft the generator happened to emit.
    let defs = schema
        .get("$defs")
        .or_else(|| schema.get("definitions"))
        .and_then(|d| d.as_object())
        .expect("schemars emits definitions for the section structs");

    for section in [
        "ServerSection",
        "BrokerSection",
        "AuthSection",
        "AdminUdsSection",
        "StorageSection",
        "BatterySection",
        "LoggingConfig",
        "InfluxConfig",
        "PluginEntry",
    ] {
        assert!(defs.contains_key(section), "schema is missing {section}");
    }

    // A leaf field, to prove the walk descends rather than stopping at a $ref.
    let port = defs["ServerSection"]["properties"]["port"].clone();
    assert!(!port.is_null(), "server.port should be described");
}

/// The coverage rule has to work against *this* schema, not just a plugin's.
///
/// This is the check Phase 4's descriptor will be held to, exercised now while
/// the descriptor is still empty: with nothing described, every leaf of
/// homecore.toml should be reported missing. If the walk failed to descend into
/// the nested `[logging.*]` tables the list would be suspiciously short, and a
/// descriptor written later would pass its coverage test while omitting half
/// the file.
#[cfg(feature = "schema")]
#[test]
fn the_coverage_rule_reads_this_schema() {
    use hc_types::config_descriptor::{missing_schema_coverage, Descriptor};

    let schema = serde_json::to_value(schemars::schema_for!(AppConfig)).unwrap();
    let nothing_described = Descriptor::new("homecore").build();

    let missing = missing_schema_coverage(&schema, &nothing_described, &[]);

    assert!(
        missing.iter().any(|k| k == "server.port"),
        "a top-level leaf should be reported: {missing:?}"
    );
    assert!(
        missing.iter().any(|k| k.starts_with("logging.")),
        "the walk must descend into the nested logging tables: {missing:?}"
    );
    assert!(
        missing.iter().any(|k| k.starts_with("auth.admin_uds.")),
        "and into a struct nested two deep: {missing:?}"
    );
}

/// Prints every leaf of the config schema. Not a test of anything — a way to
/// get the authoritative key list (serde names, nesting and all) out of the
/// types rather than reading 600 lines of struct by eye.
/// `cargo test -p hc-config --features schema,descriptor -- --ignored --nocapture list_every`
#[cfg(all(feature = "schema", feature = "descriptor"))]
#[test]
#[ignore]
fn list_every_config_key() {
    use hc_types::config_descriptor::{missing_schema_coverage, Descriptor};
    let schema = serde_json::to_value(schemars::schema_for!(AppConfig)).unwrap();
    let keys = missing_schema_coverage(&schema, &Descriptor::new("homecore").build(), &[]);
    println!("{} keys", keys.len());
    for k in keys {
        println!("{k}");
    }
}

/// Setting the temperature unit on a config with no `[location]` writes one
/// holding only that. It must load, with the rest of the section at its
/// defaults, or homeCore starts on defaults for everything.
#[test]
fn a_location_with_only_a_temperature_unit_loads() {
    let c: AppConfig = toml::from_str("[location]\ntemperature_unit = \"°F\"\n").expect("loads");
    let d = AppConfig::default();
    assert_eq!(c.location.temperature_unit.as_deref(), Some("°F"));
    assert_eq!(c.location.latitude, d.location.latitude);
    assert_eq!(c.location.longitude, d.location.longitude);
}

/// `[auth] trusted_proxies` is off unless asked for: a file that says nothing
/// reads no `X-Forwarded-For` from anyone.
#[test]
fn trusted_proxies_are_empty_unless_listed() {
    let c: AppConfig = toml::from_str(include_str!("homecore.full.toml")).expect("parses");
    assert!(c.auth.trusted_proxies.is_empty());

    let c: AppConfig =
        toml::from_str("[auth]\ntrusted_proxies = [\"127.0.0.1\", \"172.18.0.0/16\"]\n")
            .expect("parses");
    assert_eq!(c.auth.trusted_proxies, ["127.0.0.1", "172.18.0.0/16"]);
}
