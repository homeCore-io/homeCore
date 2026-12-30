//! Files sent to a plugin's actions.
//!
//! `POST /plugins/{id}/upload/{action}` sends the file in pieces
//! (`upload_chunk`), then runs the action with `upload: {id, size, name}`.
//! The SDK keeps the pieces in a temporary file and hands the action a
//! `file_path` param in place of them — so an action reads a firmware image,
//! say, from a path, whoever sent it — and removes the file once the action
//! has replied. An action that keeps working after replying (a stream) should
//! copy the file first.

use std::io::{Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::Duration;

use base64::Engine;
use serde_json::{json, Value};
use tracing::{info, warn};

/// The most one upload may hold.
const MAX: u64 = 64 * 1024 * 1024;

fn valid_id(id: &str) -> bool {
    !id.is_empty() && id.len() <= 64 && id.chars().all(|c| c.is_ascii_alphanumeric() || c == '-')
}

/// What every upload's file is named, before its id.
const PREFIX: &str = "hc-upload-";

fn file_for(id: &str) -> PathBuf {
    std::env::temp_dir().join(format!("{PREFIX}{id}"))
}

/// Write one piece where it goes.
pub fn chunk(cmd: &Value) -> Value {
    let request_id = cmd["request_id"].as_str().unwrap_or("");
    let fail = |e: &str| json!({ "request_id": request_id, "status": "error", "error": e });
    let id = cmd["upload_id"].as_str().unwrap_or("");
    if !valid_id(id) {
        return fail("bad upload id");
    }
    let offset = cmd["offset"].as_u64().unwrap_or(0);
    let Ok(data) =
        base64::engine::general_purpose::STANDARD.decode(cmd["data"].as_str().unwrap_or(""))
    else {
        return fail("bad piece");
    };
    if offset.saturating_add(data.len() as u64) > MAX {
        return fail("the file is too large");
    }
    let path = file_for(id);
    if offset == 0 {
        remove_abandoned(&std::env::temp_dir(), ABANDONED_AFTER);
    }
    let opened = if offset == 0 {
        std::fs::File::create(&path)
    } else {
        std::fs::OpenOptions::new().write(true).open(&path)
    };
    let written = opened.and_then(|mut f| {
        f.seek(SeekFrom::Start(offset))?;
        f.write_all(&data)
    });
    match written {
        Ok(()) => json!({ "request_id": request_id, "status": "ok" }),
        Err(e) => fail(&format!("keeping the piece: {e}")),
    }
}

/// How old an upload's file is before it is taken as left behind. Sending
/// one takes seconds; its action follows at once.
const ABANDONED_AFTER: Duration = Duration::from_secs(60 * 60);

/// Remove uploads in `dir` not written to for `older_than`.
///
/// A file was removed only once its action had replied. One whose action
/// never came (a piece that failed on the way, so homeCore gave up; a plugin
/// restarted in between) stayed until the machine restarted: up to 32 MiB
/// each, in memory where the temporary folder is.
fn remove_abandoned(dir: &Path, older_than: Duration) {
    let entries = match std::fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(e) => {
            warn!(
                dir = %dir.display(),
                error = %e,
                "Could not list {} to look for uploads left behind ({e}); any there stay until the next upload looks again",
                dir.display()
            );
            return;
        }
    };
    for entry in entries.flatten() {
        if !entry.file_name().to_string_lossy().starts_with(PREFIX) {
            continue;
        }
        let old = entry
            .metadata()
            .and_then(|m| m.modified())
            .ok()
            .and_then(|at| at.elapsed().ok())
            .is_some_and(|age| age >= older_than);
        if !old {
            continue;
        }
        let path = entry.path();
        match std::fs::remove_file(&path) {
            Ok(()) => info!(
                path = %path.display(),
                "Removed {}, an uploaded file whose action never ran",
                path.display()
            ),
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => warn!(
                path = %path.display(),
                error = %e,
                "Could not remove {}, an uploaded file whose action never ran ({e}); remove it by hand to free the space",
                path.display()
            ),
        }
    }
}

/// The file an action was sent, when it was sent one and it is all there.
/// One that is not all there is removed: its action runs without it, so
/// nothing else would.
pub fn path_for(cmd: &Value) -> Option<PathBuf> {
    let up = cmd.get("upload")?;
    let id = up["id"].as_str().filter(|i| valid_id(i))?;
    let path = file_for(id);
    let size = std::fs::metadata(&path).ok()?.len();
    if up["size"].as_u64() == Some(size) {
        return Some(path);
    }
    warn!(
        path = %path.display(),
        size,
        expected = %up["size"],
        "The uploaded file {} is {size} bytes, not the {} its action was told: a piece is missing. The action runs without a file, and the incomplete one is removed",
        path.display(),
        up["size"]
    );
    if let Err(e) = std::fs::remove_file(&path) {
        warn!(
            path = %path.display(),
            error = %e,
            "Could not remove the incomplete upload {} ({e}); it is removed when it is an hour old, at the next upload",
            path.display()
        );
    }
    None
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pieces_make_the_file_an_action_is_handed() {
        let id = format!("t{}", std::process::id());
        let b64 = |s: &[u8]| base64::engine::general_purpose::STANDARD.encode(s);
        let ok = |v: Value| assert_eq!(v["status"], "ok", "{v}");
        ok(chunk(
            &json!({"upload_id": id, "offset": 0, "data": b64(b"hello ")}),
        ));
        ok(chunk(
            &json!({"upload_id": id, "offset": 6, "data": b64(b"world")}),
        ));
        let cmd = json!({"action": "x", "upload": {"id": id, "size": 11}});
        let path = path_for(&cmd).expect("a complete file");
        assert_eq!(std::fs::read(&path).unwrap(), b"hello world");
        // A size that doesn't match is not a file to act on, and since no
        // action will be handed it, it is removed rather than left for good.
        assert!(path_for(&json!({"upload": {"id": id, "size": 12}})).is_none());
        assert!(!path.exists(), "an incomplete upload is removed");
        assert_eq!(
            chunk(&json!({"upload_id": "../x", "offset": 0, "data": ""}))["status"],
            "error"
        );
    }

    /// An upload whose action never ran (a piece failed on the way, or the
    /// plugin restarted) used to stay in the temporary folder until the
    /// machine restarted.
    #[test]
    fn an_upload_left_behind_is_removed_and_a_fresh_one_and_other_files_are_not() {
        let dir = std::env::temp_dir().join(format!("hc-upload-test-dir-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let upload = dir.join(format!("{PREFIX}abc"));
        let other = dir.join("something-else");
        std::fs::write(&upload, b"x").unwrap();
        std::fs::write(&other, b"x").unwrap();
        remove_abandoned(&dir, Duration::from_secs(3600));
        assert!(upload.exists(), "one just written is still on its way");
        remove_abandoned(&dir, Duration::ZERO);
        assert!(!upload.exists(), "one left behind is removed");
        assert!(other.exists(), "a file that is not an upload is left alone");
        std::fs::remove_dir_all(&dir).unwrap();
    }

    /// A piece claiming to go past the end of anything is too large, not a
    /// sum that overflows.
    #[test]
    fn a_piece_at_a_huge_offset_is_too_large() {
        let id = format!("huge{}", std::process::id());
        let v = chunk(&json!({"upload_id": id, "offset": u64::MAX, "data": "AA=="}));
        assert_eq!(v["error"], "the file is too large", "{v}");
    }
}
