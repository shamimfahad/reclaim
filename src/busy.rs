//! What is in use right now. One snapshot of the user's running processes,
//! read from macOS directly: the files each has open and its working folder.
//! reclaim uses it to leave alone anything a running program is using, so
//! nobody has to close their browser or stop Gradle first.

use std::path::{Path, PathBuf};

#[derive(Debug, Clone)]
pub struct Proc {
    pub pid: i32,
    pub name: String,
    pub cwd: Option<PathBuf>,
    pub open: Vec<PathBuf>,
}

#[derive(Debug, Clone, Default)]
pub struct Snapshot {
    procs: Vec<Proc>,
}

/// A shell sitting in a project folder is not "working in" it: every open
/// terminal tab would otherwise mark its project as in use.
const SHELLS: &[&str] =
    &["zsh", "-zsh", "bash", "-bash", "fish", "sh", "dash", "tcsh", "ksh", "nu", "tmux", "login"];

/// `PROC_PIDFDVNODEPATHINFO` from `<sys/proc_info.h>`; not exported by libc.
const PROC_PIDFDVNODEPATHINFO: libc::c_int = 2;

/// `struct proc_fileinfo` from `<sys/proc_info.h>`.
#[repr(C)]
struct ProcFileInfo {
    fi_openflags: u32,
    fi_status: u32,
    fi_offset: i64,
    fi_type: i32,
    fi_guardflags: u32,
}

/// `struct vnode_fdinfowithpath` from `<sys/proc_info.h>`.
#[repr(C)]
struct VnodeFdInfoWithPath {
    pfi: ProcFileInfo,
    pvip: libc::vnode_info_path,
}

/// The NUL-terminated path inside a kernel `vnode_info_path`.
fn path_of(info: &libc::vnode_info_path) -> Option<PathBuf> {
    use std::os::unix::ffi::OsStrExt;
    // SAFETY: vip_path is 32x32 c_char, i.e. 1024 contiguous bytes owned by `info`.
    let bytes: &[u8] =
        unsafe { std::slice::from_raw_parts(info.vip_path.as_ptr().cast::<u8>(), 1024) };
    let len = bytes.iter().position(|b| *b == 0).unwrap_or(bytes.len());
    (len > 0).then(|| PathBuf::from(std::ffi::OsStr::from_bytes(&bytes[..len])))
}

fn all_pids() -> Vec<i32> {
    // SAFETY: a null buffer asks only for the count.
    let count = unsafe { libc::proc_listallpids(std::ptr::null_mut(), 0) };
    if count <= 0 {
        return Vec::new();
    }
    let mut pids = vec![0i32; count as usize + 64];
    let bytes = (pids.len() * size_of::<i32>()) as libc::c_int;
    // SAFETY: the buffer is `bytes` long and writable.
    let got = unsafe { libc::proc_listallpids(pids.as_mut_ptr().cast(), bytes) };
    pids.truncate(got.max(0) as usize);
    pids
}

fn working_dir(pid: i32) -> Option<PathBuf> {
    let size = size_of::<libc::proc_vnodepathinfo>() as libc::c_int;
    // SAFETY: zeroed is a valid value for this plain-data struct, and the kernel
    // writes at most `size` bytes into it.
    unsafe {
        let mut info: libc::proc_vnodepathinfo = std::mem::zeroed();
        let got = libc::proc_pidinfo(
            pid,
            libc::PROC_PIDVNODEPATHINFO,
            0,
            (&raw mut info).cast(),
            size,
        );
        (got == size).then(|| path_of(&info.pvi_cdir)).flatten()
    }
}

