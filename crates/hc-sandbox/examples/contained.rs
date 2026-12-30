//! Run a program the way homeCore runs a contained plugin, to see what it
//! can reach before packaging it.
//!
//! ```text
//! cargo run -p hc-sandbox --example contained -- \
//!     --data ./data --program-dir ./dist --config ./config.toml \
//!     --listen 8123 --device /dev/ttyUSB0 -- ./dist/my-plugin ./config.toml
//! ```
//!
//! `--runtime-dir` adds a folder to read and run from (an interpreter).

use std::path::PathBuf;
use std::process::{Command, ExitCode};

use hc_sandbox::{plugin_policy, tmp_dir, PluginPlaces};

fn main() -> ExitCode {
    let mut places = PluginPlaces::default();
    let mut args = std::env::args().skip(1);
    let mut program = Vec::new();
    while let Some(a) = args.next() {
        let mut value = || args.next().unwrap_or_else(|| panic!("{a} needs a value"));
        match a.as_str() {
            "--data" => places.data_dir = absolute(value()),
            "--config" => places.config = absolute(value()),
            "--program-dir" => places.program_dirs.push(absolute(value())),
            "--runtime-dir" => places.runtime_dirs.push(absolute(value())),
            "--device" => places.devices.push(PathBuf::from(value())),
            "--listen" => places.listen.push(value().parse().expect("a port number")),
            "--" => {
                program = args.collect();
                break;
            }
            other => {
                eprintln!("unknown option {other}");
                return ExitCode::from(2);
            }
        }
    }
    let Some((exe, rest)) = program.split_first() else {
        eprintln!("usage: contained [--data DIR] [--config FILE] [--program-dir DIR] [--runtime-dir DIR] [--listen PORT] [--device PATH] -- PROGRAM [ARGS]");
        return ExitCode::from(2);
    };
    let tmp = tmp_dir(&places.data_dir);
    if !places.data_dir.as_os_str().is_empty() {
        if let Err(e) = std::fs::create_dir_all(&tmp) {
            eprintln!("could not make {}: {e}", tmp.display());
            return ExitCode::FAILURE;
        }
    }
    let sandbox = match plugin_policy(&places).prepare() {
        Ok(s) => s,
        Err(e) => {
            eprintln!("cannot contain: {e}");
            return ExitCode::FAILURE;
        }
    };
    let applied = sandbox.applied();
    eprintln!(
        "contained (Landlock {}): files {}, listening {}, scoped {}",
        applied.abi, applied.files, applied.listening, applied.scoped
    );
    for note in &applied.notes {
        eprintln!("  {note}");
    }
    let mut command = Command::new(exe);
    // The environment a contained plugin gets, and no more of this one.
    hc_sandbox::scrub_env(&mut command, &places.data_dir);
    command.args(rest);
    sandbox.confine(&mut command);
    match command.status() {
        Ok(s) => ExitCode::from(s.code().unwrap_or(1) as u8),
        Err(e) => {
            eprintln!("could not start {exe}: {e}");
            ExitCode::FAILURE
        }
    }
}

fn absolute(p: String) -> PathBuf {
    std::path::absolute(&p).unwrap_or_else(|_| PathBuf::from(p))
}
