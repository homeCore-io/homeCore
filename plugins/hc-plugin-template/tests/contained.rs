//! This plugin, built as it ships, running contained: kept to its own folder
//! by homeCore's sandbox, with the short environment a contained plugin gets.
//!
//! A plugin from outside homeCore's own registry runs this way, so what the
//! SDK does for every plugin has to work there: logs, the device list it
//! keeps beside its settings, saving settings in place, finding a machine by
//! name, and loading the certificates to trust. Run it for the target the
//! releases are built for too:
//!
//! ```text
//! cargo nextest run -p hc-plugin-template --target x86_64-unknown-linux-musl
//! ```
//!
//! No homeCore and no broker are needed: the plugin is pointed at a port
//! nothing listens on, and the test reads what it wrote before it gave up.
#![cfg(target_os = "linux")]

use std::io::Read;
use std::net::ToSocketAddrs;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

use hc_sandbox::{plugin_policy, probe, scrub_env, tmp_dir, PluginPlaces, Support};

const HELPER: &str = "HC_TEMPLATE_CONTAINED_HELPER";
const ID: &str = "plugin.template";

/// An installed plugin's folder, as homeCore lays it out:
/// `plugins/<id>/<version>/` for the program and `plugins/<id>/data/` for
/// everything it reads and writes, settings in `data/config/<id>.toml`.
struct Installed {
    _dir: tempfile::TempDir,
    data: PathBuf,
    config: PathBuf,
    /// `plugins/<id>/<version>/`: the program and its `ui/`.
    version: PathBuf,
    /// A file of homeCore's that a plugin must not reach.
    secret: PathBuf,
}

fn installed(broker_host: &str) -> Installed {
    let dir = tempfile::tempdir().unwrap();
    let home = dir.path().canonicalize().unwrap();
    let data = home.join("plugins").join(ID).join("data");
    let config = data.join("config").join(format!("{ID}.toml"));
    std::fs::create_dir_all(config.parent().unwrap()).unwrap();
    std::fs::create_dir_all(tmp_dir(&data)).unwrap();
    let version = home.join("plugins").join(ID).join("0.0.0");
    std::fs::create_dir_all(&version).unwrap();
    std::fs::write(
        &config,
        format!(
            "[homecore]\nbroker_host = \"{broker_host}\"\nbroker_port = 1\n\
             plugin_id = \"{ID}\"\npassword = \"x\"\n\n\
             [[template.devices]]\nid = \"light_1\"\nname = \"Template Light\"\n"
        ),
    )
    .unwrap();
    let secret = home.join("config").join("homecore.toml");
    std::fs::create_dir_all(secret.parent().unwrap()).unwrap();
    std::fs::write(&secret, "jwt_secret = \"core's own\"\n").unwrap();
    Installed {
        _dir: dir,
        data,
        config,
        version,
        secret,
    }
}

/// `program` set up to run as homeCore runs a contained plugin, or `None`
/// (said aloud) on a machine that cannot contain a process. A program in the
/// plugin's version folder gets that folder, as an installed plugin does; one
/// anywhere else gets only its own file.
fn contained(program: &Path, at: &Installed) -> Option<Command> {
    let installed = program.starts_with(&at.version);
    if let Support::Unsupported(why) = probe() {
        eprintln!("SKIPPED: this machine cannot contain a process: {why}");
        return None;
    }
    let sandbox = plugin_policy(&PluginPlaces {
        config: at.config.clone(),
        program: (!installed).then(|| program.to_path_buf()),
        program_dirs: if installed {
            vec![at.version.clone()]
        } else {
            Vec::new()
        },
        runtime_dirs: Vec::new(),
        data_dir: at.data.clone(),
        listen: Vec::new(),
        devices: Vec::new(),
    })
    .prepare()
    .expect("the policy could not be made");
    assert!(sandbox.applied().files);
    let mut command = Command::new(program);
    scrub_env(&mut command, &at.data);
    sandbox.confine(&mut command);
    Some(command)
}

fn files_in(dir: &Path) -> Vec<String> {
    let mut names: Vec<String> = std::fs::read_dir(dir)
        .map(|rd| {
            rd.flatten()
                .map(|e| e.file_name().to_string_lossy().into_owned())
                .collect()
        })
        .unwrap_or_default();
    names.sort();
    names
}

