//! What the machine homeCore runs on has left: memory homeCore is using, with
//! a day of it kept so a trend can be drawn, room on the disk its data lives
//! on, the address other things on the network reach it at, and whether a
//! port is free to listen on. For the app's System, Data and Configuration
//! pages; all of it is read, none of it is changed.

use std::collections::VecDeque;
use std::net::{IpAddr, SocketAddr, TcpListener, UdpSocket};
use std::path::Path;
use std::sync::{Mutex, OnceLock};
use std::time::Duration;

use chrono::{DateTime, Utc};
use serde::Serialize;

/// How often homeCore's memory is noted, and how many notes are kept: a day.
const SAMPLE_EVERY: Duration = Duration::from_secs(300);
const SAMPLES_KEPT: usize = 288;

#[derive(Clone, Serialize)]
pub struct MemorySample {
    pub at: DateTime<Utc>,
    pub bytes: u64,
}

fn samples() -> &'static Mutex<VecDeque<MemorySample>> {
    static SAMPLES: OnceLock<Mutex<VecDeque<MemorySample>>> = OnceLock::new();
    SAMPLES.get_or_init(|| Mutex::new(VecDeque::with_capacity(SAMPLES_KEPT)))
}

/// Memory homeCore holds right now (its resident set), where the system says.
/// `None` off Linux, or when `/proc` can't be read.
pub fn memory_bytes() -> Option<u64> {
    #[cfg(target_os = "linux")]
    {
        // "VmRSS:    123456 kB"
        let status = std::fs::read_to_string("/proc/self/status").ok()?;
        let kb: u64 = status
            .lines()
            .find_map(|l| l.strip_prefix("VmRSS:"))?
            .split_whitespace()
            .next()?
            .parse()
            .ok()?;
        Some(kb * 1024)
    }
    #[cfg(not(target_os = "linux"))]
    {
        None
    }
}

/// The day's memory notes, oldest first.
pub fn memory_history() -> Vec<MemorySample> {
    samples()
        .lock()
        .map(|s| s.iter().cloned().collect())
        .unwrap_or_default()
}

fn note_memory() {
    let Some(bytes) = memory_bytes() else { return };
    if let Ok(mut s) = samples().lock() {
        if s.len() == SAMPLES_KEPT {
            s.pop_front();
        }
        s.push_back(MemorySample {
            at: Utc::now(),
            bytes,
        });
    }
}

/// Note homeCore's memory now and every five minutes after. Call once at start.
pub fn spawn_sampler() {
    if memory_bytes().is_none() {
        tracing::info!(
            "Memory use is not reported on this system (no /proc/self/status); the app's System \
             page shows none"
        );
        return;
    }
    tokio::spawn(async move {
        let mut tick = tokio::time::interval(SAMPLE_EVERY);
        loop {
            tick.tick().await;
            note_memory();
        }
    });
}

#[derive(Serialize)]
pub struct Disk {
    pub total_bytes: u64,
    /// What homeCore may still write: free space open to an ordinary user.
    pub free_bytes: u64,
}

/// Room on the disk `path` lives on. `None` when the system won't say.
pub fn disk(path: &Path) -> Option<Disk> {
    #[cfg(unix)]
    {
        // The file may not exist yet; its folder does.
        let at = if path.exists() { path } else { path.parent()? };
        match nix::sys::statvfs::statvfs(at) {
            // The counts are u64 on Linux and narrower elsewhere; the casts are for there.
            #[allow(clippy::unnecessary_cast)]
            Ok(v) => {
                let frag = v.fragment_size() as u64;
                Some(Disk {
                    total_bytes: v.blocks() as u64 * frag,
                    free_bytes: v.blocks_available() as u64 * frag,
                })
            }
            Err(e) => {
                tracing::warn!(
                    path = %at.display(),
                    error = %e,
                    "Could not read free disk space for {} ({e}); the system status reports none",
                    at.display()
                );
                None
            }
        }
    }
    #[cfg(not(unix))]
    {
        let _ = path;
        None
    }
}

/// Bytes in the files directly inside `dir` (the kept backups). 0 when it
/// isn't there.
pub fn dir_bytes(dir: &Path) -> u64 {
    std::fs::read_dir(dir)
        .map(|entries| {
            entries
                .flatten()
                .filter_map(|e| e.metadata().ok())
                .filter(|m| m.is_file())
                .map(|m| m.len())
                .sum()
        })
        .unwrap_or(0)
}

/// The address this machine uses to reach the rest of the network: what to
/// type on another device. Nothing is sent; the system is only asked which
/// address it would send from. `None` with no network.
pub fn lan_address() -> Option<IpAddr> {
    let socket = UdpSocket::bind("0.0.0.0:0").ok()?;
    // TEST-NET-1 (RFC 5737): never a real host, and connect() on UDP sends nothing.
    socket.connect("192.0.2.1:9").ok()?;
    let ip = socket.local_addr().ok()?.ip();
    (!ip.is_loopback() && !ip.is_unspecified()).then_some(ip)
}

/// Whether `port` on `host` can be listened on right now. A port homeCore
/// itself holds is not free; the caller knows which those are.
pub fn port_free(host: IpAddr, port: u16) -> Result<(), String> {
    TcpListener::bind(SocketAddr::new(host, port))
        .map(drop)
        .map_err(|e| e.to_string())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_held_port_is_not_free_and_a_released_one_is() {
        let held = TcpListener::bind("127.0.0.1:0").expect("bind");
        let port = held.local_addr().expect("addr").port();
        let host: IpAddr = "127.0.0.1".parse().expect("ip");
        assert!(port_free(host, port).is_err());
        drop(held);
        assert!(port_free(host, port).is_ok());
    }

    #[test]
    fn disk_reports_room_for_a_file_not_yet_made() {
        let dir = std::env::temp_dir();
        let d = disk(&dir.join("not-made-yet.db")).expect("disk");
        assert!(d.total_bytes >= d.free_bytes);
        assert!(d.total_bytes > 0);
    }

    #[test]
    fn dir_bytes_counts_files_and_is_zero_for_a_missing_folder() {
        let dir = std::env::temp_dir().join(format!("hc-host-stats-{}", std::process::id()));
        assert_eq!(dir_bytes(&dir), 0);
        std::fs::create_dir_all(&dir).expect("mkdir");
        std::fs::write(dir.join("a"), [0u8; 10]).expect("write");
        std::fs::write(dir.join("b"), [0u8; 5]).expect("write");
        assert_eq!(dir_bytes(&dir), 15);
        std::fs::remove_dir_all(&dir).expect("cleanup");
    }

    #[test]
    fn memory_notes_keep_only_a_day() {
        if memory_bytes().is_none() {
            return;
        }
        for _ in 0..SAMPLES_KEPT + 5 {
            note_memory();
        }
        assert_eq!(memory_history().len(), SAMPLES_KEPT);
    }
}
