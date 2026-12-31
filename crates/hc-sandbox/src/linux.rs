//! Landlock, by its three system calls.
//!
//! The kernel's interface is a set of numbered rights that grows with each
//! version ("ABI"). A rule set says which rights it handles: every handled
//! right is refused everywhere except where a rule allows it, and a right it
//! does not handle is left as it was. So the rules here handle every right
//! the running kernel knows, by version, and a newer kernel's later rights
//! are simply not limited until they are added here.

use std::ffi::CString;
use std::io;
use std::os::fd::{AsRawFd, FromRawFd, OwnedFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::process::CommandExt;
use std::path::Path;
use std::sync::Arc;

use crate::{Applied, Error, Policy, Sandbox, Support, Unsupported, ABI_TCP};

// Files, `LANDLOCK_ACCESS_FS_*`.
const FS_EXECUTE: u64 = 1 << 0;
const FS_WRITE_FILE: u64 = 1 << 1;
const FS_READ_FILE: u64 = 1 << 2;
const FS_READ_DIR: u64 = 1 << 3;
const FS_REMOVE_DIR: u64 = 1 << 4;
const FS_REMOVE_FILE: u64 = 1 << 5;
const FS_MAKE_CHAR: u64 = 1 << 6;
const FS_MAKE_DIR: u64 = 1 << 7;
const FS_MAKE_REG: u64 = 1 << 8;
const FS_MAKE_SOCK: u64 = 1 << 9;
const FS_MAKE_FIFO: u64 = 1 << 10;
const FS_MAKE_BLOCK: u64 = 1 << 11;
const FS_MAKE_SYM: u64 = 1 << 12;
/// Moving a file between folders. Since ABI 2; always refused before it.
const FS_REFER: u64 = 1 << 13;
/// Since ABI 3.
const FS_TRUNCATE: u64 = 1 << 14;
/// Controlling a device (`ioctl`). Since ABI 5.
const FS_IOCTL_DEV: u64 = 1 << 15;
/// Connecting to a socket file made outside the sandbox (the Docker socket,
/// D-Bus). Newer than ABI 6; the kernel is asked whether it knows it.
const FS_RESOLVE_UNIX: u64 = 1 << 16;

/// The rights that mean something for a file. A rule on a file may hold no
/// others, or the kernel refuses it.
const FS_OF_A_FILE: u64 =
    FS_EXECUTE | FS_WRITE_FILE | FS_READ_FILE | FS_TRUNCATE | FS_IOCTL_DEV | FS_RESOLVE_UNIX;

const FS_READ: u64 = FS_READ_FILE | FS_READ_DIR;
/// Everything but running programs and making device files.
const FS_CHANGE: u64 = FS_READ
    | FS_WRITE_FILE
    | FS_REMOVE_DIR
    | FS_REMOVE_FILE
    | FS_MAKE_DIR
    | FS_MAKE_REG
    | FS_MAKE_SOCK
    | FS_MAKE_FIFO
    | FS_MAKE_SYM
    | FS_REFER
    | FS_TRUNCATE
    | FS_RESOLVE_UNIX;
const FS_DEVICE: u64 = FS_READ_FILE | FS_WRITE_FILE | FS_TRUNCATE | FS_IOCTL_DEV;

/// TCP, `LANDLOCK_ACCESS_NET_*`, since ABI 4. Connecting (`1 << 1`) is not
/// handled, and so not limited: a port number is no limit worth having on
/// devices that live on the same network. Nor is UDP (ABI 10): devices are
/// found over it, on ports a package cannot know ahead.
const NET_BIND_TCP: u64 = 1 << 0;

/// `LANDLOCK_SCOPE_*`, since ABI 6: no connecting to another program's
/// abstract unix sockets, no signalling a process outside the sandbox.
const SCOPE_ABSTRACT_UNIX_SOCKET: u64 = 1 << 0;
const SCOPE_SIGNAL: u64 = 1 << 1;
const ABI_SCOPE: u32 = 6;

const CREATE_RULESET_VERSION: u32 = 1 << 0;
const RULE_PATH_BENEATH: libc::c_int = 1;
const RULE_NET_PORT: libc::c_int = 2;

/// `struct landlock_ruleset_attr`. It grew a field at ABI 4 and another at
/// ABI 6; a kernel is given only the part it knows ([`attr_size`]).
#[repr(C)]
struct RulesetAttr {
    handled_access_fs: u64,
    handled_access_net: u64,
    scoped: u64,
}

/// `struct landlock_path_beneath_attr`, packed as the kernel has it.
#[repr(C, packed)]
struct PathBeneathAttr {
    allowed_access: u64,
    parent_fd: i32,
}

/// `struct landlock_net_port_attr`.
#[repr(C)]
struct NetPortAttr {
    allowed_access: u64,
    port: u64,
}

fn attr_size(abi: u32) -> usize {
    match abi {
        0..=3 => 8,
        4..=5 => 16,
        _ => 24,
    }
}

/// The file rights a kernel of this version knows, [`FS_RESOLVE_UNIX`] apart.
fn fs_rights(abi: u32) -> u64 {
    let mut rights = FS_EXECUTE
        | FS_WRITE_FILE
        | FS_READ_FILE
        | FS_READ_DIR
        | FS_REMOVE_DIR
        | FS_REMOVE_FILE
        | FS_MAKE_CHAR
        | FS_MAKE_DIR
        | FS_MAKE_REG
        | FS_MAKE_SOCK
        | FS_MAKE_FIFO
        | FS_MAKE_BLOCK
        | FS_MAKE_SYM;
    if abi >= 2 {
        rights |= FS_REFER;
    }
    if abi >= 3 {
        rights |= FS_TRUNCATE;
    }
    if abi >= 5 {
        rights |= FS_IOCTL_DEV;
    }
    rights
}

pub(crate) fn probe() -> Support {
    // SAFETY: with no attributes and the version flag, the call only reads
    // its arguments and returns a number.
    let abi = unsafe {
        libc::syscall(
            libc::SYS_landlock_create_ruleset,
            std::ptr::null::<RulesetAttr>(),
            0usize,
            CREATE_RULESET_VERSION,
        )
    };
    if abi >= 1 {
        return Support::Landlock {
            abi: u32::try_from(abi).unwrap_or(u32::MAX),
        };
    }
    let e = io::Error::last_os_error();
    Support::Unsupported(match e.raw_os_error() {
        Some(libc::ENOSYS) => Unsupported::NoLandlock,
        Some(libc::EOPNOTSUPP) => Unsupported::Disabled,
        _ => Unsupported::Refused(e.to_string()),
    })
}

fn create_ruleset(attr: &RulesetAttr, abi: u32) -> io::Result<OwnedFd> {
    // SAFETY: `attr` is a live struct at least `attr_size` long; the call
    // returns a new file descriptor (close-on-exec) or -1.
    let fd = unsafe {
        libc::syscall(
            libc::SYS_landlock_create_ruleset,
            attr as *const RulesetAttr,
            attr_size(abi),
            0u32,
        )
    };
    if fd < 0 {
        return Err(io::Error::last_os_error());
    }
    // SAFETY: a descriptor the kernel just gave us, owned by no one else.
    Ok(unsafe { OwnedFd::from_raw_fd(fd as libc::c_int) })
}

fn os(what: impl Into<String>, source: io::Error) -> Error {
    Error::Os {
        what: what.into(),
        source,
    }
}

pub(crate) fn prepare(policy: &Policy, abi: u32) -> Result<Sandbox, Error> {
    if abi < 1 {
        return Err(Error::Unsupported(Unsupported::NoLandlock));
    }
    let mut notes = Vec::new();
    let listening = abi >= ABI_TCP;
    let scoped = abi >= ABI_SCOPE;
    let mut attr = RulesetAttr {
        handled_access_fs: fs_rights(abi),
        handled_access_net: if listening { NET_BIND_TCP } else { 0 },
        scoped: if scoped {
            SCOPE_ABSTRACT_UNIX_SOCKET | SCOPE_SIGNAL
        } else {
            0
        },
    };
    // Socket files came after the last version this was written against, so
    // the kernel is asked: one that does not know the right says "invalid",
    // and the rule set is made without it.
    let rules = if abi > ABI_SCOPE {
        attr.handled_access_fs |= FS_RESOLVE_UNIX;
        match create_ruleset(&attr, abi) {
            Ok(fd) => fd,
            Err(e) if e.raw_os_error() == Some(libc::EINVAL) => {
                attr.handled_access_fs &= !FS_RESOLVE_UNIX;
                create_ruleset(&attr, abi).map_err(|e| os("making the rule set", e))?
            }
            Err(e) => return Err(os("making the rule set", e)),
        }
    } else {
        create_ruleset(&attr, abi).map_err(|e| os("making the rule set", e))?
    };
    let handled = attr.handled_access_fs;

    let groups: [(&[std::path::PathBuf], u64); 4] = [
        (&policy.read_write, FS_CHANGE),
        (&policy.read_only, FS_READ),
        (&policy.read_execute, FS_READ | FS_EXECUTE),
        (&policy.devices, FS_DEVICE),
    ];
    for (paths, rights) in groups {
        for path in paths {
            allow_path(&rules, path, rights & handled, &mut notes)?;
        }
    }

    if listening {
        let mut ports = policy.listen.clone();
        ports.sort_unstable();
        ports.dedup();
        for port in ports {
            let rule = NetPortAttr {
                allowed_access: NET_BIND_TCP,
                port: u64::from(port),
            };
            // SAFETY: `rule` is a live struct of the type the rule kind names.
            let r = unsafe {
                libc::syscall(
                    libc::SYS_landlock_add_rule,
                    rules.as_raw_fd(),
                    RULE_NET_PORT,
                    &rule as *const NetPortAttr,
                    0u32,
                )
            };
            if r != 0 {
                return Err(os(
                    format!("allowing listening on port {port}"),
                    io::Error::last_os_error(),
                ));
            }
        }
    } else if !policy.listen.is_empty() || abi < ABI_TCP {
        notes.push(
            "listening is not limited: this kernel's Landlock has no TCP rules (they came \
             with Linux 6.7)"
                .to_string(),
        );
    }

    Ok(Sandbox {
        rules: Arc::new(rules),
        applied: Applied {
            abi,
            files: true,
            listening,
            scoped,
            notes,
        },
    })
}

/// Add a rule opening `path` (and, for a folder, all beneath it) to `rights`.
/// A path that cannot be opened is left out with a note: leaving one out
/// only ever narrows what the process can reach.
fn allow_path(
    rules: &OwnedFd,
    path: &Path,
    rights: u64,
    notes: &mut Vec<String>,
) -> Result<(), Error> {
    if path.as_os_str().is_empty() {
        return Ok(());
    }
    let Ok(c_path) = CString::new(path.as_os_str().as_bytes()) else {
        notes.push(format!("left out {path:?}: not a path the system takes"));
        return Ok(());
    };
    // SAFETY: `c_path` is a NUL-terminated string that outlives the call.
    let fd = unsafe { libc::open(c_path.as_ptr(), libc::O_PATH | libc::O_CLOEXEC) };
    if fd < 0 {
        let e = io::Error::last_os_error();
        notes.push(if e.kind() == io::ErrorKind::NotFound {
            format!("left out {}: not there", path.display())
        } else {
            format!("left out {}: could not be opened ({e})", path.display())
        });
        return Ok(());
    }
    // SAFETY: a descriptor `open` just returned, owned by no one else.
    let fd = unsafe { OwnedFd::from_raw_fd(fd) };

    // SAFETY: `stat` is plain data the call fills in; zeroed is a valid start.
    let mut stat: libc::stat = unsafe { std::mem::zeroed() };
    // SAFETY: `fd` is open and `stat` is a live struct.
    if unsafe { libc::fstat(fd.as_raw_fd(), &mut stat) } != 0 {
        return Err(os(
            format!("looking at {}", path.display()),
            io::Error::last_os_error(),
        ));
    }
    let is_dir = stat.st_mode & libc::S_IFMT == libc::S_IFDIR;
    let rights = if is_dir {
        rights
    } else {
        rights & FS_OF_A_FILE
    };
    if rights == 0 {
        return Ok(());
    }
    let rule = PathBeneathAttr {
        allowed_access: rights,
        parent_fd: fd.as_raw_fd(),
    };
    // SAFETY: `rule` is a live struct of the type the rule kind names, and
    // both descriptors are open.
    let r = unsafe {
        libc::syscall(
            libc::SYS_landlock_add_rule,
            rules.as_raw_fd(),
            RULE_PATH_BENEATH,
            &rule as *const PathBeneathAttr,
            0u32,
        )
    };
    if r != 0 {
        return Err(os(
            format!("opening {} to the plugin", path.display()),
            io::Error::last_os_error(),
        ));
    }
    Ok(())
}

pub(crate) fn confine(rules: &Arc<OwnedFd>, command: &mut std::process::Command) {
    let rules = Arc::clone(rules);
    // SAFETY: the closure runs in the forked child before exec, where only
    // async-signal-safe work is allowed. It makes two system calls and reads
    // `errno`; it takes no lock and allocates nothing (an `io::Error` from an
    // OS error code is a plain number).
    unsafe {
        command.pre_exec(move || {
            // Without this the kernel refuses rules from an unprivileged
            // process: it is what stops a set-user-id program started later
            // from being tricked by them.
            if libc::prctl(libc::PR_SET_NO_NEW_PRIVS, 1, 0, 0, 0) != 0 {
                return Err(io::Error::last_os_error());
            }
            if libc::syscall(libc::SYS_landlock_restrict_self, rules.as_raw_fd(), 0u32) != 0 {
                return Err(io::Error::last_os_error());
            }
            Ok(())
        });
    }
}
