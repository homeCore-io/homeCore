//! Keeps a plugin process to its own folder.
//!
//! A plugin is a program running as homeCore's user: left alone it can read
//! `homecore.toml`, the state database and every other plugin's settings.
//! This crate confines one with [Landlock], the Linux process sandbox that
//! needs no privileges: the rules are made by the program that starts the
//! plugin ([`Policy::prepare`]) and taken on by the plugin's process just
//! before its program runs ([`Sandbox::confine`]). Whatever the plugin starts
//! stays under the same rules, and nothing can lift them.
//!
//! What it limits: which files and folders can be read, written and run, and
//! which TCP ports can be listened on. What it does not: which machines a
//! plugin talks to (device plugins need the network), and UDP.
//!
//! What a kernel can enforce depends on its age, so [`Sandbox::applied`] says
//! exactly what is in force: files from Linux 5.13, listening from 6.7. On a
//! kernel with no Landlock, and on other systems, [`Policy::prepare`] fails
//! with the reason, and the caller decides what to do. It never starts a
//! plugin unconfined by itself.
//!
//! [Landlock]: https://docs.kernel.org/userspace-api/landlock.html

use std::path::{Path, PathBuf};

#[cfg(target_os = "linux")]
mod linux;

/// Whether this machine can confine a process, from [`probe`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Support {
    /// Landlock is there, at this version of its interface.
    Landlock { abi: u32 },
    /// It is not, and why.
    Unsupported(Unsupported),
}

/// Why a process cannot be confined here.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Unsupported {
    /// Landlock is Linux's. macOS and Windows have no equivalent used here.
    NotLinux,
    /// The kernel has no Landlock: older than 5.13, or built without it.
    NoLandlock,
    /// The kernel has Landlock but it is switched off (the `lsm=` boot option).
    Disabled,
    /// The kernel refused to say, with its error: a container's system call
    /// filter that blocks Landlock answers this way.
    Refused(String),
}

impl std::fmt::Display for Unsupported {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::NotLinux => {
                f.write_str("containment needs Linux (Landlock); this system has no equivalent")
            }
            Self::NoLandlock => f.write_str(
                "this machine's Linux kernel has no Landlock (it needs Linux 5.13 or later, \
                 built with Landlock)",
            ),
            Self::Disabled => f.write_str(
                "Landlock is switched off on this machine (it is not in the kernel's `lsm=` \
                 boot option)",
            ),
            Self::Refused(why) => write!(
                f,
                "the kernel refused to set up Landlock ({why}); a container that filters \
                 system calls can cause this"
            ),
        }
    }
}

impl Support {
    /// The Landlock interface version, when there is one.
    pub fn abi(&self) -> Option<u32> {
        match self {
            Self::Landlock { abi } => Some(*abi),
            Self::Unsupported(_) => None,
        }
    }

    /// Whether files and folders can be limited (Linux 5.13).
    pub fn files(&self) -> bool {
        self.abi().is_some_and(|abi| abi >= 1)
    }

    /// Whether listening on TCP ports can be limited (Linux 6.7).
    pub fn listening(&self) -> bool {
        self.abi().is_some_and(|abi| abi >= ABI_TCP)
    }
}

/// The Landlock version that added TCP rules.
pub(crate) const ABI_TCP: u32 = 4;

/// Ask the kernel whether it can confine a process.
pub fn probe() -> Support {
    #[cfg(target_os = "linux")]
    {
        linux::probe()
    }
    #[cfg(not(target_os = "linux"))]
    {
        Support::Unsupported(Unsupported::NotLinux)
    }
}

/// What a confined process may reach. Everything not listed is refused.
///
/// A path that is not there when the rules are made is left out, with a note
/// in [`Applied::notes`]: a policy names what a program might need, and a
/// machine without `/lib64` is not an error.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Policy {
    /// Folders (or files) it may read and change: make, write, rename and
    /// remove files and folders. Not run programs from: list a folder under
    /// [`Self::read_execute`] too for that.
    pub read_write: Vec<PathBuf>,
    /// Folders (or files) it may only read.
    pub read_only: Vec<PathBuf>,
    /// Folders (or files) it may read and run programs from.
    pub read_execute: Vec<PathBuf>,
    /// Device files it may open, read, write and control (`/dev/ttyUSB0`).
    pub devices: Vec<PathBuf>,
    /// TCP ports it may listen on. `0` is "a free port the system picks".
    pub listen: Vec<u16>,
}

