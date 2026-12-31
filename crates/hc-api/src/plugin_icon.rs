//! A plugin's **icon**: a picture its author ships, shown beside its name in
//! the Plugins list and the Catalog.
//!
//! An icon is somebody else's file, shown in the app of whoever runs the
//! house, so it is checked wherever it comes in ([`check_icon`]) and served
//! as a picture that can do nothing ([`icon_response`]): the app shows it in
//! an `<img>`, never inline, and the answer's Content-Security-Policy keeps
//! it inert when opened on its own.
//!
//! - An installed plugin's icon sits beside its program
//!   (`plugins/<id>/<version>/icon.svg`), copied there at install
//!   ([`install_icons`]) and named on its record.
//! - A Catalog plugin's icon is listed in the signed index with its sha256.
//!   Core fetches it from the registry, checks it and keeps it under
//!   `cache/plugin-icons/` in the home, so the browser never asks the
//!   registry for anything.
//!
//! The registry's and the community store's scripts carry the same rules in
//! Python (`icon_check.py`); change them together.

use std::path::{Path, PathBuf};

use axum::extract::{Path as UrlPath, Query, State};
use axum::http::{header, HeaderMap, StatusCode};
use axum::response::{IntoResponse, Response};
use axum::Json;
use serde::Deserialize;
use serde_json::json;

use crate::auth_middleware::PluginsRead;
use crate::registry::{IconRef, RegistryClient};
use crate::AppState;

/// The largest PNG icon.
pub const PNG_MAX_BYTES: usize = 200 * 1024;
/// The largest SVG icon.
pub const SVG_MAX_BYTES: usize = 100 * 1024;
/// A PNG icon is square, with sides from here…
pub const PNG_MIN_SIDE: u32 = 128;
/// …to here.
pub const PNG_MAX_SIDE: u32 = 512;

/// How long a Catalog icon that could not be fetched, or was refused, is
/// left alone before it is tried again.
const RETRY_AFTER: std::time::Duration = std::time::Duration::from_secs(10 * 60);

const PNG_SIGNATURE: &[u8] = b"\x89PNG\r\n\x1a\n";
const SVG_NS: &str = "http://www.w3.org/2000/svg";

/// What an icon is, told from its bytes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum IconKind {
    Svg,
    Png,
}

impl IconKind {
    pub fn ext(self) -> &'static str {
        match self {
            IconKind::Svg => "svg",
            IconKind::Png => "png",
        }
    }

    pub fn content_type(self) -> &'static str {
        match self {
            IconKind::Svg => "image/svg+xml",
            IconKind::Png => "image/png",
        }
    }
}

/// Whether `bytes` may be a plugin's icon, and which kind it is. The error
/// says why not, as a person reads it.
///
/// PNG: square, 128 to 512 px a side, at most 200 KB. SVG: at most 100 KB,
/// well-formed XML with an `<svg>` root, and nothing that runs or reaches
/// out: no script, no `foreignObject`, no event handlers, no links or
/// pictures from anywhere but the file itself, no DOCTYPE.
pub fn check_icon(bytes: &[u8]) -> Result<IconKind, String> {
    if bytes.starts_with(PNG_SIGNATURE) {
        check_png(bytes).map(|()| IconKind::Png)
    } else {
        check_svg(bytes).map(|()| IconKind::Svg)
    }
}

fn check_png(bytes: &[u8]) -> Result<(), String> {
    if bytes.len() > PNG_MAX_BYTES {
        return Err(format!(
            "the PNG is {} KB; an icon is at most {} KB",
            bytes.len().div_ceil(1024),
            PNG_MAX_BYTES / 1024
        ));
    }
    // Signature (8), then the IHDR chunk: length (4), "IHDR", width, height.
    let header = bytes.get(8..24).filter(|h| &h[4..8] == b"IHDR");
    let Some(header) = header else {
        return Err("the PNG is damaged: it has no header".into());
    };
    let side = |at: usize| {
        u32::from_be_bytes([header[at], header[at + 1], header[at + 2], header[at + 3]])
    };
    let (width, height) = (side(8), side(12));
    if width != height {
        return Err(format!(
            "the PNG is {width} by {height} px; an icon is square"
        ));
    }
    if !(PNG_MIN_SIDE..=PNG_MAX_SIDE).contains(&width) {
        return Err(format!(
            "the PNG is {width} px a side; an icon is {PNG_MIN_SIDE} to {PNG_MAX_SIDE} px"
        ));
    }
    Ok(())
}

fn check_svg(bytes: &[u8]) -> Result<(), String> {
    if bytes.len() > SVG_MAX_BYTES {
        return Err(format!(
            "the SVG is {} KB; an icon is at most {} KB",
            bytes.len().div_ceil(1024),
            SVG_MAX_BYTES / 1024
        ));
    }
    let Ok(text) = std::str::from_utf8(bytes) else {
        return Err("it is neither a PNG nor an SVG (an SVG is UTF-8 text)".into());
    };
    let lower = text.to_ascii_lowercase();
    if lower.contains("<!doctype") || lower.contains("<!entity") {
        return Err("the SVG has a DOCTYPE or entities; an icon has neither".into());
    }
    if lower.contains("<?xml-stylesheet") {
        return Err("the SVG links a stylesheet; an icon carries its own styles".into());
    }
    let doc = roxmltree::Document::parse(text)
        .map_err(|e| format!("it is neither a PNG nor an SVG that can be read ({e})"))?;
    let root = doc.root_element();
    if root.tag_name().name() != "svg" || root.tag_name().namespace() != Some(SVG_NS) {
        return Err(format!(
            "the file is XML but not an SVG: its root must be <svg xmlns=\"{SVG_NS}\">"
        ));
    }
    for node in doc.descendants().filter(|n| n.is_element()) {
        let tag = node.tag_name().name().to_ascii_lowercase();
        if matches!(
            tag.as_str(),
            "script"
                | "foreignobject"
                | "iframe"
                | "object"
                | "embed"
                | "audio"
                | "video"
                | "handler"
                | "listener"
        ) {
            return Err(format!(
                "the SVG has a <{tag}> element; an icon is a drawing only"
            ));
        }
        for attr in node.attributes() {
            let name = attr.name().to_ascii_lowercase();
            let value = attr.value();
            if name.starts_with("on") {
                return Err(format!(
                    "the SVG has an event handler ({name}) on <{tag}>; an icon is a drawing only"
                ));
            }
            if squeezed(value).contains("javascript:") {
                return Err(format!("the SVG has a javascript: link on <{tag}>"));
            }
            if name == "href" && !local_ref(value) {
                return Err(format!(
                    "<{tag}> in the SVG points outside the file ({}); an icon may use only \
                     its own parts (#name) and embedded PNG or JPEG pictures",
                    shortened(value)
                ));
            }
            check_css(value, name == "style").map_err(|why| format!("{why} (on <{tag}>)"))?;
        }
        if tag == "style" {
            let css: String = node
                .descendants()
                .filter(|n| n.is_text())
                .filter_map(|n| n.text())
                .collect();
            check_css(&css, true).map_err(|why| format!("{why} (in <style>)"))?;
        }
    }
    Ok(())
}

