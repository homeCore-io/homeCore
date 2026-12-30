//! A real child process under a policy, and what it can and cannot do.
//!
//! The child is this test program started again (`helper`, below), since a
//! test machine may have no shell or tools at fixed paths. It tries each
//! thing and writes what happened into its own folder, which the test reads.
#![cfg(target_os = "linux")]

use std::collections::BTreeMap;
use std::io::Write;
use std::net::{TcpListener, TcpStream, UdpSocket};
use std::path::{Path, PathBuf};
use std::process::Command;

use hc_sandbox::{probe, system_policy, Support};

const MODE: &str = "HC_SANDBOX_HELPER";

fn env_path(name: &str) -> PathBuf {
    PathBuf::from(std::env::var_os(name).unwrap_or_else(|| panic!("{name} is not set")))
}

fn env_port(name: &str) -> u16 {
    std::env::var(name)
        .unwrap_or_else(|_| panic!("{name} is not set"))
        .parse()
        .unwrap()
}

fn outcome<T>(r: std::io::Result<T>) -> String {
    match r {
        Ok(_) => "allowed".into(),
        Err(e) if e.kind() == std::io::ErrorKind::PermissionDenied => "denied".into(),
        Err(e) => format!("error: {e}"),
    }
}

/// Not a test of its own: the confined child, when started as one.
#[test]
fn helper() {
    let Ok(mode) = std::env::var(MODE) else {
        return;
    };
    let own = env_path("HC_OWN");
    let other = env_path("HC_OTHER");
    let mut got: Vec<(String, String)> = Vec::new();
    let mut say = |what: &str, how: String| got.push((what.to_string(), how));

    if mode == "grandchild" {
        // Started by the confined child: still confined.
        say(
            "grandchild_read_outside",
            outcome(std::fs::read(other.join("secret.txt"))),
        );
        say(
            "grandchild_write_own",
            outcome(std::fs::write(own.join("grandchild.txt"), "x")),
        );
        write_results(&own.join("grandchild-results.txt"), &got);
        return;
    }

    say(
        "read_outside",
        outcome(std::fs::read(other.join("secret.txt"))),
    );
    say("list_outside", outcome(std::fs::read_dir(&other)));
    say("list_root", outcome(std::fs::read_dir("/")));
    say(
        "write_own",
        outcome(std::fs::write(own.join("mine.txt"), "x")),
    );
    say(
        "rename_own",
        outcome(std::fs::rename(own.join("mine.txt"), own.join("moved.txt"))),
    );
    say("mkdir_own", outcome(std::fs::create_dir(own.join("sub"))));
    say(
        "write_outside",
        outcome(std::fs::write(other.join("planted.txt"), "x")),
    );
    say(
        "write_tmp",
        outcome(std::fs::write(
            std::env::temp_dir().join(format!("hc-sandbox-escape-{}", std::process::id())),
            "x",
        )),
    );
    say("read_config", outcome(std::fs::read(env_path("HC_CONFIG"))));
    say(
        "write_config",
        outcome(
            std::fs::OpenOptions::new()
                .write(true)
                .truncate(true)
                .open(env_path("HC_CONFIG"))
                .and_then(|mut f| f.write_all(b"saved = true\n")),
        ),
    );
    say(
        "read_config_sibling",
        outcome(std::fs::read(
            env_path("HC_CONFIG").with_file_name("sibling.toml"),
        )),
    );
    say("write_dev_null", outcome(std::fs::write("/dev/null", "x")));

    // Its own program again, which finds itself still confined.
    let me = std::env::current_exe().unwrap();
    say(
        "exec_own_program",
        outcome(
            Command::new(&me)
                .args(["--exact", "helper", "--nocapture"])
                .env(MODE, "grandchild")
                .status()
                .and_then(|s| {
                    if s.success() {
                        Ok(())
                    } else {
                        Err(std::io::Error::other(format!("it ended with {s}")))
                    }
                }),
        ),
    );
    // A program outside its program folder, and one it wrote itself.
    say(
        "exec_outside",
        outcome(Command::new(other.join("program")).arg("--list").output()),
    );
    let copied = own.join("program");
    say("copy_program_in", outcome(std::fs::copy(&me, &copied)));
    say(
        "exec_what_it_wrote",
        outcome(Command::new(&copied).arg("--list").output()),
    );

    say(
        "listen_declared",
        outcome(TcpListener::bind((
            "127.0.0.1",
            env_port("HC_PORT_DECLARED"),
        ))),
    );
    say(
        "listen_undeclared",
        outcome(TcpListener::bind((
            "127.0.0.1",
            env_port("HC_PORT_UNDECLARED"),
        ))),
    );
    say(
        "listen_any_free_port",
        outcome(TcpListener::bind(("127.0.0.1", 0))),
    );
    say(
        "connect",
        outcome(TcpStream::connect((
            "127.0.0.1",
            env_port("HC_PORT_CONNECT"),
        ))),
    );
    say(
        "udp",
        outcome(UdpSocket::bind(("127.0.0.1", 0)).and_then(|s| s.send_to(b"x", ("127.0.0.1", 9)))),
    );
    // Signal 0 only asks whether it may signal the process that started it.
    // SAFETY: `kill` with signal 0 sends nothing.
    let r = unsafe { libc_kill(std::os::unix::process::parent_id() as i32, 0) };
    say(
        "signal_outside",
        if r == 0 {
            "allowed".into()
        } else {
            outcome::<()>(Err(std::io::Error::last_os_error()))
        },
    );

    write_results(&own.join("results.txt"), &got);
}