/// What is in force for a process confined by a [`Sandbox`], on this kernel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Applied {
    /// The Landlock interface version the rules were made for.
    pub abi: u32,
    /// Files and folders are limited to the policy's.
    pub files: bool,
    /// Listening on TCP ports is limited to the policy's. `false` on a
    /// kernel older than 6.7: the process may then listen on any port.
    pub listening: bool,
    /// The process cannot signal, or reach the private sockets of, programs
    /// outside itself (Linux 6.12).
    pub scoped: bool,
    /// What was left out of the rules and why, one line each.
    pub notes: Vec<String>,
}

/// Why rules could not be made.
#[derive(Debug)]
pub enum Error {
    /// This machine cannot confine a process.
    Unsupported(Unsupported),
    /// The kernel refused a step.
    Os {
        /// The step, as a phrase: "making the rule set".
        what: String,
        source: std::io::Error,
    },
}

impl std::fmt::Display for Error {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Unsupported(why) => why.fmt(f),
            Self::Os { what, source } => write!(f, "{what} failed: {source}"),
        }
    }
}

impl std::error::Error for Error {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            Self::Unsupported(_) => None,
            Self::Os { source, .. } => Some(source),
        }
    }
}

/// Rules made and ready for a process to take on.
///
/// Holds the kernel's rule set open. Keep it until the process has been
/// started; it can confine any number of them.
#[derive(Debug)]
pub struct Sandbox {
    #[cfg(target_os = "linux")]
    rules: std::sync::Arc<std::os::fd::OwnedFd>,
    applied: Applied,
}

impl Policy {
    /// Make the rules for this policy on this machine.
    pub fn prepare(&self) -> Result<Sandbox, Error> {
        self.prepare_on(&probe())
    }

    /// [`Self::prepare`], with what the machine supports given by the caller:
    /// for a caller that already asked, and for tests of a machine that
    /// supports less.
    pub fn prepare_on(&self, support: &Support) -> Result<Sandbox, Error> {
        match support {
            Support::Unsupported(why) => Err(Error::Unsupported(why.clone())),
            #[cfg(target_os = "linux")]
            Support::Landlock { abi } => linux::prepare(self, *abi),
            #[cfg(not(target_os = "linux"))]
            Support::Landlock { .. } => Err(Error::Unsupported(Unsupported::NotLinux)),
        }
    }
}

impl Sandbox {
    /// What is in force for a process this confines.
    pub fn applied(&self) -> &Applied {
        &self.applied
    }

    /// Have the process `command` starts take on the rules before its program
    /// runs. For a `tokio::process::Command`, pass `command.as_std_mut()`.
    ///
    /// The rules are taken on between fork and exec, where only the two
    /// system calls that do it are made. If either fails the program is not
    /// run and starting the command fails with that error: a process is
    /// never left running unconfined.
    pub fn confine(&self, command: &mut std::process::Command) {
        #[cfg(target_os = "linux")]
        linux::confine(&self.rules, command);
        #[cfg(not(target_os = "linux"))]
        let _ = command;
    }
}

// ── A plugin's policy ───────────────────────────────────────────────────────

/// Where a plugin's own things are, as whoever starts it knows them.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PluginPlaces {
    /// Its settings file. Only the file is opened to it, never the folder it
    /// is in: homeCore keeps every plugin's settings in one folder.
    pub config: PathBuf,
    /// Its program file, when the folder it is in is not the plugin's alone
    /// (a plugin set up by hand): only the file is opened, to read and run.
    pub program: Option<PathBuf>,
    /// Folders that are the plugin's alone and hold what it runs: its
    /// installed version, its environment. Read and run, not changed.
    pub program_dirs: Vec<PathBuf>,
    /// Folders shared with other plugins that hold what it runs on: the
    /// interpreter, an engine. Read and run, not changed.
    pub runtime_dirs: Vec<PathBuf>,
    /// The plugin's private folder, to read and change: what it keeps, its
    /// logs, and its temporary files in [`tmp_dir`].
    pub data_dir: PathBuf,
    /// TCP ports its package asks to listen on.
    pub listen: Vec<u16>,
    /// Device files its package asks for.
    pub devices: Vec<PathBuf>,
}

/// The temporary folder inside a plugin's private folder, handed to it as
/// `TMPDIR`: `/tmp` is shared with every program on the machine, so a
/// confined plugin does not get it.
pub fn tmp_dir(data_dir: &Path) -> PathBuf {
    data_dir.join("tmp")
}