/// `value` in lower case with every space and control character removed, so
/// `java\nscript:` reads as what a browser makes of it.
fn squeezed(value: &str) -> String {
    value
        .chars()
        .filter(|c| !c.is_whitespace() && !c.is_control())
        .flat_map(char::to_lowercase)
        .collect()
}

fn shortened(value: &str) -> String {
    let value = value.trim();
    if value.chars().count() > 40 {
        format!("{}…", value.chars().take(40).collect::<String>())
    } else {
        value.to_string()
    }
}

/// Whether a link stays inside the file: a part of it (`#name`) or a PNG or
/// JPEG carried in the link itself.
fn local_ref(value: &str) -> bool {
    let v = squeezed(value);
    v.starts_with('#')
        || ["data:image/png", "data:image/jpeg"].iter().any(|kind| {
            v.strip_prefix(kind)
                .is_some_and(|rest| rest.starts_with([';', ',']))
        })
}

/// A style, or any attribute that may carry `url(…)`: every `url()` stays
/// inside the file. A whole style also has no `@import` and no backslash
/// (which spells either of those another way).
fn check_css(css: &str, whole_style: bool) -> Result<(), String> {
    let lower = css.to_ascii_lowercase();
    if whole_style {
        if lower.contains("@import") {
            return Err("the SVG's styles use @import; an icon carries its own styles".into());
        }
        if lower.contains('\\') {
            return Err("the SVG's styles use a backslash escape; write them plainly".into());
        }
    }
    let mut rest = lower.as_str();
    while let Some(at) = rest.find("url(") {
        rest = &rest[at + 4..];
        let target = rest
            .split(')')
            .next()
            .unwrap_or("")
            .trim()
            .trim_matches(['"', '\'']);
        if !local_ref(target) {
            return Err(format!(
                "the SVG uses url({}), which points outside the file",
                shortened(target)
            ));
        }
    }
    Ok(())
}

/// The names an installed icon can have beside its plugin's program.
const INSTALLED_NAMES: [&str; 4] = ["icon.svg", "icon.png", "icon-dark.svg", "icon-dark.png"];

/// What an install made of a package's icons.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct InstalledIcons {
    /// The file beside the program, `icon.svg` or `icon.png`; empty for none.
    pub icon: String,
    /// The one for dark themes, `icon-dark.svg` or `icon-dark.png`.
    pub icon_dark: String,
    /// Why an icon the package names was left out, if one was.
    pub warning: Option<String>,
}

/// Copy a package's icons beside its program, checked. `unpacked` is the
/// opened package, `icon` and `icon_dark` the file names its `plugin.toml`
/// gives. An icon that is missing or refused is left out and said in
/// `warning`: it never stops an install.
pub fn install_icons(
    unpacked: &Path,
    install_dir: &Path,
    icon: Option<&str>,
    icon_dark: Option<&str>,
) -> InstalledIcons {
    // A reinstall of the same version: no file of the build before stays.
    for name in INSTALLED_NAMES {
        let _ = std::fs::remove_file(install_dir.join(name));
    }
    let mut out = InstalledIcons::default();
    let mut refused = Vec::new();
    let mut place = |named: Option<&str>, stem: &str| -> String {
        let Some(named) = named.map(str::trim).filter(|n| !n.is_empty()) else {
            return String::new();
        };
        match place_icon(unpacked, install_dir, named, stem) {
            Ok(file) => file,
            Err(why) => {
                refused.push(format!("{named}: {why}"));
                String::new()
            }
        }
    };
    out.icon = place(icon, "icon");
    out.icon_dark = place(icon_dark, "icon-dark");
    if out.icon.is_empty() && !out.icon_dark.is_empty() {
        let _ = std::fs::remove_file(install_dir.join(&out.icon_dark));
        out.icon_dark.clear();
        refused.push("the dark icon is used only beside a usual one".into());
    }
    if !refused.is_empty() {
        out.warning = Some(format!(
            "Installed without its icon ({}). The plugin works as usual; its author can fix \
             the icon in a later version",
            refused.join("; ")
        ));
    }
    out
}

fn place_icon(
    unpacked: &Path,
    install_dir: &Path,
    named: &str,
    stem: &str,
) -> Result<String, String> {
    let plain = !named.contains(['/', '\\', '\0']) && named != "." && named != "..";
    if !plain {
        return Err("the package must name a file at its top, not a path".into());
    }
    let src = unpacked.join(named);
    // Never through a link, and never read whole before its size is known.
    let meta = std::fs::symlink_metadata(&src)
        .map_err(|_| "the package names it but does not carry it".to_string())?;
    if !meta.is_file() {
        return Err("it is not a file".into());
    }
    if meta.len() > PNG_MAX_BYTES.max(SVG_MAX_BYTES) as u64 {
        return Err(format!(
            "it is {} KB; an icon is at most {} KB as PNG, {} KB as SVG",
            meta.len().div_ceil(1024),
            PNG_MAX_BYTES / 1024,
            SVG_MAX_BYTES / 1024
        ));
    }
    let bytes = std::fs::read(&src).map_err(|e| format!("it could not be read ({e})"))?;
    let kind = check_icon(&bytes)?;
    let file = format!("{stem}.{}", kind.ext());
    crate::config_writer::write_atomic(&install_dir.join(&file), &bytes)
        .map_err(|e| format!("it could not be copied beside the plugin ({e})"))?;
    Ok(file)
}

/// The installed icon of `record` for a theme: its path, if it has one.
/// Only the four names an install writes are ever opened.
pub fn installed_icon_path(
    record: &crate::managed_plugins::ManagedRecord,
    dark: bool,
) -> Option<PathBuf> {
    let name = if dark && !record.icon_dark.is_empty() {
        &record.icon_dark
    } else {
        &record.icon
    };
    if !INSTALLED_NAMES.contains(&name.as_str()) {
        return None;
    }
    Some(Path::new(&record.binary).parent()?.join(name))
}

// ── A placed plugin's icons ─────────────────────────────────────────────────
//
// A plugin on a plugin runtime has no program on this computer to keep an
// icon beside. Its icons are fetched from where it was listed when it is
// installed, checked against the signed list, and kept in its own folder
// here, so they are shown whether or not the source can be reached later.

/// The folder a placed plugin's icons are kept in: its own, under `plugins/`.
fn placed_icon_dir(plugins_dir: &Path, plugin_id: &str) -> Option<PathBuf> {
    let plain = !plugin_id.is_empty()
        && plugin_id != "."
        && plugin_id != ".."
        && !plugin_id.contains(['/', '\\', '\0']);
    plain.then(|| plugins_dir.join(plugin_id))
}

/// The kept icon of a placed plugin for a theme: its path, if it has one.
/// The dark one when asked and kept, else the usual one.
pub fn placed_icon_path(plugins_dir: &Path, plugin_id: &str, dark: bool) -> Option<PathBuf> {
    let dir = placed_icon_dir(plugins_dir, plugin_id)?;
    let find = |stem: &str| {
        ["svg", "png"]
            .iter()
            .map(|ext| dir.join(format!("{stem}.{ext}")))
            .find(|p| p.is_file())
    };
    let usual = find("icon")?;
    Some(dark.then(|| find("icon-dark")).flatten().unwrap_or(usual))
}