extern "C" {
    #[link_name = "kill"]
    fn libc_kill(pid: i32, sig: i32) -> i32;
}

fn write_results(to: &Path, got: &[(String, String)]) {
    let text: String = got.iter().map(|(k, v)| format!("{k}={v}\n")).collect();
    std::fs::write(to, text).expect("the child could not write its results in its own folder");
}

fn read_results(from: &Path) -> BTreeMap<String, String> {
    std::fs::read_to_string(from)
        .unwrap_or_else(|e| panic!("no results at {}: {e}", from.display()))
        .lines()
        .filter_map(|l| l.split_once('='))
        .map(|(k, v)| (k.to_string(), v.to_string()))
        .collect()
}

struct Run {
    results: BTreeMap<String, String>,
    grandchild: BTreeMap<String, String>,
    applied: hc_sandbox::Applied,
    other: PathBuf,
    config: PathBuf,
    _dirs: tempfile::TempDir,
}

/// Start the helper under a plugin-like policy on `support` and collect what
/// it found. `None` when this machine cannot confine at all.
fn run_confined(support: &Support) -> Option<Run> {
    if let Support::Unsupported(why) = probe() {
        eprintln!("SKIPPED: this machine cannot confine a process: {why}");
        return None;
    }
    let dirs = tempfile::tempdir().unwrap();
    let own = dirs.path().join("own");
    let other = dirs.path().join("other");
    let configs = dirs.path().join("configs");
    for d in [&own, &other, &configs] {
        std::fs::create_dir_all(d).unwrap();
    }
    std::fs::write(other.join("secret.txt"), "secret").unwrap();
    let config = configs.join("mine.toml");
    std::fs::write(&config, "a = 1\n").unwrap();
    std::fs::write(configs.join("sibling.toml"), "password = \"x\"\n").unwrap();
    let me = std::env::current_exe().unwrap();
    std::fs::copy(&me, other.join("program")).unwrap();

    // Two free ports, one of which the policy declares, and one being
    // listened on for the child to connect to.
    let free = |n: &TcpListener| n.local_addr().unwrap().port();
    let (a, b) = (
        TcpListener::bind("127.0.0.1:0").unwrap(),
        TcpListener::bind("127.0.0.1:0").unwrap(),
    );
    let (declared, undeclared) = (free(&a), free(&b));
    drop((a, b));
    let server = TcpListener::bind("127.0.0.1:0").unwrap();

    let mut policy = system_policy();
    policy.read_write.push(own.clone());
    policy.read_write.push(config.clone());
    policy.read_execute.push(me.parent().unwrap().to_path_buf());
    // Not there on purpose: left out with a note, not an error.
    policy.read_only.push(dirs.path().join("not-there"));
    policy.listen = vec![declared];
    let sandbox = policy.prepare_on(support).expect("rules could not be made");

    let mut command = Command::new(&me);
    command
        .args(["--exact", "helper", "--nocapture"])
        .env(MODE, "child")
        .env("HC_OWN", &own)
        .env("HC_OTHER", &other)
        .env("HC_CONFIG", &config)
        .env("HC_PORT_DECLARED", declared.to_string())
        .env("HC_PORT_UNDECLARED", undeclared.to_string())
        .env("HC_PORT_CONNECT", free(&server).to_string());
    sandbox.confine(&mut command);
    let out = command.output().expect("the confined child did not start");
    assert!(
        out.status.success(),
        "the confined child failed: {}\n{}",
        String::from_utf8_lossy(&out.stdout),
        String::from_utf8_lossy(&out.stderr)
    );
    Some(Run {
        results: read_results(&own.join("results.txt")),
        grandchild: read_results(&own.join("grandchild-results.txt")),
        applied: sandbox.applied().clone(),
        other,
        config,
        _dirs: dirs,
    })
}