fn open_files(pid: i32) -> Vec<PathBuf> {
    let entry = size_of::<libc::proc_fdinfo>();
    // SAFETY: a null buffer asks only for the size needed.
    let need = unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDLISTFDS, 0, std::ptr::null_mut(), 0) };
    if need <= 0 {
        return Vec::new();
    }
    // Room for descriptors opened between the two calls.
    let mut fds = vec![libc::proc_fdinfo { proc_fd: 0, proc_fdtype: 0 }; need as usize / entry + 32];
    let bytes = (fds.len() * entry) as libc::c_int;
    // SAFETY: the buffer is `bytes` long and writable.
    let got =
        unsafe { libc::proc_pidinfo(pid, libc::PROC_PIDLISTFDS, 0, fds.as_mut_ptr().cast(), bytes) };
    fds.truncate(got.max(0) as usize / entry);

    let size = size_of::<VnodeFdInfoWithPath>() as libc::c_int;
    let mut out = Vec::new();
    for fd in fds.iter().filter(|f| f.proc_fdtype == libc::PROX_FDTYPE_VNODE as u32) {
        // SAFETY: zeroed is valid for this plain-data struct; the kernel writes
        // at most `size` bytes.
        unsafe {
            let mut info: VnodeFdInfoWithPath = std::mem::zeroed();
            let got = libc::proc_pidfdinfo(
                pid,
                fd.proc_fd,
                PROC_PIDFDVNODEPATHINFO,
                (&raw mut info).cast(),
                size,
            );
            if got == size
                && let Some(path) = path_of(&info.pvip)
            {
                out.push(path);
            }
        }
    }
    out
}

fn executable(pid: i32) -> Option<PathBuf> {
    use std::os::unix::ffi::OsStrExt;
    let mut buf = [0u8; libc::PROC_PIDPATHINFO_MAXSIZE as usize];
    // SAFETY: the buffer is writable and its true length is passed.
    let len = unsafe { libc::proc_pidpath(pid, buf.as_mut_ptr().cast(), buf.len() as u32) };
    (len > 0).then(|| PathBuf::from(std::ffi::OsStr::from_bytes(&buf[..len as usize])))
}

fn short_name(pid: i32) -> String {
    let mut buf = [0u8; 256];
    // SAFETY: the buffer is 256 bytes and writable.
    let len = unsafe { libc::proc_name(pid, buf.as_mut_ptr().cast(), buf.len() as u32) };
    String::from_utf8_lossy(&buf[..len.clamp(0, 255) as usize]).into_owned()
}

/// The raw argument block of a process, for telling one `java` from another.
fn args_of(pid: i32) -> Vec<u8> {
    let mut mib = [libc::CTL_KERN, libc::KERN_PROCARGS2, pid];
    let mut len: libc::size_t = 0;
    // SAFETY: standard two-call sysctl: first for the length, then into a
    // buffer of that length.
    unsafe {
        if libc::sysctl(mib.as_mut_ptr(), 3, std::ptr::null_mut(), &mut len, std::ptr::null_mut(), 0)
            != 0
        {
            return Vec::new();
        }
        let mut buf = vec![0u8; len];
        if libc::sysctl(mib.as_mut_ptr(), 3, buf.as_mut_ptr().cast(), &mut len, std::ptr::null_mut(), 0)
            != 0
        {
            return Vec::new();
        }
        buf.truncate(len);
        buf
    }
}

fn contains(haystack: &[u8], needle: &[u8]) -> bool {
    haystack.windows(needle.len()).any(|w| w == needle)
}

/// Turn a system process name into something a person would recognise.
fn readable(name: &str) -> String {
    if name.starts_with("com.apple.Virtualization") {
        "a virtual machine".into()
    } else if name.starts_with("qemu-system") {
        "Android emulator".into()
    } else {
        name.to_string()
    }
}

/// Small helpers that sit beside the program really doing the work. They still
/// count as use, but a better name is preferred when there is one.
const HELPERS: &[&str] = &["caffeinate", "sleep", "tail", "cat", "tee"];

/// A name a person would recognise.
fn friendly_name(pid: i32) -> String {
    let name = short_name(pid);
    if name == "java" {
        let args = args_of(pid);
        if contains(&args, b"GradleDaemon") || contains(&args, b"gradle-launcher") {
            return "Gradle daemon".into();
        }
        if contains(&args, b"KotlinCompileDaemon") {
            return "Kotlin compiler daemon".into();
        }
    }
    readable(&name)
}