/// Take a placed plugin's kept icons away: it was removed, or is being
/// installed again.
pub fn forget_placed_icons(plugins_dir: &Path, plugin_id: &str) {
    let Some(dir) = placed_icon_dir(plugins_dir, plugin_id) else {
        return;
    };
    for name in INSTALLED_NAMES {
        let path = dir.join(name);
        match std::fs::remove_file(&path) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => tracing::warn!(
                plugin_id, file = %path.display(), error = %e,
                "The kept icon {} of {plugin_id} could not be removed ({e}); it is left there \
                 and replaced at the next install",
                path.display()
            ),
        }
    }
}

/// Fetch the icons a source (or the registry) lists for a plugin placed on a
/// runtime, checked against the signed list, and keep them in the plugin's
/// folder here. Why an icon was left out, if one was: it never stops an
/// install.
pub async fn keep_placed_icons(
    reg: &RegistryClient,
    package: &str,
    plugin_id: &str,
    icon: Option<&IconRef>,
    icon_dark: Option<&IconRef>,
    plugins_dir: &Path,
) -> Option<String> {
    forget_placed_icons(plugins_dir, plugin_id);
    let icon = icon?;
    let dir = placed_icon_dir(plugins_dir, plugin_id)?;
    let cache = icon_cache_dir(plugins_dir);
    let without = |why: String| {
        Some(format!(
            "Installed without its icon ({why}). The plugin works as usual; installing it \
             again tries the icon again"
        ))
    };
    let mut keep = Vec::new();
    match catalog_icon(reg, package, icon, cache.as_deref()).await {
        Some((kind, bytes)) => keep.push((format!("icon.{}", kind.ext()), bytes)),
        None => {
            return without(
                "it could not be fetched, or is not the one the signed list names".into(),
            )
        }
    }
    let mut warning = None;
    if let Some(dark) = icon_dark {
        match catalog_icon(reg, package, dark, cache.as_deref()).await {
            Some((kind, bytes)) => keep.push((format!("icon-dark.{}", kind.ext()), bytes)),
            None => {
                warning = Some(
                    "Installed without its icon for dark themes (it could not be fetched, or \
                     is not the one the signed list names); the usual one is shown there"
                        .to_string(),
                )
            }
        }
    }
    let written = tokio::task::spawn_blocking(move || {
        std::fs::create_dir_all(&dir)?;
        for (name, bytes) in &keep {
            crate::config_writer::write_atomic(&dir.join(name), bytes)?;
        }
        Ok::<_, anyhow::Error>(())
    })
    .await;
    match written {
        Ok(Ok(())) => warning,
        Ok(Err(e)) => without(format!("it could not be kept on disk: {e:#}")),
        Err(e) => without(format!("keeping it on disk failed: {e}")),
    }
}

/// `?theme=dark|light` on both icon endpoints.
#[derive(Debug, Default, Deserialize)]
pub struct IconQuery {
    #[serde(default)]
    pub theme: Option<String>,
    /// For a Catalog icon: the source that lists the plugin. Absent means
    /// homeCore's own registry.
    #[serde(default)]
    pub source: Option<String>,
}

impl IconQuery {
    fn dark(&self) -> bool {
        self.theme.as_deref() == Some("dark")
    }
}

fn no_icon(why: &str) -> Response {
    (StatusCode::NOT_FOUND, Json(json!({ "error": why }))).into_response()
}

/// An icon as the app is given it: a picture and nothing more. The policy
/// stops an SVG opened on its own from running or loading anything; the
/// ETag is the file's sha256.
pub fn icon_response(bytes: Vec<u8>, kind: IconKind, sha256: &str, asked: &HeaderMap) -> Response {
    let etag = format!("\"{sha256}\"");
    let headers = [
        (header::CONTENT_TYPE, kind.content_type().to_string()),
        (
            header::CONTENT_SECURITY_POLICY,
            "default-src 'none'; style-src 'unsafe-inline'; sandbox".to_string(),
        ),
        (header::X_CONTENT_TYPE_OPTIONS, "nosniff".to_string()),
        (header::ETAG, etag.clone()),
        (header::CACHE_CONTROL, "private, max-age=3600".to_string()),
    ];
    let unchanged = asked
        .get(header::IF_NONE_MATCH)
        .and_then(|v| v.to_str().ok())
        .is_some_and(|v| {
            v.split(',')
                .any(|t| t.trim().trim_start_matches("W/") == etag)
        });
    if unchanged {
        (StatusCode::NOT_MODIFIED, headers).into_response()
    } else {
        (StatusCode::OK, headers, bytes).into_response()
    }
}

/// `GET /api/v1/plugins/{id}/icon?theme=dark|light`: an installed plugin's
/// icon, from its package. 404 when it has none.
pub async fn get_plugin_icon(
    State(s): State<AppState>,
    _: PluginsRead,
    UrlPath(id): UrlPath<String>,
    Query(q): Query<IconQuery>,
    asked: HeaderMap,
) -> Response {
    let path = match s.managed_plugins.as_ref().and_then(|mp| mp.record(&id)) {
        Some(record) => installed_icon_path(&record, q.dark()),
        // On a plugin runtime: the icons kept here when it was installed.
        None => match s.store.plugin_runtimes().placement_of(&id) {
            Ok(Some(_)) => s
                .plugin_install
                .as_ref()
                .and_then(|ctx| placed_icon_path(&ctx.plugins_dir, &id, q.dark())),
            Ok(None) => None,
            Err(e) => {
                tracing::error!(
                    plugin_id = %id, error = %e,
                    "The icon of {id} is not shown: whether it is on a plugin runtime could \
                     not be read ({e}). It is listed with the usual symbol; asked again when \
                     the page is next opened"
                );
                None
            }
        },
    };
    let Some(path) = path else {
        return no_icon("that plugin has no icon");
    };
    let read = tokio::task::spawn_blocking(move || {
        let bytes = std::fs::read(&path).map_err(|e| format!("it could not be read ({e})"))?;
        let kind = check_icon(&bytes)?;
        Ok::<_, String>((kind, crate::registry::sha256_hex(&bytes), bytes, path))
    })
    .await;
    match read {
        Ok(Ok((kind, sha, bytes, _))) => icon_response(bytes, kind, &sha, &asked),
        Ok(Err(why)) => {
            tracing::warn!(
                plugin_id = %id,
                "The icon of {id} is not shown: {why}. The plugin is listed with the usual \
                 symbol; installing it again puts its icon back"
            );
            no_icon("that plugin's icon can't be shown")
        }
        Err(e) => {
            tracing::error!(plugin_id = %id, error = %e, "Reading the icon of {id} failed ({e}); it is listed with the usual symbol");
            no_icon("that plugin's icon can't be shown")
        }
    }
}

