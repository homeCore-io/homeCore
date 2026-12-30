//! `POST /system/restore` streams its upload to a file: a large archive must
//! not be held in memory. Its own test binary (its own process), so the peak
//! memory it reads is this test's alone.

use std::io::{Read, Write};
use std::path::Path;

use axum::body::{Body, Bytes};
use axum::extract::{Query, State};
use axum::http::StatusCode;
use hc_api::auth_middleware::AuthUser;
use hc_api::backup::{restore_handler, write_backup_file, BackupPaths, RestoreQuery};

fn peak_rss_kib() -> u64 {
    std::fs::read_to_string("/proc/self/status")
        .unwrap()
        .lines()
        .find_map(|l| l.strip_prefix("VmHWM:"))
        .and_then(|v| v.trim().trim_end_matches("kB").trim().parse().ok())
        .expect("VmHWM in /proc/self/status")
}

fn paths(dir: &Path) -> BackupPaths {
    std::fs::create_dir_all(dir.join("config")).unwrap();
    std::fs::create_dir_all(dir.join("rules")).unwrap();
    BackupPaths {
        state_db_path: dir.join("state.redb"),
        state_db: None,
        history_db_path: dir.join("history.db"),
        with_history: true,
        config_path: dir.join("config/homecore.toml"),
        config_dir: dir.join("config"),
        rules_dir: dir.join("rules"),
        plugin_configs: Vec::new(),
        plugins_store: None,
        profiles_dir: None,
        calendars_dir: None,
        kept: None,
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_large_uploaded_restore_stays_out_of_memory() {
    const MIB: usize = 1024 * 1024;
    const SIZE_MIB: usize = 80;
    let src = tempfile::tempdir().unwrap();
    let src_paths = paths(src.path());
    // The state database is a real one, and small: a restore opens the one
    // it is given before putting it in place. The history is the large file.
    {
        let db = redb::Database::create(&src_paths.state_db_path).unwrap();
        let w = db.begin_write().unwrap();
        w.open_table(redb::TableDefinition::<&str, &str>::new("mark"))
            .unwrap()
            .insert("mark", "here")
            .unwrap();
        w.commit().unwrap();
    }
    {
        // Noise, so the archive is as large as the file.
        let mut f = std::fs::File::create(&src_paths.history_db_path).unwrap();
        let mut chunk = vec![0u8; MIB];
        let mut x: u64 = 0x9E37_79B9_7F4A_7C15;
        for _ in 0..SIZE_MIB {
            for w in chunk.chunks_mut(8) {
                x ^= x << 13;
                x ^= x >> 7;
                x ^= x << 17;
                w.copy_from_slice(&x.to_le_bytes());
            }
            f.write_all(&chunk).unwrap();
        }
    }
    let archive = src.path().join("upload.zip");
    write_backup_file(&src_paths, &archive).unwrap();

    let dst = tempfile::tempdir().unwrap();
    let dst_paths = paths(dst.path());
    let store = hc_state::StateStore::open(
        &dst.path().join("live.redb").to_string_lossy(),
        &dst.path().join("live-history.db").to_string_lossy(),
    )
    .await
    .unwrap();
    let state = hc_api::AppState::new(hc_api::AppStateParams::new(
        store,
        hc_core::EventBus::new(16),
        hc_auth::JwtService::new_hs256(b"unit-test-secret-32-bytes-minimum!", 24),
    ))
    .with_backup_paths(dst_paths.clone());
    let uid = uuid::Uuid::new_v4();
    let admin = hc_auth::Claims {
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
    };

    // The body, read from the file 256 KiB at a time as a client sends it.
    let (tx, rx) = tokio::sync::mpsc::channel::<std::io::Result<Bytes>>(4);
    let reader = std::thread::spawn(move || {
        let mut f = std::fs::File::open(&archive).unwrap();
        let mut buf = vec![0u8; 256 * 1024];
        loop {
            let n = f.read(&mut buf).unwrap();
            if n == 0 {
                break;
            }
            tx.blocking_send(Ok(Bytes::copy_from_slice(&buf[..n])))
                .unwrap();
        }
    });
    let body = Body::from_stream(tokio_stream::wrappers::ReceiverStream::new(rx));

    let before = peak_rss_kib();
    let r = restore_handler(
        State(state),
        AuthUser(admin),
        Query(RestoreQuery { check: false }),
        axum::http::HeaderMap::new(),
        body,
    )
    .await;
    reader.join().unwrap();
    assert_eq!(r.status(), StatusCode::OK);
    assert!(
        std::fs::metadata(dst_paths.pending()).unwrap().len() > (SIZE_MIB * MIB) as u64,
        "staged"
    );
    let grew_mib = (peak_rss_kib() - before) / 1024;
    assert!(
        grew_mib < 40,
        "an {SIZE_MIB} MiB upload raised peak memory by {grew_mib} MiB"
    );
}