impl Snapshot {
    /// Look at every process we are allowed to inspect (in practice: yours).
    /// reclaim itself is left out.
    pub fn take() -> Snapshot {
        let me = std::process::id() as i32;
        let procs = all_pids()
            .into_iter()
            .filter(|pid| *pid > 0 && *pid != me)
            .filter_map(|pid| {
                let cwd = working_dir(pid);
                let mut open = open_files(pid);
                // The program file itself is mapped, not held open: count it too.
                open.extend(executable(pid));
                // Nothing readable: another user's process, or already gone.
                (cwd.is_some() || !open.is_empty()).then(|| Proc {
                    pid,
                    name: friendly_name(pid),
                    cwd,
                    open,
                })
            })
            .collect();
        Snapshot { procs }
    }

    pub fn from_procs(procs: Vec<Proc>) -> Snapshot {
        Snapshot { procs }
    }

    fn label(p: &Proc) -> String {
        format!("{} (pid {})", p.name, p.pid)
    }

    /// The kernel reports real paths, so compare against the real path.
    fn real(path: &Path) -> PathBuf {
        path.canonicalize().unwrap_or_else(|_| path.to_path_buf())
    }

    /// A process with a file open inside `path`, or whose working folder is inside it.
    pub fn user_of(&self, path: &Path) -> Option<String> {
        let real = Self::real(path);
        self.best(|p| {
            p.open.iter().any(|f| f.starts_with(&real))
                || p.cwd.as_ref().is_some_and(|c| c.starts_with(&real))
        })
    }

    /// The first matching process, preferring one that is not a mere helper.
    fn best(&self, matches: impl Fn(&Proc) -> bool) -> Option<String> {
        let hits: Vec<&Proc> = self.procs.iter().filter(|p| matches(p)).collect();
        hits.iter()
            .find(|p| !HELPERS.contains(&p.name.as_str()))
            .or(hits.first())
            .map(|p| Self::label(p))
    }