/// `GET /api/v1/plugins/catalog/{id}/icon?theme=dark|light`: the icon of a
/// plugin the registry lists, fetched by core, checked against the signed
/// index and kept in the home's cache. 404 when it lists none, or when the
/// icon could not be had (tried again later).
pub async fn get_catalog_icon(
    State(s): State<AppState>,
    _: PluginsRead,
    UrlPath(id): UrlPath<String>,
    Query(q): Query<IconQuery>,
    asked: HeaderMap,
) -> Response {
    // A source's plugin: its icon comes from that source, by the same path.
    if let Some(source) = q
        .source
        .as_deref()
        .filter(|st| !st.is_empty() && *st != crate::sources::OFFICIAL_ID)
    {
        let Some((client, light, dark)) = s
            .sources
            .as_ref()
            .and_then(|sources| sources.icons_of(source, &id))
        else {
            return no_icon("that source lists no such plugin");
        };
        let Some(icon) = dark.filter(|_| q.dark()).or(light) else {
            return no_icon("the source lists no icon for that plugin");
        };
        let cache_dir = s
            .plugin_install
            .as_ref()
            .and_then(|ctx| icon_cache_dir(&ctx.plugins_dir));
        return match catalog_icon(&client, &id, &icon, cache_dir.as_deref()).await {
            Some((kind, bytes)) => {
                icon_response(bytes, kind, &icon.sha256.to_ascii_lowercase(), &asked)
            }
            None => no_icon("that plugin's icon can't be shown"),
        };
    }
    let Some(reg) = &s.registry else {
        return no_icon("no plugin registry is configured");
    };
    let (light, dark) = match reg.icons_of(&id).await {
        Ok(found) => found,
        Err(e) => {
            tracing::warn!(
                plugin_id = %id,
                "The Catalog icon of {id} is not shown: the registry could not be read ({e:#}). \
                 It is asked again when the Catalog is next opened"
            );
            return no_icon("the registry could not be read");
        }
    };
    let Some(icon) = dark.filter(|_| q.dark()).or(light) else {
        return no_icon("the registry lists no icon for that plugin");
    };
    let cache_dir = s
        .plugin_install
        .as_ref()
        .and_then(|ctx| icon_cache_dir(&ctx.plugins_dir));
    match catalog_icon(reg, &id, &icon, cache_dir.as_deref()).await {
        Some((kind, bytes)) => {
            icon_response(bytes, kind, &icon.sha256.to_ascii_lowercase(), &asked)
        }
        None => no_icon("that plugin's icon can't be shown"),
    }
}

/// Where Catalog icons are kept: `cache/plugin-icons/` in the home, beside
/// `plugins/`. Nothing there is needed again once lost.
pub fn icon_cache_dir(plugins_dir: &Path) -> Option<PathBuf> {
    Some(plugins_dir.parent()?.join("cache").join("plugin-icons"))
}

