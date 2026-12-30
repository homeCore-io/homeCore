# rumqttd, patched for homeCore

This is rumqttd 0.20.0 from crates.io (Apache-2.0, text in `LICENSE`;
https://github.com/bytebeamio/rumqtt), modified by homeCore as described below,
used through `[patch.crates-io]` in core's `Cargo.toml`. It is excluded from the
workspace, so `cargo test --workspace` and clippy leave it alone.

## The change

`src/server/broker.rs`: every accepted connection gets `TCP_NODELAY`.
(Also `#![allow(warnings)]` at the top of `src/lib.rs`: as a path dependency
its own warnings showed in every homeCore build.)

rumqttd never set it. Whenever messages came faster than about 20 a second (a
plugin's rapid reports, a scene's commands to one plugin, a busy sensor),
Nagle's algorithm held each small packet until the one before was
acknowledged, and Linux's delayed acknowledgements made that up to 40 ms. Reports
reached core in batches about 43 ms apart.

Measured on a sandbox copy, report → rule → command at 100 reports a second
(`sandbox/bench/automation.py`): 22-30 ms at p50 before, 0.9 ms after.

## The second change: topic checks (homeCore 0.2.2)

rumqttd checks who may connect but never what a client may publish or
subscribe to. homeCore needs that to keep one plugin off another's devices
(`claude-notes/plans/plugin_identity.md`), so:

- `src/lib.rs`: `Access`, `Authorizer` and `RouterConfig::authorizer`.
- `src/router/connection.rs`, `src/link/local.rs`, `src/link/remote.rs`:
  each connection keeps the username it logged in with.
- `src/router/routing.rs`: every publish (QoS 0, 1, and 2 at PUBREL) is
  checked before it is appended, a refused one dropped without
  disconnecting (`RouterError::NotAuthorized`); every subscription filter
  is checked, a refused one answered with failure (0x80); a will is checked
  at connect and dropped if refused; a saved session (`clean_session =
  false`) is given back only if the login connecting now may subscribe to
  every filter it holds, and is dropped otherwise (the client starts a new
  session, `session_present = false`). rumqttd keeps a session under its
  client id alone, so without this a login that connected with another
  login's client id was sent that one's subscriptions.

With no authorizer set, rumqttd behaves as published. Tests:
`crates/hc-broker/tests/topic_checks.rs`.

## Dropping it

Remove this directory and the `[patch.crates-io]` entry once a rumqttd release
sets `TCP_NODELAY` on accepted connections (or offers a setting for it) and
offers per-message authorization; until then both stay. The
upstream change is drafted (not yet posted) in the workspace's
`claude-notes/plans/rumqttd-nodelay-pr.md`.
Nothing else here differs from the published crate (`LICENSE` and this file
are added); to check:
`diff -r ~/.cargo/registry/src/*/rumqttd-0.20.0/src vendor/rumqttd/src`.