/// The plugin itself, installed as homeCore installs it (its program and its
/// `ui/` in its version folder): it loads its settings, takes the lock beside
/// them, writes its device list beside them, reads its screens, resolves the
/// broker's name and tries to connect. It fails only at the connection, which
/// is refused.
///
/// Run from `target/` instead, the plugin would look for its screens in the
/// source tree (`ui/dist`, when built), which no installed plugin does and
/// containment rightly refuses.
#[test]
fn the_plugin_runs_contained_up_to_the_broker() {
    // By name, so the resolver's files are read (`/etc/hosts`, `resolv.conf`).
    let at = installed("localhost");
    let program = at.version.join("hc-plugin-template");
    std::fs::copy(env!("CARGO_BIN_EXE_hc-plugin-template"), &program).unwrap();
    let ui = at.version.join("ui");
    std::fs::create_dir_all(&ui).unwrap();
    std::fs::write(
        ui.join("manifest.json"),
        r#"{"host_api":1,"entry":"index.js","slots":[{"slot":"plugin.page","element":"hc-template-page"}]}"#,
    )
    .unwrap();
    std::fs::write(ui.join("index.js"), "export {};\n").unwrap();
    let Some(mut command) = contained(&program, &at) else {
        return;
    };
    std::env::set_var("HC_TEMPLATE_TEST_TOKEN", "not-for-plugins");
    let mut child = command
        .arg(&at.config)
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .expect("the contained plugin did not start");
    let snapshot = at
        .config
        .with_file_name(format!(".published-device-ids.{ID}.json"));
    let t = Instant::now();
    while !snapshot.exists() && t.elapsed() < Duration::from_secs(20) {
        assert!(
            child.try_wait().unwrap().is_none(),
            "the plugin stopped before it wrote its device list"
        );
        std::thread::sleep(Duration::from_millis(50));
    }
    // Long enough for one refused connection to be logged.
    std::thread::sleep(Duration::from_millis(500));
    let still_running = child.try_wait().unwrap().is_none();
    child.kill().unwrap();
    child.wait().unwrap();
    let mut said = String::new();
    // Killed, so both pipes are closed and neither read can wait.
    child
        .stdout
        .take()
        .unwrap()
        .read_to_string(&mut said)
        .unwrap();
    child
        .stderr
        .take()
        .unwrap()
        .read_to_string(&mut said)
        .unwrap();

    assert!(still_running, "it stopped by itself:\n{said}");
    assert!(snapshot.is_file(), "no device list was written:\n{said}");
    assert!(
        said.contains("offers its own screens"),
        "it did not read the screens beside its program:\n{said}"
    );
    assert!(
        said.contains("Connection refused"),
        "it did not get as far as the broker:\n{said}"
    );
    for bad in ["panicked", "Permission denied", "os error 13"] {
        assert!(!said.contains(bad), "{bad}:\n{said}");
    }
    assert!(!said.contains("not-for-plugins"));
    // Everything it wrote is in its own folder.
    let beside = files_in(at.config.parent().unwrap());
    assert!(
        beside.contains(&format!("{ID}.toml")) && beside.len() >= 2,
        "{beside:?}"
    );
}