/// The environment variable a confined plugin finds its private folder in.
pub const DATA_DIR_ENV: &str = "HOMECORE_PLUGIN_DATA";

/// The variables of homeCore's own environment a contained plugin is
/// started with, when they are set. Every `LC_*` is passed too. Nothing else
/// is: homeCore's environment can hold its secrets (a key, a token, a proxy
/// address with a password in it), and a contained plugin is one that is
/// not trusted with them.
pub const PASSED_ENV: &[&str] = &[
    // Where programs are found: an interpreter, a helper.
    "PATH",
    // The time zone and language.
    "TZ",
    "LANG",
    "LANGUAGE",
    // Where the certificates to trust are, when the machine says so here
    // (NixOS does). Names of files, not secrets.
    "SSL_CERT_FILE",
    "SSL_CERT_DIR",
    "NIX_SSL_CERT_FILE",
];

/// Of `vars`, those a contained plugin is given ([`PASSED_ENV`]).
pub fn passed_env<I>(vars: I) -> Vec<(std::ffi::OsString, std::ffi::OsString)>
where
    I: IntoIterator<Item = (std::ffi::OsString, std::ffi::OsString)>,
{
    vars.into_iter()
        .filter(|(name, _)| {
            name.to_str()
                .is_some_and(|n| PASSED_ENV.contains(&n) || n.starts_with("LC_"))
        })
        .collect()
}

/// Give `command` the environment of a contained plugin and nothing more:
/// [`PASSED_ENV`] from this process, a temporary folder of its own (`TMPDIR`;
/// `/tmp` is everyone's), where its private folder is ([`DATA_DIR_ENV`]),
/// and that folder as `HOME`, so a program that keeps a cache or a history
/// "at home" keeps it there. What the caller sets afterwards is added.
pub fn scrub_env(command: &mut std::process::Command, data_dir: &Path) {
    command.env_clear();
    command.envs(passed_env(std::env::vars_os()));
    command
        .env("TMPDIR", tmp_dir(data_dir))
        .env(DATA_DIR_ENV, data_dir)
        .env("HOME", data_dir);
}

/// The policy for a plugin: its own places, and the least of the system a
/// program needs to run and to reach the network by name.
///
/// Not in it, on purpose: homeCore's own folders, the folder plugin settings
/// are kept in, other plugins' folders, the home directory, `/tmp`, `/proc`
/// and `/sys`.
pub fn plugin_policy(places: &PluginPlaces) -> Policy {
    let mut policy = system_policy();
    // Its settings file is in its own folder, which the folder's rule
    // covers. A program run by hand with settings elsewhere (the `contained`
    // example) gets that one file.
    if !places.config.starts_with(&places.data_dir) {
        policy.read_write.push(places.config.clone());
    }
    policy.read_write.push(places.data_dir.clone());
    policy.read_execute.extend(places.program.iter().cloned());
    policy
        .read_execute
        .extend(places.program_dirs.iter().cloned());
    policy
        .read_execute
        .extend(places.runtime_dirs.iter().cloned());
    policy.devices.extend(places.devices.iter().cloned());
    policy.listen = places.listen.clone();
    policy
}

/// Files a program reads to find machines by name, check a certificate and
/// tell the time of day.
const SYSTEM_READ_ONLY: &[&str] = &[
    "/etc/resolv.conf",
    "/etc/hosts",
    "/etc/nsswitch.conf",
    "/etc/host.conf",
    "/etc/gai.conf",
    "/etc/services",
    "/etc/protocols",
    "/etc/ssl",
    "/etc/pki",
    "/etc/ca-certificates",
    "/etc/localtime",
    "/etc/timezone",
    "/etc/zoneinfo",
    "/etc/ld.so.cache",
    "/etc/ld.so.conf",
    "/etc/ld.so.conf.d",
];

/// Where shared libraries live. Read and run: the kernel opens a program's
/// loader (`ld-linux`, `ld-musl`) to run it, so a program that is not built
/// static cannot start with these only readable.
const SYSTEM_READ_EXECUTE: &[&str] = &["/usr", "/lib", "/lib64", "/nix/store"];

/// Devices every program expects.
const SYSTEM_DEVICES: &[&str] = &["/dev/null", "/dev/zero", "/dev/urandom", "/dev/random"];