fn expect(results: &BTreeMap<String, String>, what: &str, how: &str) {
    assert_eq!(
        results.get(what).map(String::as_str),
        Some(how),
        "{what}: all results {results:#?}"
    );
}

#[test]
fn a_confined_child_keeps_to_its_own_folder() {
    let Some(run) = run_confined(&probe()) else {
        return;
    };
    let r = &run.results;
    assert!(run.applied.files);
    expect(r, "read_outside", "denied");
    expect(r, "list_outside", "denied");
    expect(r, "list_root", "denied");
    expect(r, "write_own", "allowed");
    expect(r, "rename_own", "allowed");
    expect(r, "mkdir_own", "allowed");
    expect(r, "write_outside", "denied");
    expect(r, "write_tmp", "denied");
    expect(r, "write_dev_null", "allowed");
    assert!(
        !run.other.join("planted.txt").exists(),
        "a file was written outside its folder"
    );
    // A path that is not there is a note, not a failure.
    assert!(
        run.applied.notes.iter().any(|n| n.contains("not-there")),
        "{:?}",
        run.applied.notes
    );
}

#[test]
fn a_settings_file_is_opened_without_the_folder_it_is_in() {
    let Some(run) = run_confined(&probe()) else {
        return;
    };
    expect(&run.results, "read_config", "allowed");
    expect(&run.results, "write_config", "allowed");
    expect(&run.results, "read_config_sibling", "denied");
    assert_eq!(
        std::fs::read_to_string(&run.config).unwrap(),
        "saved = true\n"
    );
}

#[test]
fn it_runs_its_own_program_and_no_other() {
    let Some(run) = run_confined(&probe()) else {
        return;
    };
    let r = &run.results;
    expect(r, "exec_own_program", "allowed");
    expect(r, "exec_outside", "denied");
    // It may keep a file in its folder, but not run what it wrote there.
    expect(r, "copy_program_in", "allowed");
    expect(r, "exec_what_it_wrote", "denied");
}

#[test]
fn what_it_starts_stays_confined() {
    let Some(run) = run_confined(&probe()) else {
        return;
    };
    expect(&run.grandchild, "grandchild_read_outside", "denied");
    expect(&run.grandchild, "grandchild_write_own", "allowed");
}

#[test]
fn it_listens_only_on_declared_ports_and_connects_anywhere() {
    let Some(run) = run_confined(&probe()) else {
        return;
    };
    let r = &run.results;
    // Connecting and UDP are never limited.
    expect(r, "connect", "allowed");
    expect(r, "udp", "allowed");
    if !run.applied.listening {
        eprintln!("SKIPPED: this kernel's Landlock has no TCP rules (Linux 6.7)");
        expect(r, "listen_undeclared", "allowed");
        return;
    }
    expect(r, "listen_declared", "allowed");
    expect(r, "listen_undeclared", "denied");
    // "Any free port" is a port too, and was not declared.
    expect(r, "listen_any_free_port", "denied");
}

#[test]
fn it_cannot_signal_a_process_outside_itself() {
    let Some(run) = run_confined(&probe()) else {
        return;
    };
    if !run.applied.scoped {
        eprintln!("SKIPPED: this kernel's Landlock has no scopes (Linux 6.12)");
        return;
    }
    expect(&run.results, "signal_outside", "denied");
}

/// On a kernel from before TCP rules, files are still limited and the report
/// says listening is not: here by making the rules as that kernel would.
#[test]
fn an_older_kernel_limits_files_and_says_listening_is_open() {
    let Some(run) = run_confined(&Support::Landlock { abi: 3 }) else {
        return;
    };
    assert!(run.applied.files);
    assert!(!run.applied.listening);
    assert!(!run.applied.scoped);
    assert!(
        run.applied
            .notes
            .iter()
            .any(|n| n.contains("listening is not limited")),
        "{:?}",
        run.applied.notes
    );
    expect(&run.results, "read_outside", "denied");
    expect(&run.results, "write_own", "allowed");
    expect(&run.results, "listen_undeclared", "allowed");
}

/// The first Landlock (Linux 5.13) has fewer rights; the rules must still be
/// accepted and hold.
#[test]
fn the_first_landlock_still_limits_files() {
    let Some(run) = run_confined(&Support::Landlock { abi: 1 }) else {
        return;
    };
    expect(&run.results, "read_outside", "denied");
    expect(&run.results, "write_outside", "denied");
    expect(&run.results, "write_own", "allowed");
    expect(&run.results, "exec_own_program", "allowed");
}