/// What the SDK and a plugin's libraries do at start, tried one by one in a
/// contained process (this test program, started again): the log file the
/// SDK opens two folders up from the settings (it panics if it cannot),
/// saving the settings in place, a name looked up, and the certificates to
/// trust loaded. And what must not work: reading homeCore's own settings.
#[test]
fn what_a_plugin_does_at_start_works_contained() {
    let at = installed("localhost");
    let program = std::env::current_exe().unwrap();
    let Some(mut command) = contained(&program, &at) else {
        return;
    };
    std::env::set_var("HC_TEMPLATE_TEST_TOKEN", "not-for-plugins");
    let out = command
        .args(["--exact", "helper", "--nocapture"])
        .env(HELPER, &at.config)
        .env("HC_TEMPLATE_SECRET_FILE", &at.secret)
        .output()
        .expect("the contained helper did not start");
    let said = format!(
        "{}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    assert!(out.status.success(), "the helper failed:\n{said}");
    let results = std::fs::read_to_string(at.data.join("results.txt"))
        .unwrap_or_else(|e| panic!("no results ({e}):\n{said}"));
    let got = |what: &str| {
        results
            .lines()
            .find_map(|l| l.strip_prefix(&format!("{what}=")))
            .unwrap_or_else(|| panic!("no {what} in:\n{results}"))
            .to_string()
    };
    assert_eq!(got("log_opened"), "yes", "{results}");
    assert_eq!(got("settings_saved"), "ok", "{results}");
    assert_eq!(got("name_resolved"), "ok", "{results}");
    assert_eq!(got("core_settings"), "denied", "{results}");
    assert_eq!(got("token_in_env"), "no", "{results}");
    assert_eq!(got("tmp_write"), "ok", "{results}");
    let certs: usize = got("certificates").parse().unwrap();
    eprintln!("certificates loaded while contained: {certs}");
    if certs == 0 {
        // A machine with no certificate source has none to load; one that
        // has them and could not read them is the failure.
        assert_eq!(got("certificate_errors"), "0", "{results}");
        eprintln!("NOTE: this machine has no system certificates to load");
    }
    // The SDK's log file: in `data/logs`, named for the plugin's program.
    let logs = files_in(&at.data.join("logs"));
    assert!(
        logs.iter().any(|n| n.starts_with("hc-template-test")),
        "no log file in data/logs: {logs:?}\n{said}"
    );
    let log = std::fs::read_to_string(at.data.join("logs").join("hc-template-test.log")).unwrap();
    assert!(log.contains("a line from a contained plugin"), "{log}");
}

/// Not a test of its own: the contained process of the test above.
#[test]
fn helper() {
    let Some(config) = std::env::var_os(HELPER).map(PathBuf::from) else {
        return;
    };
    let data = PathBuf::from(std::env::var_os(hc_sandbox::DATA_DIR_ENV).unwrap());
    let mut got: Vec<String> = Vec::new();
    let outcome = |r: std::io::Result<()>| match r {
        Ok(()) => "ok".to_string(),
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => "denied".to_string(),
        Err(e) => format!("error: {e}"),
    };

    // 1. The SDK's logging, exactly as a plugin starts it. It panics when
    //    the log file cannot be opened.
    let (guard, _level, _forward) = plugin_sdk_rs::logging::init_logging(
        config.to_str().unwrap(),
        "hc-template-test",
        "info",
        &plugin_sdk_rs::logging::LoggingConfig::default(),
    );
    tracing::info!("a line from a contained plugin");
    drop(guard);
    got.push("log_opened=yes".into());

    // 2. Settings saved in place, the way every writer of them does: a
    //    temporary file beside them, renamed over them.
    let saved = (|| {
        let text = std::fs::read_to_string(&config)?;
        let tmp = config.with_file_name(format!(".{ID}.toml.tmp.{}.1", std::process::id()));
        std::fs::write(&tmp, format!("{text}\n# saved\n"))?;
        std::fs::rename(&tmp, &config)
    })();
    got.push(format!("settings_saved={}", outcome(saved)));

    // 3. A machine found by name.
    let resolved = ("localhost", 1)
        .to_socket_addrs()
        .and_then(|mut a| a.next().ok_or_else(|| std::io::Error::other("no address")))
        .map(|_| ());
    got.push(format!("name_resolved={}", outcome(resolved)));

    // 4. The certificates to trust.
    let certs = rustls_native_certs::load_native_certs();
    got.push(format!("certificates={}", certs.certs.len()));
    got.push(format!("certificate_errors={}", certs.errors.len()));

    // 5. Its temporary folder.
    let tmp = std::env::temp_dir().join("scratch");
    got.push(format!(
        "tmp_write={}",
        outcome(std::fs::write(&tmp, "x").and_then(|()| {
            if tmp.starts_with(&data) {
                Ok(())
            } else {
                Err(std::io::Error::other("the temporary folder is not its own"))
            }
        }))
    ));

    // 6. What it must not have.
    let secret = PathBuf::from(std::env::var_os("HC_TEMPLATE_SECRET_FILE").unwrap());
    got.push(format!(
        "core_settings={}",
        outcome(std::fs::read(&secret).map(|_| ()))
    ));
    got.push(format!(
        "token_in_env={}",
        if std::env::var_os("HC_TEMPLATE_TEST_TOKEN").is_some() {
            "yes"
        } else {
            "no"
        }
    ));
    std::fs::write(data.join("results.txt"), got.join("\n")).unwrap();
}
