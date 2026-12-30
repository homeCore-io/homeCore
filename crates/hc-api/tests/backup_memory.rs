//! A backup and its restore stream their files: a large history must not be
//! read into memory whole. This is its own test binary (its own process) so
//! the peak memory it reads isn't anyone else's.

use std::io::Write;
use std::path::Path;

use hc_api::backup::{apply_pending, write_backup_file, BackupPaths};

/// Peak resident memory of this process so far, in KiB.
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

#[test]
fn a_large_backup_and_its_restore_stay_out_of_memory() {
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
        // Written a piece at a time, so writing it doesn't raise the peak;
        // noise, so the archive is as large as the file (a database that
        // compresses well would hide an archive held in memory).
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
    let before = peak_rss_kib();

    let dst = tempfile::tempdir().unwrap();
    let dst_paths = paths(dst.path());
    let archive = dst_paths.pending();
    write_backup_file(&src_paths, &archive).unwrap();
    let done = apply_pending(&dst_paths).expect("staged").unwrap();
    assert!(done["restored"]
        .as_array()
        .unwrap()
        .iter()
        .any(|n| n == "history.db"));
    assert_eq!(
        std::fs::metadata(&dst_paths.history_db_path).unwrap().len(),
        (SIZE_MIB * MIB) as u64
    );

    let grew_mib = (peak_rss_kib() - before) / 1024;
    assert!(
        grew_mib < 40,
        "a {SIZE_MIB} MiB backup and restore raised peak memory by {grew_mib} MiB"
    );
}
