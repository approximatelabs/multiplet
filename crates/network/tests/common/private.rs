//! The test thread in a private network namespace and a private mount namespace, as root.
//!
//! Every link, route, rule, nftables table and iptables rule a test makes is in a network
//! namespace of its own thread, and every file the code keeps under `/run` (the link lock,
//! the WireGuard attempt record, the per-VM namespaces of `ip netns`, their wiring markers and
//! the jail's leases) is on a tmpfs only that thread sees. `/sys` is a sysfs mounted from that
//! network namespace, so `/sys/class/net` lists its links, and the cgroup filesystem is
//! mounted again below it (read only by the tests: they make no cgroup). Threads the test
//! starts inherit all of it. Nothing on the machine is changed.

use std::ffi::CString;
use std::os::fd::AsRawFd;

pub fn root() -> bool {
    // SAFETY: geteuid has no preconditions.
    unsafe { libc::geteuid() == 0 }
}

fn mount(source: &str, target: &str, kind: Option<&str>, flags: libc::c_ulong, data: Option<&str>) {
    let (source, target) = (CString::new(source).unwrap(), CString::new(target).unwrap());
    let kind = kind.map(|k| CString::new(k).unwrap());
    let data = data.map(|d| CString::new(d).unwrap());
    // SAFETY: every pointer is a live NUL-terminated string or null.
    let rc = unsafe {
        libc::mount(
            source.as_ptr(),
            target.as_ptr(),
            kind.as_ref().map_or(std::ptr::null(), |k| k.as_ptr()),
            flags,
            data.as_ref().map_or(std::ptr::null(), |d| d.as_ptr().cast()),
        )
    };
    assert_eq!(rc, 0, "mount {target:?}: {}", std::io::Error::last_os_error());
}

pub struct Private {
    net: Option<std::fs::File>,
    mnt: std::fs::File,
}

impl Private {
    pub fn enter() -> Private {
        assert!(root(), "the private-namespace tests run as root");
        let net = std::fs::File::open("/proc/thread-self/ns/net").unwrap();
        let mnt = std::fs::File::open("/proc/thread-self/ns/mnt").unwrap();
        let resolvers = std::fs::read_to_string("/etc/resolv.conf").unwrap_or_default();
        // SAFETY: plain system calls on this thread.
        let rc = unsafe { libc::unshare(libc::CLONE_NEWNET | libc::CLONE_NEWNS) };
        assert_eq!(rc, 0, "unshare: {}", std::io::Error::last_os_error());
        // A slave copy of the mount table, never a private one: what the machine unmounts is unmounted
        // here too. A private copy keeps every filesystem mounted at this moment alive until the test
        // ends, and a stopped fleet's volume cannot be mounted again for its saved run meanwhile.
        mount("none", "/", None, libc::MS_REC | libc::MS_SLAVE, None);
        mount("sysfs", "/sys", Some("sysfs"), 0, None);
        mount("cgroup2", "/sys/fs/cgroup", Some("cgroup2"), 0, None);
        mount("tmpfs", "/run", Some("tmpfs"), 0, Some("mode=755"));
        run(&["ip", "link", "set", "lo", "up"]);
        run(&["sysctl", "-q", "-w", "net.ipv4.ip_forward=1"]);
        let private = Private { net: Some(net), mnt };
        // The host's resolver file may live under /run: the same text, there.
        private.resolv_conf(&resolvers);
        private
    }

    /// Back in the machine's network namespace (and its mount namespace, unless a thread the
    /// test started shares this one's filesystem view). Idempotent.
    pub fn leave(&mut self) {
        if let Some(net) = self.net.take() {
            // SAFETY: setns on a namespace file this thread opened.
            assert_eq!(unsafe { libc::setns(net.as_raw_fd(), libc::CLONE_NEWNET) }, 0);
            let _ = unsafe { libc::setns(self.mnt.as_raw_fd(), libc::CLONE_NEWNS) };
        }
    }

    /// The resolvers the host names (`/etc/resolv.conf`), for this thread only.
    pub fn resolv_conf(&self, text: &str) {
        let link = std::path::Path::new("/etc/resolv.conf");
        let target = match std::fs::read_link(link) {
            Ok(target) => link.parent().unwrap().join(target),
            Err(_) => link.to_path_buf(),
        };
        let target = std::path::PathBuf::from_iter(target.components().fold(Vec::new(), |mut parts, part| {
            match part {
                std::path::Component::ParentDir => {
                    parts.pop();
                }
                other => parts.push(other),
            }
            parts
        }));
        if target.starts_with("/run") {
            std::fs::create_dir_all(target.parent().unwrap()).unwrap();
            std::fs::write(&target, text).unwrap();
        } else {
            std::fs::write("/run/resolv.conf", text).unwrap();
            mount("/run/resolv.conf", target.to_str().unwrap(), None, libc::MS_BIND, None);
        }
    }
}

impl Drop for Private {
    fn drop(&mut self) {
        self.leave();
    }
}

/// Run a command; it must succeed.
pub fn run(argv: &[&str]) {
    let status = std::process::Command::new(argv[0]).args(&argv[1..]).status().unwrap();
    assert!(status.success(), "{argv:?}");
}

/// A command's standard output, whatever its exit.
pub fn sh(argv: &[&str]) -> String {
    let out = std::process::Command::new(argv[0]).args(&argv[1..]).output().unwrap();
    String::from_utf8_lossy(&out.stdout).into_owned()
}