    /// A process (other than an idle shell) whose working folder is inside `root`.
    pub fn worker_in(&self, root: &Path) -> Option<String> {
        let real = Self::real(root);
        self.best(|p| {
            !SHELLS.contains(&p.name.as_str())
                && p.cwd.as_ref().is_some_and(|c| c.starts_with(&real))
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::fs;
    use std::process::{Child, Command, Stdio};
    use std::time::{Duration, Instant};
    use tempfile::TempDir;

    struct Kill(Child);
    impl Drop for Kill {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }
    /// Poll until `f` gives Some, for up to three seconds.
    fn eventually<T>(f: impl Fn() -> Option<T>) -> Option<T> {
        let start = Instant::now();
        loop {
            if let Some(v) = f() {
                return Some(v);
            }
            if start.elapsed() > Duration::from_secs(3) {
                return None;
            }
            std::thread::sleep(Duration::from_millis(50));
        }
    }
    fn proc(name: &str, cwd: Option<&str>, open: &[&str]) -> Proc {
        Proc {
            pid: 42,
            name: name.into(),
            cwd: cwd.map(PathBuf::from),
            open: open.iter().map(PathBuf::from).collect(),
        }
    }

    #[test]
    fn our_view_of_the_kernel_struct_has_the_right_size() {
        assert_eq!(std::mem::size_of::<VnodeFdInfoWithPath>(), 24 + 152 + 1024);
    }

    #[test]
    fn a_process_with_a_file_open_inside_is_found() {
        let t = TempDir::new().unwrap();
        fs::create_dir_all(t.path().join("cache/deep")).unwrap();
        fs::write(t.path().join("cache/deep/index"), "x").unwrap();
        let _child = Kill(
            Command::new("tail")
                .args(["-f", "cache/deep/index"])
                .current_dir(t.path())
                .stdout(Stdio::null())
                .spawn()
                .unwrap(),
        );
        let who = eventually(|| Snapshot::take().user_of(&t.path().join("cache")));
        assert!(who.as_deref().is_some_and(|w| w.starts_with("tail (pid ")), "{who:?}");
        assert_eq!(Snapshot::take().user_of(&t.path().join("cache/other")), None);
    }

    #[test]
    fn a_process_working_inside_a_project_is_found() {
        let t = TempDir::new().unwrap();
        fs::create_dir_all(t.path().join("proj/sub")).unwrap();
        fs::create_dir_all(t.path().join("quiet")).unwrap();
        let _child = Kill(
            Command::new("sleep").arg("30").current_dir(t.path().join("proj/sub")).spawn().unwrap(),
        );
        let who = eventually(|| Snapshot::take().worker_in(&t.path().join("proj")));
        assert!(who.as_deref().is_some_and(|w| w.starts_with("sleep (pid ")), "{who:?}");
        assert_eq!(Snapshot::take().worker_in(&t.path().join("quiet")), None);
    }

    #[test]
    fn reclaim_itself_is_left_out() {
        let t = TempDir::new().unwrap();
        let _open = fs::File::create(t.path().join("mine")).unwrap();
        assert_eq!(Snapshot::take().user_of(t.path()), None);
    }

    #[test]
    fn a_shell_sitting_in_a_folder_is_not_working_in_it() {
        let snap = Snapshot::from_procs(vec![proc("zsh", Some("/p/app"), &[])]);
        assert_eq!(snap.worker_in(Path::new("/p/app")), None);
        let snap = Snapshot::from_procs(vec![proc("node", Some("/p/app/web"), &[])]);
        assert_eq!(snap.worker_in(Path::new("/p/app")).as_deref(), Some("node (pid 42)"));
        assert_eq!(snap.worker_in(Path::new("/p/application")), None, "prefix of a name is not inside");
    }

    #[test]
    fn a_shell_with_a_file_open_inside_still_counts() {
        let snap = Snapshot::from_procs(vec![proc("zsh", None, &["/p/cache/lock"])]);
        assert_eq!(snap.user_of(Path::new("/p/cache")).as_deref(), Some("zsh (pid 42)"));
    }

    #[test]
    fn a_working_folder_inside_the_item_counts_as_using_it() {
        let snap = Snapshot::from_procs(vec![proc("zsh", Some("/p/app/node_modules/x"), &[])]);
        assert!(snap.user_of(Path::new("/p/app/node_modules")).is_some());
    }

    #[test]
    fn an_empty_snapshot_finds_nothing() {
        assert_eq!(Snapshot::default().user_of(Path::new("/")), None);
    }

    #[test]
    fn the_program_named_is_the_real_one_not_a_helper_beside_it() {
        let snap = Snapshot::from_procs(vec![
            proc("caffeinate", Some("/p/app"), &[]),
            proc("node", Some("/p/app"), &[]),
        ]);
        assert_eq!(snap.worker_in(Path::new("/p/app")).as_deref(), Some("node (pid 42)"));
        let only_helper = Snapshot::from_procs(vec![proc("caffeinate", Some("/p/app"), &[])]);
        assert!(only_helper.worker_in(Path::new("/p/app")).is_some(), "still counts as in use");
    }

    #[test]
    fn system_names_are_made_readable() {
        assert_eq!(readable("com.apple.Virtualization.Virtua"), "a virtual machine");
        assert_eq!(readable("qemu-system-aarch64-headless"), "Android emulator");
        assert_eq!(readable("node"), "node");
    }

    #[test]
    fn a_program_running_from_inside_a_folder_is_using_it() {
        let t = TempDir::new().unwrap();
        fs::create_dir_all(t.path().join("target/debug")).unwrap();
        let exe = t.path().join("target/debug/server");
        fs::copy("/bin/sleep", &exe).unwrap();
        let _child = Kill(Command::new(&exe).arg("30").current_dir("/").spawn().unwrap());
        let who = eventually(|| Snapshot::take().user_of(&t.path().join("target")));
        assert!(who.as_deref().is_some_and(|w| w.starts_with("server (pid ")), "{who:?}");
    }
}