/// The part of a plugin's policy that is the system's, the same for all.
pub fn system_policy() -> Policy {
    let paths = |list: &[&str]| list.iter().map(PathBuf::from).collect::<Vec<_>>();
    let mut read_only = paths(SYSTEM_READ_ONLY);
    // The resolver file is often a link into a folder whose file is replaced,
    // not rewritten, when the network changes (systemd-resolved,
    // NetworkManager). A rule on the file would go on naming the old one, so
    // the folder is opened instead: it holds resolver files and nothing else.
    if let Ok(real) = std::fs::canonicalize("/etc/resolv.conf") {
        if let Some(dir) = real.parent().filter(|d| d.starts_with("/run")) {
            read_only.push(dir.to_path_buf());
        }
    }
    Policy {
        read_only,
        read_execute: paths(SYSTEM_READ_EXECUTE),
        devices: paths(SYSTEM_DEVICES),
        ..Policy::default()
    }
}

/// Whether a package may ask for `path` as a device: a file under `/dev`,
/// named in full, with no way out of it. Anything else (a folder of
/// someone's files, say) is not a device, whatever the package calls it.
pub fn valid_device_path(path: &str) -> bool {
    let p = Path::new(path);
    let mut parts = p.components();
    path.len() <= 255
        && !path.contains('\0')
        && matches!(parts.next(), Some(std::path::Component::RootDir))
        && matches!(parts.next(), Some(std::path::Component::Normal(d)) if d == "dev")
        && parts.clone().next().is_some()
        && parts.all(|c| matches!(c, std::path::Component::Normal(_)))
        // `components` drops a trailing slash and `.`: refuse what it hides.
        && !path.ends_with('/')
        && !path.split('/').any(|s| s == "." || s == "..")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_plugin_policy_has_its_own_places_and_no_one_else_s() {
        let home = Path::new("/srv/homecore");
        let places = PluginPlaces {
            config: home.join("config/plugins/plugin.shelly.toml"),
            program: None,
            program_dirs: vec![home.join("plugins/plugin.shelly/0.1.0")],
            runtime_dirs: Vec::new(),
            data_dir: home.join("plugins/plugin.shelly/data"),
            listen: vec![8123],
            devices: vec!["/dev/ttyUSB0".into()],
        };
        let policy = plugin_policy(&places);

        assert!(policy.read_write.contains(&places.config));
        assert!(policy.read_write.contains(&places.data_dir));
        assert!(policy.read_execute.contains(&places.program_dirs[0]));
        assert!(policy.devices.contains(&PathBuf::from("/dev/ttyUSB0")));
        assert_eq!(policy.listen, vec![8123]);

        // Nothing in the policy holds homeCore's own files, the folder all
        // plugin settings share, a sibling plugin's folder or a home folder.
        let kept_out = [
            home.to_path_buf(),
            home.join("config"),
            home.join("config/homecore.toml"),
            home.join("config/plugins"),
            home.join("config/plugins/managed.toml"),
            home.join("config/plugins/plugin.hue.toml"),
            home.join("data"),
            home.join("data/state.redb"),
            home.join("plugins"),
            home.join("plugins/plugin.hue"),
            home.join("plugins/plugin.hue/0.3.13"),
            home.join("plugins/plugin.hue/data"),
            PathBuf::from("/home"),
            PathBuf::from("/home/someone"),
            PathBuf::from("/root"),
            PathBuf::from("/tmp"),
            PathBuf::from("/proc"),
            PathBuf::from("/etc"),
            PathBuf::from("/etc/passwd"),
            PathBuf::from("/"),
        ];
        let granted: Vec<&PathBuf> = policy
            .read_write
            .iter()
            .chain(&policy.read_only)
            .chain(&policy.read_execute)
            .chain(&policy.devices)
            .collect();
        for out in &kept_out {
            // A rule opens a path and all beneath it: `out` is reachable if
            // any granted path is it or one of its parents.
            let through = granted.iter().find(|g| out.starts_with(g));
            assert!(
                through.is_none(),
                "{} is reachable through {:?}",
                out.display(),
                through
            );
        }
        // Its private folder is the only folder it may change.
        let folders: Vec<_> = policy
            .read_write
            .iter()
            .filter(|p| **p != places.config)
            .collect();
        assert_eq!(folders, vec![&places.data_dir]);
    }

    #[test]
    fn a_hand_placed_program_opens_the_file_not_its_folder() {
        let places = PluginPlaces {
            config: "/srv/homecore/config/plugins/plugin.x.toml".into(),
            program: Some("/srv/homecore/bin/hc-x".into()),
            data_dir: "/srv/homecore/plugins/plugin.x/data".into(),
            ..PluginPlaces::default()
        };
        let policy = plugin_policy(&places);
        assert!(policy
            .read_execute
            .contains(&PathBuf::from("/srv/homecore/bin/hc-x")));
        assert!(!policy
            .read_execute
            .contains(&PathBuf::from("/srv/homecore/bin")));
    }

    #[test]
    fn only_files_under_dev_are_devices() {
        for ok in ["/dev/ttyUSB0", "/dev/serial/by-id/usb-Nabu_Casa-if00"] {
            assert!(valid_device_path(ok), "{ok}");
        }
        for bad in [
            "",
            "/dev",
            "/dev/",
            "dev/ttyUSB0",
            "/dev/../etc/passwd",
            "/dev/./ttyUSB0",
            "/dev/ttyUSB0/",
            "/home/someone",
            "/etc/passwd",
            "/devices/x",
            "/",
        ] {
            assert!(!valid_device_path(bad), "{bad}");
        }
    }

    #[test]
    fn a_machine_that_cannot_confine_says_why_and_makes_no_rules() {
        for why in [
            Unsupported::NotLinux,
            Unsupported::NoLandlock,
            Unsupported::Disabled,
            Unsupported::Refused("Operation not permitted".into()),
        ] {
            let support = Support::Unsupported(why.clone());
            assert!(!support.files() && !support.listening());
            match Policy::default().prepare_on(&support) {
                Err(Error::Unsupported(got)) => assert_eq!(got, why),
                other => panic!("expected a refusal, got {other:?}"),
            }
            assert!(!why.to_string().is_empty());
        }
    }

    #[test]
    fn what_a_kernel_enforces_follows_its_version() {
        let at = |abi| Support::Landlock { abi };
        assert!(at(1).files() && !at(1).listening());
        assert!(at(3).files() && !at(3).listening());
        assert!(at(4).files() && at(4).listening());
    }

    #[cfg(not(target_os = "linux"))]
    #[test]
    fn only_linux_confines() {
        assert_eq!(probe(), Support::Unsupported(Unsupported::NotLinux));
    }

    #[test]
    fn a_contained_plugin_gets_a_short_list_of_the_environment() {
        let os = |s: &str| std::ffi::OsString::from(s);
        let given = passed_env([
            (os("PATH"), os("/usr/bin")),
            (os("TZ"), os("America/New_York")),
            (os("LANG"), os("en_US.UTF-8")),
            (os("LC_ALL"), os("C")),
            (os("SSL_CERT_FILE"), os("/etc/ssl/certs/ca.crt")),
            (os("HOMECORE_JWT_SECRET"), os("secret")),
            (os("AWS_SECRET_ACCESS_KEY"), os("secret")),
            (os("HTTPS_PROXY"), os("http://user:pw@proxy")),
            (os("HOME"), os("/home/someone")),
            (os("LD_PRELOAD"), os("/tmp/x.so")),
            (os("PATHS"), os("no")),
        ]);
        let names: Vec<&str> = given.iter().map(|(n, _)| n.to_str().unwrap()).collect();
        assert_eq!(names, ["PATH", "TZ", "LANG", "LC_ALL", "SSL_CERT_FILE"]);

        let mut command = std::process::Command::new("true");
        command.env("LEFT_BY_THE_CALLER", "gone");
        scrub_env(&mut command, Path::new("/srv/hc/plugins/plugin.a/data"));
        let set: Vec<(String, Option<String>)> = command
            .get_envs()
            .map(|(n, v)| {
                (
                    n.to_string_lossy().into_owned(),
                    v.map(|v| v.to_string_lossy().into_owned()),
                )
            })
            .collect();
        let value = |name: &str| {
            set.iter()
                .find(|(n, _)| n == name)
                .and_then(|(_, v)| v.clone())
        };
        assert_eq!(
            value("TMPDIR").as_deref(),
            Some("/srv/hc/plugins/plugin.a/data/tmp")
        );
        assert_eq!(
            value(DATA_DIR_ENV).as_deref(),
            Some("/srv/hc/plugins/plugin.a/data")
        );
        assert_eq!(
            value("HOME").as_deref(),
            Some("/srv/hc/plugins/plugin.a/data")
        );
        assert_eq!(value("LEFT_BY_THE_CALLER"), None);
    }
}