/// A Catalog icon: from the cache when it is there and still what the index
/// says, else from the registry. `None` when it can't be had; the reason is
/// logged once, and the registry is not asked again for [`RETRY_AFTER`].
pub async fn catalog_icon(
    reg: &RegistryClient,
    id: &str,
    icon: &IconRef,
    cache_dir: Option<&Path>,
) -> Option<(IconKind, Vec<u8>)> {
    let sha = icon.sha256.trim().to_ascii_lowercase();
    if sha.len() != 64 || !sha.bytes().all(|b| b.is_ascii_hexdigit()) {
        tracing::warn!(
            plugin_id = %id,
            "The Catalog icon of {id} is not shown: the registry lists it with a sha256 that \
             is not one ({:?}). Nothing to do here; the registry has to list it again",
            icon.sha256
        );
        return None;
    }
    let cached = cache_dir.map(|d| d.join(&sha));
    if let Some(path) = &cached {
        if let Ok(bytes) = tokio::fs::read(path).await {
            if crate::registry::sha256_hex(&bytes) == sha {
                if let Ok(kind) = check_icon(&bytes) {
                    return Some((kind, bytes));
                }
            }
            // Damaged or no longer allowed: fetched again below.
            let _ = tokio::fs::remove_file(path).await;
        }
    }
    {
        let mut failures = reg.icon_failures.lock().unwrap();
        failures.retain(|_, when| when.elapsed() < RETRY_AFTER);
        if failures.contains_key(&sha) {
            return None;
        }
    }
    let fetched = async {
        let at_most = PNG_MAX_BYTES.max(SVG_MAX_BYTES) as u64;
        if icon.size > at_most {
            return Err(format!(
                "the registry lists it as {} bytes; an icon is at most {at_most}",
                icon.size
            ));
        }
        let bytes = reg
            .fetch_icon(icon, at_most)
            .await
            .map_err(|e| format!("{e:#}"))?;
        if icon.size != 0 && bytes.len() as u64 != icon.size {
            return Err(format!(
                "the file is {} bytes; the registry's signed list says {}",
                bytes.len(),
                icon.size
            ));
        }
        let got = crate::registry::sha256_hex(&bytes);
        if got != sha {
            return Err(format!(
                "the file is not the one the registry's signed list names (sha256 {got}, \
                 listed {sha})"
            ));
        }
        let kind = check_icon(&bytes)?;
        Ok((kind, bytes))
    }
    .await;
    match fetched {
        Ok((kind, bytes)) => {
            if let Some(path) = cached {
                let keep = bytes.clone();
                let kept = tokio::task::spawn_blocking(move || {
                    if let Some(dir) = path.parent() {
                        std::fs::create_dir_all(dir)?;
                    }
                    crate::config_writer::write_atomic(&path, &keep)
                })
                .await;
                if let Ok(Err(e)) = kept {
                    tracing::warn!(
                        plugin_id = %id,
                        error = %e,
                        "The Catalog icon of {id} is shown but could not be kept on disk ({e}); \
                         it is fetched from the registry again the next time it is asked for"
                    );
                }
            }
            Some((kind, bytes))
        }
        Err(why) => {
            tracing::warn!(
                plugin_id = %id,
                icon = %icon.path,
                "The Catalog icon of {id} ({}) is not shown: {why}. The plugin is listed with \
                 the usual symbol; the icon is tried again in {} minutes",
                icon.path,
                RETRY_AFTER.as_secs() / 60
            );
            reg.icon_failures
                .lock()
                .unwrap()
                .insert(sha, std::time::Instant::now());
            None
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::plugin_install::{install_from_archive, InstallContext, InstallOrigin};
    use base64::Engine;
    use ed25519_dalek::{Signer, SigningKey};
    use std::sync::Arc;

    const GOOD_SVG: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" xmlns:xlink="http://www.w3.org/1999/xlink" viewBox="0 0 64 64"><defs><linearGradient id="g"><stop offset="0" stop-color="#28a"/></linearGradient><path id="p" d="M8 8h48v48H8z"/></defs><style>.a{fill:url(#g)}</style><use xlink:href="#p" class="a"/><rect width="8" height="8" style="fill:url('#g')"/></svg>"##;
    const DARK_SVG: &str = r##"<svg xmlns="http://www.w3.org/2000/svg" viewBox="0 0 64 64"><circle cx="32" cy="32" r="20" fill="#fff"/></svg>"##;

    /// The start of a PNG of this size: all the checker reads.
    fn png(width: u32, height: u32, len: usize) -> Vec<u8> {
        let mut b = PNG_SIGNATURE.to_vec();
        b.extend_from_slice(&13u32.to_be_bytes());
        b.extend_from_slice(b"IHDR");
        b.extend_from_slice(&width.to_be_bytes());
        b.extend_from_slice(&height.to_be_bytes());
        b.resize(len.max(b.len()), 0);
        b
    }

    fn svg(inner: &str) -> String {
        format!(
            r#"<svg xmlns="http://www.w3.org/2000/svg" xmlns:xlink="http://www.w3.org/1999/xlink">{inner}</svg>"#
        )
    }

    fn refused(bytes: &[u8]) -> String {
        check_icon(bytes).expect_err("it was allowed")
    }

    #[test]
    fn a_plain_svg_and_a_square_png_are_icons() {
        assert_eq!(check_icon(GOOD_SVG.as_bytes()), Ok(IconKind::Svg));
        assert_eq!(check_icon(&png(128, 128, 400)), Ok(IconKind::Png));
        assert_eq!(check_icon(&png(512, 512, PNG_MAX_BYTES)), Ok(IconKind::Png));
        // An embedded PNG or JPEG is part of the file.
        let embedded = svg(
            r#"<image href="data:image/png;base64,AAAA"/><image xlink:href="data:image/jpeg;base64,AAAA"/>"#,
        );
        assert_eq!(check_icon(embedded.as_bytes()), Ok(IconKind::Svg));
    }

    /// The pair the template ships is one an author can start from.
    #[test]
    fn the_template_s_icons_are_icons() {
        for bytes in [
            &include_bytes!("../../../plugins/hc-plugin-template/icon.svg")[..],
            &include_bytes!("../../../plugins/hc-plugin-template/icon-dark.svg")[..],
        ] {
            assert_eq!(check_icon(bytes), Ok(IconKind::Svg));
        }
    }

    /// The kind is told from the bytes: a name says nothing.
    #[test]
    fn what_is_neither_is_refused() {
        assert!(refused(b"GIF89a....").contains("neither a PNG nor an SVG"));
        assert!(refused(&[0xff, 0xd8, 0xff, 0xe0, 0, 16]).contains("neither a PNG nor an SVG"));
        assert!(refused(b"<html><body/></html>").contains("not an SVG"));
        // An <svg> outside the SVG namespace is not a picture to a browser.
        assert!(refused(b"<svg/>").contains("not an SVG"));
        assert!(refused(b"<svg xmlns=\"http://www.w3.org/2000/svg\">").contains("neither"));
    }

    #[test]
    fn a_png_is_square_of_a_size_and_small() {
        assert!(refused(&png(256, 128, 400)).contains("square"));
        assert!(refused(&png(64, 64, 400)).contains("128 to 512"));
        assert!(refused(&png(1024, 1024, 400)).contains("128 to 512"));
        assert!(refused(&png(256, 256, PNG_MAX_BYTES + 1)).contains("at most 200 KB"));
        assert!(refused(PNG_SIGNATURE).contains("damaged"));
    }

    #[test]
    fn an_svg_is_small() {
        let big = svg(&format!("<!--{}-->", "x".repeat(SVG_MAX_BYTES)));
        assert!(refused(big.as_bytes()).contains("at most 100 KB"));
    }

    #[test]
    fn an_svg_that_runs_or_reaches_out_is_refused() {
        let cases: &[(&str, &str)] = &[
            ("<script>alert(1)</script>", "<script>"),
            ("<SCRIPT/>", "<script>"),
            ("<foreignObject><p/></foreignObject>", "<foreignobject>"),
            (r#"<rect onclick="x()"/>"#, "event handler (onclick)"),
            (r#"<rect onLoad="x()"/>"#, "event handler (onload)"),
            (
                r#"<a href="javascript:alert(1)"><rect/></a>"#,
                "javascript:",
            ),
            (
                r#"<a href=" java&#10;script:alert(1)"><rect/></a>"#,
                "javascript:",
            ),
            (
                r#"<a xlink:href="https://example.com/"><rect/></a>"#,
                "points outside the file",
            ),
            (r#"<use href="other.svg#part"/>"#, "points outside the file"),
            (
                r#"<use xlink:href="//example.com/x.svg#part"/>"#,
                "points outside the file",
            ),
            (
                r#"<image href="https://example.com/x.png"/>"#,
                "points outside the file",
            ),
            (
                r#"<image href="data:image/svg+xml;base64,AAAA"/>"#,
                "points outside the file",
            ),
            (
                r#"<image href="data:text/html,hi"/>"#,
                "points outside the file",
            ),
            ("<style>@import url(a.css);</style>", "@import"),
            (
                "<style>.a{fill:url(http://example.com/a.svg#g)}</style>",
                "url(http://example.com",
            ),
            (
                "<style><![CDATA[.a{background:URL( 'https://example.com/a.png' )}]]></style>",
                "url(",
            ),
            (
                r#"<style>.a{fill:u\72l(http://example.com/)}</style>"#,
                "backslash",
            ),
            (
                r#"<rect style="fill:url(https://example.com/a.svg#g)"/>"#,
                "url(https://example.com",
            ),
            (
                r#"<rect fill="url(http://example.com/a.svg#g)"/>"#,
                "url(http://example.com",
            ),
            ("<iframe/>", "<iframe>"),
        ];
        for (inner, why) in cases {
            let got = refused(svg(inner).as_bytes());
            assert!(got.contains(why), "{inner}: {got}");
        }
        let doctype = r#"<!DOCTYPE svg PUBLIC "-//W3C//DTD SVG 1.1//EN" "http://www.w3.org/Graphics/SVG/1.1/DTD/svg11.dtd"><svg xmlns="http://www.w3.org/2000/svg"/>"#;
        assert!(refused(doctype.as_bytes()).contains("DOCTYPE"));
        let entity = r#"<!DOCTYPE svg [<!ENTITY a "aaaa">]><svg xmlns="http://www.w3.org/2000/svg">&a;</svg>"#;
        assert!(refused(entity.as_bytes()).contains("DOCTYPE"));
        let sheet = r#"<?xml-stylesheet href="a.css"?><svg xmlns="http://www.w3.org/2000/svg"/>"#;
        assert!(refused(sheet.as_bytes()).contains("stylesheet"));
    }

    fn ctx(root: &Path) -> InstallContext {
        InstallContext {
            plugins_dir: root.join("plugins"),
            config_plugins_dir: root.join("config").join("plugins"),
            broker_host: "127.0.0.1".into(),
            broker_port: 1883,
            listed_topics: Vec::new(),
        }
    }

    /// A package of `plugin.demo` carrying `files` beside its program.
    fn archive(dir: &Path, version: &str, more: &str, files: &[(&str, &[u8])]) -> PathBuf {
        let src = dir.join(format!("src-{version}"));
        std::fs::create_dir_all(&src).unwrap();
        let manifest = format!(
            "id = \"plugin.demo\"\nname = \"Demo\"\nversion = \"{version}\"\nbinary = \"hc-demo\"\n{more}"
        );
        let archive = dir.join(format!("demo-{version}.tar.zst"));
        let f = std::fs::File::create(&archive).unwrap();
        let mut tar = tar::Builder::new(zstd::stream::write::Encoder::new(f, 0).unwrap());
        let all = [
            ("plugin.toml", manifest.as_bytes()),
            ("hc-demo", b"#!/bin/sh\n"),
        ];
        for (name, bytes) in all.iter().chain(files) {
            std::fs::write(src.join(name), bytes).unwrap();
            tar.append_path_with_name(src.join(name), name).unwrap();
        }
        tar.into_inner().unwrap().finish().unwrap();
        archive
    }

    fn admit(m: &crate::plugin_install::PluginManifest) -> anyhow::Result<String> {
        Ok(m.id.clone())
    }

    #[test]
    fn a_package_s_icons_are_installed_beside_its_program() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ctx(dir.path());
        let pkg = archive(
            dir.path(),
            "1.0.0",
            "icon = \"logo.svg\"\nicon_dark = \"logo-night.png\"\n",
            &[
                ("logo.svg", GOOD_SVG.as_bytes()),
                ("logo-night.png", &png(256, 256, 900)),
            ],
        );
        let got = install_from_archive(&pkg, &ctx, &InstallOrigin::local(), &admit).unwrap();
        assert_eq!(got.warning, None);
        assert_eq!(got.record.icon, "icon.svg");
        assert_eq!(got.record.icon_dark, "icon-dark.png");
        let at = ctx.plugins_dir.join("plugin.demo/1.0.0");
        assert_eq!(
            std::fs::read(at.join("icon.svg")).unwrap(),
            GOOD_SVG.as_bytes()
        );
        assert_eq!(
            installed_icon_path(&got.record, true).unwrap(),
            at.join("icon-dark.png")
        );
        assert_eq!(
            installed_icon_path(&got.record, false).unwrap(),
            at.join("icon.svg")
        );

        // A package without one has none, and says nothing.
        let plain = archive(dir.path(), "1.0.1", "", &[]);
        let got = install_from_archive(&plain, &ctx, &InstallOrigin::local(), &admit).unwrap();
        assert_eq!((got.record.icon.as_str(), got.warning), ("", None));
        assert_eq!(installed_icon_path(&got.record, false), None);
    }

    #[test]
    fn a_bad_icon_is_left_out_and_the_plugin_installs() {
        let dir = tempfile::tempdir().unwrap();
        let ctx = ctx(dir.path());
        let bad = svg("<script>alert(1)</script>");
        let cases: Vec<(&str, Vec<(&str, &[u8])>, &str)> = vec![
            (
                "icon = \"icon.svg\"\n",
                vec![("icon.svg", bad.as_bytes())],
                "<script>",
            ),
            ("icon = \"icon.svg\"\n", vec![], "does not carry it"),
            ("icon = \"../icon.svg\"\n", vec![], "not a path"),
            (
                "icon_dark = \"icon-dark.svg\"\n",
                vec![("icon-dark.svg", DARK_SVG.as_bytes())],
                "only beside a usual one",
            ),
        ];
        for (n, (more, files, why)) in cases.into_iter().enumerate() {
            let pkg = archive(dir.path(), &format!("2.0.{n}"), more, &files);
            let got = install_from_archive(&pkg, &ctx, &InstallOrigin::local(), &admit)
                .unwrap_or_else(|e| panic!("{more}: a bad icon stopped the install: {e:#}"));
            let warning = got.warning.unwrap_or_else(|| panic!("{more}: no warning"));
            assert!(warning.contains(why), "{more}: {warning}");
            assert!(
                warning.starts_with("Installed without its icon"),
                "{warning}"
            );
            assert_eq!(
                (got.record.icon.as_str(), got.record.icon_dark.as_str()),
                ("", "")
            );
            let at = ctx.plugins_dir.join(format!("plugin.demo/2.0.{n}"));
            assert!(at.join("hc-demo").is_file());
            for name in INSTALLED_NAMES {
                assert!(!at.join(name).exists(), "{more}: {name} was written");
            }
        }
        // A good dark icon beside a bad usual one: neither.
        let pkg = archive(
            dir.path(),
            "2.1.0",
            "icon = \"a.svg\"\nicon_dark = \"b.svg\"\n",
            &[("a.svg", bad.as_bytes()), ("b.svg", DARK_SVG.as_bytes())],
        );
        let got = install_from_archive(&pkg, &ctx, &InstallOrigin::local(), &admit).unwrap();
        assert_eq!(
            (got.record.icon.as_str(), got.record.icon_dark.as_str()),
            ("", "")
        );
    }

    fn admin() -> hc_auth::Claims {
        let uid = uuid::Uuid::new_v4();
        hc_auth::Claims {
            sub: "kim".into(),
            uid: uid.to_string(),
            exp: u64::MAX,
            role: hc_auth::Role::Admin,
            scopes: hc_auth::Role::Admin.scopes(),
            actor: Some(hc_auth::Actor::User {
                uid,
                username: "kim".into(),
            }),
            tv: 0,
            sid: None,
        }
    }

    async fn state(root: &Path) -> AppState {
        let store = hc_state::StateStore::open(
            root.join("state.redb").to_str().unwrap(),
            root.join("history.db").to_str().unwrap(),
        )
        .await
        .unwrap();
        AppState::new(crate::AppStateParams::new(
            store,
            hc_core::EventBus::new(16),
            hc_auth::JwtService::new_hs256(b"test-secret-key-32-bytes-minimum!", 24),
        ))
        .with_managed_plugins(Arc::new(crate::ManagedPluginStore::load(
            root.join("config").join("plugins"),
        )))
        .with_plugin_install(Arc::new(ctx(root)))
    }

    async fn body(res: Response) -> Vec<u8> {
        axum::body::to_bytes(res.into_body(), 1 << 20)
            .await
            .unwrap()
            .to_vec()
    }

    async fn installed(s: &AppState, id: &str, theme: Option<&str>, asked: HeaderMap) -> Response {
        get_plugin_icon(
            State(s.clone()),
            PluginsRead(admin()),
            UrlPath(id.to_string()),
            Query(IconQuery {
                theme: theme.map(str::to_string),
                source: None,
            }),
            asked,
        )
        .await
    }

    async fn catalog(s: &AppState, id: &str, theme: Option<&str>) -> Response {
        get_catalog_icon(
            State(s.clone()),
            PluginsRead(admin()),
            UrlPath(id.to_string()),
            Query(IconQuery {
                theme: theme.map(str::to_string),
                source: None,
            }),
            HeaderMap::new(),
        )
        .await
    }

    fn assert_inert(res: &Response, content_type: &str, sha: &str) {
        let h = res.headers();
        assert_eq!(h[header::CONTENT_TYPE], content_type);
        assert_eq!(
            h[header::CONTENT_SECURITY_POLICY],
            "default-src 'none'; style-src 'unsafe-inline'; sandbox"
        );
        assert_eq!(h[header::X_CONTENT_TYPE_OPTIONS], "nosniff");
        assert_eq!(h[header::ETAG], format!("\"{sha}\""));
        assert_eq!(h[header::CACHE_CONTROL], "private, max-age=3600");
    }

    #[tokio::test]
    async fn an_installed_plugin_s_icon_is_served_by_theme() {
        let dir = tempfile::tempdir().unwrap();
        let s = state(dir.path()).await;
        let mp = s.managed_plugins.clone().unwrap();
        let ctx = ctx(dir.path());
        let pkg = archive(
            dir.path(),
            "1.0.0",
            "icon = \"icon.svg\"\nicon_dark = \"icon-dark.svg\"\n",
            &[
                ("icon.svg", GOOD_SVG.as_bytes()),
                ("icon-dark.svg", DARK_SVG.as_bytes()),
            ],
        );
        let got = install_from_archive(&pkg, &ctx, &InstallOrigin::local(), &admit).unwrap();
        mp.install(got.record).unwrap();

        let light_sha = crate::registry::sha256_hex(GOOD_SVG.as_bytes());
        for theme in [None, Some("light"), Some("sepia")] {
            let res = installed(&s, "plugin.demo", theme, HeaderMap::new()).await;
            assert_eq!(res.status(), StatusCode::OK, "{theme:?}");
            assert_inert(&res, "image/svg+xml", &light_sha);
            assert_eq!(body(res).await, GOOD_SVG.as_bytes());
        }
        let res = installed(&s, "plugin.demo", Some("dark"), HeaderMap::new()).await;
        assert_inert(
            &res,
            "image/svg+xml",
            &crate::registry::sha256_hex(DARK_SVG.as_bytes()),
        );
        assert_eq!(body(res).await, DARK_SVG.as_bytes());

        // The browser already has it.
        let mut asked = HeaderMap::new();
        asked.insert(
            header::IF_NONE_MATCH,
            format!("\"{light_sha}\"").parse().unwrap(),
        );
        let res = installed(&s, "plugin.demo", None, asked).await;
        assert_eq!(res.status(), StatusCode::NOT_MODIFIED);
        assert!(body(res).await.is_empty());

        // Not installed, or installed without one: 404.
        let res = installed(&s, "plugin.nope", None, HeaderMap::new()).await;
        assert_eq!(res.status(), StatusCode::NOT_FOUND);
        let plain = archive(dir.path(), "1.0.1", "", &[]);
        let got = install_from_archive(&plain, &ctx, &InstallOrigin::local(), &admit).unwrap();
        mp.install(got.record).unwrap();
        let res = installed(&s, "plugin.demo", Some("dark"), HeaderMap::new()).await;
        assert_eq!(res.status(), StatusCode::NOT_FOUND);
    }

    /// With only a usual icon, dark themes get that one; a file changed on
    /// disk into something not allowed is not served.
    #[tokio::test]
    async fn dark_falls_back_and_a_file_gone_bad_is_not_served() {
        let dir = tempfile::tempdir().unwrap();
        let s = state(dir.path()).await;
        let ctx = ctx(dir.path());
        let pkg = archive(
            dir.path(),
            "1.0.0",
            "icon = \"icon.png\"\n",
            &[("icon.png", &png(128, 128, 600))],
        );
        let got = install_from_archive(&pkg, &ctx, &InstallOrigin::local(), &admit).unwrap();
        let path = installed_icon_path(&got.record, false).unwrap();
        s.managed_plugins
            .as_ref()
            .unwrap()
            .install(got.record)
            .unwrap();
        let res = installed(&s, "plugin.demo", Some("dark"), HeaderMap::new()).await;
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(res.headers()[header::CONTENT_TYPE], "image/png");

        std::fs::write(&path, svg("<script/>")).unwrap();
        let res = installed(&s, "plugin.demo", None, HeaderMap::new()).await;
        assert_eq!(res.status(), StatusCode::NOT_FOUND);
    }

    /// A registry in a folder: a signed index listing `icons`, each
    /// `(plugin id, light file, dark file)`.
    fn registry(
        root: &Path,
        plugins: &[(&str, Option<IconRef>, Option<IconRef>)],
    ) -> RegistryClient {
        let list: Vec<serde_json::Value> = plugins
            .iter()
            .map(|(id, icon, dark)| {
                let mut p = json!({ "id": id, "name": "Demo", "versions": [] });
                if let Some(i) = icon {
                    p["icon"] = json!(i);
                }
                if let Some(i) = dark {
                    p["icon_dark"] = json!(i);
                }
                p
            })
            .collect();
        let index = serde_json::to_vec(&json!({ "schema": "1", "plugins": list })).unwrap();
        let sk = SigningKey::from_bytes(&[7; 32]);
        let b64 = base64::engine::general_purpose::STANDARD;
        std::fs::create_dir_all(root.join("icons")).unwrap();
        std::fs::write(root.join("index.json"), &index).unwrap();
        std::fs::write(
            root.join("index.json.sig"),
            b64.encode(sk.sign(&index).to_bytes()),
        )
        .unwrap();
        RegistryClient::new(
            format!("file://{}", root.join("index.json").display()),
            b64.encode(sk.verifying_key().to_bytes()),
        )
    }

    fn listed(root: &Path, name: &str, bytes: &[u8]) -> IconRef {
        std::fs::create_dir_all(root.join("icons")).unwrap();
        std::fs::write(root.join("icons").join(name), bytes).unwrap();
        IconRef {
            path: format!("icons/{name}"),
            sha256: crate::registry::sha256_hex(bytes),
            size: bytes.len() as u64,
            content_type: String::new(),
        }
    }

    #[tokio::test]
    async fn a_catalog_icon_is_fetched_checked_kept_and_served() {
        let dir = tempfile::tempdir().unwrap();
        let reg_dir = dir.path().join("registry");
        let light = listed(&reg_dir, "plugin.demo.svg", GOOD_SVG.as_bytes());
        let dark = listed(&reg_dir, "plugin.demo-dark.svg", DARK_SVG.as_bytes());
        let only = listed(&reg_dir, "plugin.other.png", &png(256, 256, 700));
        let reg = registry(
            &reg_dir,
            &[
                ("plugin.demo", Some(light.clone()), Some(dark.clone())),
                ("plugin.other", Some(only.clone()), None),
                ("plugin.bare", None, None),
            ],
        );
        let home = dir.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let s = state(&home).await.with_registry(Arc::new(reg));

        let res = catalog(&s, "plugin.demo", None).await;
        assert_eq!(res.status(), StatusCode::OK);
        assert_inert(&res, "image/svg+xml", &light.sha256);
        assert_eq!(body(res).await, GOOD_SVG.as_bytes());
        let res = catalog(&s, "plugin.demo", Some("dark")).await;
        assert_inert(&res, "image/svg+xml", &dark.sha256);
        assert_eq!(body(res).await, DARK_SVG.as_bytes());
        // No dark one listed: the usual one.
        let res = catalog(&s, "plugin.other", Some("dark")).await;
        assert_inert(&res, "image/png", &only.sha256);

        // Kept in the home's cache by hash, and served from there once the
        // registry no longer has the file.
        let kept = home.join("cache/plugin-icons").join(&light.sha256);
        assert_eq!(std::fs::read(&kept).unwrap(), GOOD_SVG.as_bytes());
        std::fs::remove_file(reg_dir.join("icons/plugin.demo.svg")).unwrap();
        let res = catalog(&s, "plugin.demo", Some("light")).await;
        assert_eq!(res.status(), StatusCode::OK);

        // None listed, or not listed at all: 404.
        for id in ["plugin.bare", "plugin.nope"] {
            assert_eq!(
                catalog(&s, id, None).await.status(),
                StatusCode::NOT_FOUND,
                "{id}"
            );
        }
    }

    #[tokio::test]
    async fn a_catalog_icon_that_is_not_the_one_listed_is_refused_and_tried_later() {
        let dir = tempfile::tempdir().unwrap();
        let reg_dir = dir.path().join("registry");
        // The file was swapped after the index was signed.
        let mut swapped = listed(&reg_dir, "plugin.demo.svg", GOOD_SVG.as_bytes());
        std::fs::write(reg_dir.join("icons/plugin.demo.svg"), DARK_SVG).unwrap();
        swapped.size = 0;
        // Listed truthfully, but not allowed.
        let bad = svg("<script>alert(1)</script>");
        let unsafe_one = listed(&reg_dir, "plugin.bad.svg", bad.as_bytes());
        // Larger than the list says.
        let mut longer = listed(&reg_dir, "plugin.long.svg", GOOD_SVG.as_bytes());
        longer.size -= 1;
        // Somewhere it should not be.
        let mut elsewhere = listed(&reg_dir, "plugin.away.svg", GOOD_SVG.as_bytes());
        elsewhere.path = "icons/../index.json".into();
        let reg = registry(
            &reg_dir,
            &[
                ("plugin.demo", Some(swapped.clone()), None),
                ("plugin.bad", Some(unsafe_one), None),
                ("plugin.long", Some(longer), None),
                ("plugin.away", Some(elsewhere), None),
            ],
        );
        let home = dir.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let s = state(&home).await.with_registry(Arc::new(reg));

        for id in ["plugin.demo", "plugin.bad", "plugin.long", "plugin.away"] {
            assert_eq!(
                catalog(&s, id, None).await.status(),
                StatusCode::NOT_FOUND,
                "{id}"
            );
        }
        assert!(!home
            .join("cache/plugin-icons")
            .join(&swapped.sha256)
            .exists());

        // Put right at the registry: still left alone for a while, so a
        // page of broken icons is not a burst of fetches…
        std::fs::write(reg_dir.join("icons/plugin.demo.svg"), GOOD_SVG).unwrap();
        assert_eq!(
            catalog(&s, "plugin.demo", None).await.status(),
            StatusCode::NOT_FOUND
        );
        // …and fetched once that time has passed.
        s.registry
            .as_ref()
            .unwrap()
            .icon_failures
            .lock()
            .unwrap()
            .clear();
        assert_eq!(
            catalog(&s, "plugin.demo", None).await.status(),
            StatusCode::OK
        );
    }

    /// The Catalog and the Plugins list say which plugins have a picture.
    #[tokio::test]
    async fn listings_say_whether_there_is_an_icon() {
        let dir = tempfile::tempdir().unwrap();
        let reg_dir = dir.path().join("registry");
        let light = listed(&reg_dir, "plugin.demo.svg", GOOD_SVG.as_bytes());
        let reg = registry(
            &reg_dir,
            &[
                ("plugin.demo", Some(light), None),
                ("plugin.bare", None, None),
            ],
        );
        let home = dir.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let s = state(&home).await.with_registry(Arc::new(reg));
        let res = crate::handlers::browse_registry(State(s.clone()), PluginsRead(admin()))
            .await
            .into_response();
        let got: serde_json::Value = serde_json::from_slice(&body(res).await).unwrap();
        let by_id = |id: &str| {
            got["plugins"]
                .as_array()
                .unwrap()
                .iter()
                .find(|p| p["id"] == id)
                .unwrap()
                .clone()
        };
        assert_eq!(by_id("plugin.demo")["has_icon"], true);
        assert_eq!(by_id("plugin.demo")["has_icon_dark"], false);
        assert_eq!(by_id("plugin.bare")["has_icon"], false);
    }

    /// Through the API: a bad icon is said in the install's answer, and the
    /// Plugins list says which plugins have a picture.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn an_install_says_when_it_left_the_icon_out() {
        use crate::auth_middleware::PluginsWrite;
        let dir = tempfile::tempdir().unwrap();
        let home = dir.path().join("home");
        std::fs::create_dir_all(&home).unwrap();
        let s = state(&home).await;
        let install = async |pkg: &Path| -> serde_json::Value {
            let res = crate::handlers::install_plugin(
                State(s.clone()),
                PluginsWrite(admin()),
                Json(json!({ "path": pkg.to_string_lossy() })),
            )
            .await
            .into_response();
            assert_eq!(res.status(), StatusCode::OK);
            serde_json::from_slice(&body(res).await).unwrap()
        };
        let has_icon = async || -> serde_json::Value {
            let res = crate::handlers::list_plugins(State(s.clone()), PluginsRead(admin()))
                .await
                .into_response();
            let list: serde_json::Value = serde_json::from_slice(&body(res).await).unwrap();
            // The short list, which the Plugins page draws from, says the same.
            let res = crate::handlers::list_plugin_status(State(s.clone()), PluginsRead(admin()))
                .await
                .into_response();
            let short: serde_json::Value = serde_json::from_slice(&body(res).await).unwrap();
            assert_eq!(short[0]["has_icon"], list[0]["has_icon"]);
            assert_eq!(short[0]["has_icon_dark"], false);
            list[0]["has_icon"].clone()
        };

        let bad = svg(r#"<rect onclick="x()"/>"#);
        let pkg = archive(
            dir.path(),
            "1.0.0",
            "icon = \"icon.svg\"\n",
            &[("icon.svg", bad.as_bytes())],
        );
        let answer = install(&pkg).await;
        assert_eq!(answer["installed"], "plugin.demo");
        let warning = answer["warning"].as_str().expect("a warning");
        assert!(warning.contains("Installed without its icon"), "{warning}");
        assert!(warning.contains("event handler (onclick)"), "{warning}");
        assert_eq!(has_icon().await, false);

        let pkg = archive(
            dir.path(),
            "1.0.1",
            "icon = \"icon.svg\"\n",
            &[("icon.svg", GOOD_SVG.as_bytes())],
        );
        let answer = install(&pkg).await;
        assert!(answer["warning"].is_null(), "{answer}");
        assert_eq!(has_icon().await, true);
        let res = installed(&s, "plugin.demo", None, HeaderMap::new()).await;
        assert_eq!(res.status(), StatusCode::OK);
    }
}
