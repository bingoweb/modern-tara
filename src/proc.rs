//! Child processes: arguments as a vector (never a shell string), no console
//! window, stdout and stderr drained on their own threads (no deadlock), a
//! timeout that kills the whole process tree, and no tool outliving a run
//! that is cancelled, or on Windows killed ([`contain_children`]; a Unix
//! SIGKILL cannot be caught, so the tools of a run killed that way live on).

use std::ffi::{OsStr, OsString};
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

thread_local! {
    /// Commands inherit only their request's budget, never another MCP call's.
    static CONTROL: std::cell::RefCell<Option<Control>> = const { std::cell::RefCell::new(None) };
}

/// Cooperative request cancellation. Every inherited Cmd checks this before
/// spawning and while waiting, and kills its own Tree on cancellation.
#[derive(Debug, Clone)]
pub struct Control {
    cancelled: std::sync::Arc<std::sync::atomic::AtomicBool>,
    deadline: Instant,
}

impl Control {
    pub fn new(budget: Duration) -> Self {
        Self { cancelled: std::sync::Arc::default(), deadline: Instant::now() + budget }
    }

    pub fn cancel(&self) {
        self.cancelled.store(true, std::sync::atomic::Ordering::Relaxed);
    }

    pub fn expired(&self) -> bool {
        Instant::now() >= self.deadline
    }

    pub fn stopped(&self) -> bool {
        self.expired() || self.cancelled.load(std::sync::atomic::Ordering::Relaxed)
    }

    pub fn run<T>(&self, work: impl FnOnce() -> T) -> T {
        struct Restore(Option<Control>);
        impl Drop for Restore {
            fn drop(&mut self) {
                CONTROL.set(self.0.take());
            }
        }
        let _restore = Restore(CONTROL.replace(Some(self.clone())));
        work()
    }
}

/// Wrap before spawning a scan thread, including nested C# passes. Restores
/// the previous context on normal return and on unwinding.
pub fn controlled<T>(work: impl FnOnce() -> T) -> impl FnOnce() -> T {
    let control = CONTROL.with_borrow(Clone::clone);
    move || match control {
        Some(control) => control.run(work),
        None => work(),
    }
}

#[cfg(windows)]
const CREATE_NO_WINDOW: u32 = 0x0800_0000;

/// How long to keep reading after the child exited: a grandchild that
/// inherited the pipe (an `MSBuild` node, a compiler server) may never close it.
const DRAIN_GRACE: Duration = Duration::from_secs(3);

/// Longest command line a chunked call builds, in UTF-16 units: Windows'
/// `CreateProcess` takes 32767, the rest is margin.
pub const MAX_LINE: usize = 24_000;

/// The same for a `.cmd`/`.bat` program, which runs through `cmd.exe /c`:
/// cmd takes 8191 characters, the rest is margin.
const MAX_BATCH_LINE: usize = 8_000;

/// One argument's share of a Windows command line: its UTF-16 units, a
/// space, two quotes and an escape for every `"` and `\`.
pub fn arg_len(arg: &OsStr) -> usize {
    let text = arg.to_string_lossy();
    text.encode_utf16().count() + text.chars().filter(|c| matches!(c, '"' | '\\')).count() + 3
}

/// One argument's share of a `cmd.exe /c` line as std quotes it for a batch
/// file: [`arg_len`], and a `%` becomes `%%cd:~,%`.
fn batch_arg_len(arg: &OsStr) -> usize {
    arg_len(arg) + 8 * arg.to_string_lossy().matches('%').count()
}

/// Whether `program` is a batch file (std runs it through `cmd.exe`).
fn is_batch(program: &Path) -> bool {
    cfg!(windows) && program.extension().is_some_and(|e| e.eq_ignore_ascii_case("cmd") || e.eq_ignore_ascii_case("bat"))
}

/// `items` split so that `fixed` (the rest of the line) plus each chunk
/// stays under [`MAX_LINE`]. An item too long on its own gets a chunk alone.
pub fn chunks<S: AsRef<OsStr>>(fixed: usize, items: &[S]) -> Vec<&[S]> {
    chunks_within(MAX_LINE, arg_len, fixed, items)
}

/// [`chunks`] for a line of at most `max`, each item costing `cost`.
fn chunks_within<S: AsRef<OsStr>>(max: usize, cost: fn(&OsStr) -> usize, fixed: usize, items: &[S]) -> Vec<&[S]> {
    let mut out = Vec::new();
    let (mut start, mut len) = (0, fixed);
    for (i, item) in items.iter().enumerate() {
        let n = cost(item.as_ref());
        if i > start && len + n > max {
            out.push(&items[start..i]);
            (start, len) = (i, fixed);
        }
        len += n;
    }
    if start < items.len() {
        out.push(&items[start..]);
    }
    out
}

/// Ties every child process to this run, so a run that is cancelled or killed
/// leaves no tool running (an orphaned cargo holds the build lock). Call it
/// once, before the first child starts; if the OS refuses, the run goes on
/// as before.
///
/// - Windows: the run joins a Job Object with `KILL_ON_JOB_CLOSE`. Children
///   join it as they start, so however the run ends (Ctrl+C, `taskkill /F`,
///   a CI cancel), closing its last handle ends every tool. The same as cargo
///   does for its own builds.
/// - Unix: every tool leads its own process group (the timeout kills that
///   group), so the terminal's Ctrl+C reaches only modern-tara. SIGINT,
///   SIGTERM, SIGHUP and SIGQUIT are passed on to each live group, a group
///   still alive after [`STOP_GRACE`] (or at a second such signal) is
///   killed, no new child starts, and the run then ends the way the first
///   signal would have ended it. SIGKILL cannot be caught: a run killed
///   with it leaves the tools then running behind.
pub fn contain_children() {
    #[cfg(windows)]
    {
        use std::sync::LazyLock;
        // Never dropped: the handle closes when the process ends, however it ends.
        static JOB: LazyLock<Option<win32job::Job>> = LazyLock::new(|| {
            let mut limits = win32job::ExtendedLimitInfo::new();
            limits.limit_kill_on_job_close();
            let job = win32job::Job::create_with_limit_info(&limits).ok()?;
            job.assign_current_process().ok()?;
            Some(job)
        });
        LazyLock::force(&JOB);
    }
    #[cfg(unix)]
    groups::install();
}

/// Ends every tool still running, for a run that is about to exit while a
/// scan thread still waits on them (the hook's time budget ran out). Unix:
/// each live tool's process group is killed and no new tool starts. Windows:
/// nothing to do here, the run's Job Object ([`contain_children`]) ends them
/// when the process exits.
pub fn stop_children() {
    #[cfg(unix)]
    groups::stop_all();
}

/// How long the tools get to end on a passed-on signal before they are killed.
#[cfg(unix)]
const STOP_GRACE: Duration = Duration::from_secs(2);

/// The live children's process groups and the signal handler that ends them.
#[cfg(unix)]
mod groups {
    use super::STOP_GRACE;
    use std::collections::BTreeSet;
    use std::process::{Child, Command, Stdio};
    use std::sync::{Mutex, MutexGuard, Once, PoisonError};
    use std::time::{Duration, Instant};

    /// The live children's groups, and whether a signal stopped the run. One
    /// lock for both: a child starts and joins under it, and the handler sets
    /// `stopping` and reads `groups` under it, so every child is either in
    /// the list the handler signals or never started.
    struct Live {
        groups: BTreeSet<u32>,
        stopping: bool,
    }

    static LIVE: Mutex<Live> = Mutex::new(Live { groups: BTreeSet::new(), stopping: false });

    fn live() -> MutexGuard<'static, Live> {
        LIVE.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn groups() -> Vec<u32> {
        live().groups.iter().copied().collect()
    }

    pub fn install() {
        use signal_hook::consts::signal::{SIGHUP, SIGINT, SIGQUIT, SIGTERM};
        static ONCE: Once = Once::new();
        ONCE.call_once(|| {
            let Ok(mut signals) = signal_hook::iterator::Signals::new([SIGINT, SIGTERM, SIGHUP, SIGQUIT]) else { return };
            std::thread::spawn(move || {
                let Some(signal) = signals.forever().next() else { return };
                let first: Vec<u32> = {
                    let mut live = live();
                    live.stopping = true;
                    live.groups.iter().copied().collect()
                };
                let name = match signal {
                    SIGINT => "INT",
                    SIGHUP => "HUP",
                    SIGQUIT => "QUIT",
                    _ => "TERM",
                };
                send(name, &first);
                // A second signal (Ctrl+C again) ends the wait: the tools are killed now.
                let until = Instant::now() + STOP_GRACE;
                while !live().groups.is_empty() && Instant::now() < until && signals.pending().next().is_none() {
                    std::thread::sleep(Duration::from_millis(50));
                }
                send("KILL", &groups());
                let _ = signal_hook::low_level::emulate_default_handler(signal);
                std::process::exit(128 + signal);
            });
        });
    }

    /// Kills every live group now; nothing new starts after it.
    pub fn stop_all() {
        let now: Vec<u32> = {
            let mut live = live();
            live.stopping = true;
            live.groups.iter().copied().collect()
        };
        send("KILL", &now);
    }

    fn send(signal: &str, groups: &[u32]) {
        for group in groups {
            let _ =
                Command::new("kill").args(["-s", signal, "--", &format!("-{group}")]).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).status();
        }
    }

    /// A started child's group, until the guard drops (the child was waited for).
    pub struct Member(u32);

    /// Starts `command` and adds its group to the live ones under the
    /// handler's lock; `Ok(None)` when a signal already stopped the run
    /// (nothing started).
    pub fn spawn(command: &mut Command) -> std::io::Result<Option<(Child, Member)>> {
        let mut live = live();
        if live.stopping {
            return Ok(None);
        }
        let child = command.spawn()?;
        live.groups.insert(child.id());
        let member = Member(child.id());
        Ok(Some((child, member)))
    }

    impl Drop for Member {
        fn drop(&mut self) {
            live().groups.remove(&self.0);
        }
    }
}

/// A started child and everything it starts, killed together on a timeout.
struct Tree {
    pid: u32,
    /// Windows: the child's own Job Object (nested in the run's), which also
    /// holds a grandchild whose parent already exited, where `taskkill /T`
    /// finds only the tree below a living process. The child joins it just
    /// after it starts: std cannot start it suspended without unsafe code, so
    /// a grandchild started within that instant is not in it; [`Tree::kill`]
    /// reaches that one through `taskkill /T` while the child still lives.
    #[cfg(windows)]
    job: Option<win32job::Job>,
}

impl Tree {
    fn of(child: &std::process::Child) -> Tree {
        Tree {
            pid: child.id(),
            #[cfg(windows)]
            job: {
                use std::os::windows::io::AsRawHandle;
                let handle = child.as_raw_handle().expose_provenance().cast_signed();
                win32job::Job::create().ok().filter(|job| job.assign_process(handle).is_ok())
            },
        }
    }

    /// Kills the tree. Unix kills its process group. Windows needs both ways:
    /// first `taskkill /T` from the still living child (it follows parent ids,
    /// so it finds a grandchild started before the child joined its job), then
    /// the child's job closes with `KILL_ON_JOB_CLOSE` set (a grandchild whose
    /// parent already exited, which `taskkill /T` cannot find).
    fn kill(self) {
        #[cfg(windows)]
        kill_tree(self.pid);
        self.finish();
    }

    /// After the leader exited, close its request-owned job without starting
    /// taskkill for every successful command. Unix still ends the group.
    fn finish(self) {
        #[cfg(unix)]
        kill_tree(self.pid);
        #[cfg(windows)]
        if let Some(job) = self.job {
            let mut limits = win32job::ExtendedLimitInfo::new();
            limits.limit_kill_on_job_close();
            // Closing the last handle ends every process in the job.
            let _ = job.set_extended_limit_info(&limits);
            drop(job);
        }
    }
}

#[derive(Clone)]
pub struct Cmd {
    program: PathBuf,
    args: Vec<OsString>,
    cwd: Option<PathBuf>,
    env_set: Vec<(OsString, OsString)>,
    env_remove: Vec<OsString>,
    stdin: Option<Vec<u8>>,
    timeout: Duration,
    control: Option<Control>,
}

#[derive(Debug, Default)]
pub struct Output {
    /// `None` when killed or the exit code is unknown.
    pub code: Option<i32>,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub timed_out: bool,
    pub ms: u64,
}

impl Output {
    pub fn ok(&self) -> bool {
        self.code == Some(0)
    }
    pub fn stdout_text(&self) -> String {
        String::from_utf8_lossy(&self.stdout).into_owned()
    }
    pub fn stderr_text(&self) -> String {
        String::from_utf8_lossy(&self.stderr).into_owned()
    }
    /// Last non-empty lines of stderr (else stdout), for a one-line message.
    pub fn tail(&self, lines: usize) -> String {
        let text = if self.stderr.iter().any(|b| !b.is_ascii_whitespace()) { self.stderr_text() } else { self.stdout_text() };
        let kept: Vec<&str> = text.lines().map(str::trim).filter(|l| !l.is_empty()).collect();
        let start = kept.len().saturating_sub(lines);
        kept[start..].join(" | ")
    }
}

impl Cmd {
    pub fn new(program: impl Into<PathBuf>) -> Cmd {
        Cmd {
            program: program.into(),
            args: Vec::new(),
            cwd: None,
            // Never let rustup install a toolchain a project pins.
            env_set: vec![("RUSTUP_AUTO_INSTALL".into(), "0".into())],
            env_remove: Vec::new(),
            stdin: None,
            timeout: Duration::from_secs(120),
            control: CONTROL.with_borrow(Clone::clone),
        }
    }
    pub fn arg(mut self, a: impl AsRef<OsStr>) -> Cmd {
        self.args.push(a.as_ref().to_os_string());
        self
    }
    pub fn args<I, S>(mut self, items: I) -> Cmd
    where
        I: IntoIterator<Item = S>,
        S: AsRef<OsStr>,
    {
        self.args.extend(items.into_iter().map(|a| a.as_ref().to_os_string()));
        self
    }
    pub fn cwd(mut self, dir: &Path) -> Cmd {
        self.cwd = Some(dir.to_path_buf());
        self
    }
    pub fn env(mut self, key: &str, value: impl AsRef<OsStr>) -> Cmd {
        self.env_set.push((key.into(), value.as_ref().to_os_string()));
        self
    }
    pub fn env_remove(mut self, key: &str) -> Cmd {
        self.env_remove.push(key.into());
        self
    }
    pub fn stdin(mut self, data: Vec<u8>) -> Cmd {
        self.stdin = Some(data);
        self
    }
    pub fn timeout(mut self, t: Duration) -> Cmd {
        self.timeout = t;
        self
    }
    /// Length of the command line in UTF-16 units, quoting included, to stay
    /// under the Windows limit.
    pub fn line_len(&self) -> usize {
        arg_len(self.program.as_os_str()) + self.args.iter().map(|a| arg_len(a)).sum::<usize>()
    }

    /// Runs the command once per chunk of `items` (appended after the other
    /// arguments), each chunk keeping the line under [`MAX_LINE`] (a batch
    /// file's `cmd.exe` line under its own, shorter limit).
    pub fn run_chunked<S: AsRef<OsStr>>(&self, items: &[S]) -> Result<Vec<Output>, String> {
        let parts = if is_batch(&self.program) {
            let fixed = batch_arg_len(self.program.as_os_str()) + self.args.iter().map(|a| batch_arg_len(a)).sum::<usize>();
            chunks_within(MAX_BATCH_LINE, batch_arg_len, fixed, items)
        } else {
            chunks(self.line_len(), items)
        };
        parts.into_iter().map(|chunk| self.clone().args(chunk).run()).collect()
    }

    pub fn run(self) -> Result<Output, String> {
        let started = Instant::now();
        if self.control.as_ref().is_some_and(Control::stopped) {
            return Err("request cancelled or timed out; no new process started".into());
        }
        let mut command = Command::new(&self.program);
        command.args(&self.args).stdin(if self.stdin.is_some() { Stdio::piped() } else { Stdio::null() }).stdout(Stdio::piped()).stderr(Stdio::piped());
        if let Some(dir) = &self.cwd {
            command.current_dir(dir);
        }
        for key in &self.env_remove {
            command.env_remove(key);
        }
        for (key, value) in &self.env_set {
            command.env(key, value);
        }
        #[cfg(windows)]
        {
            use std::os::windows::process::CommandExt;
            command.creation_flags(CREATE_NO_WINDOW);
        }
        // Its own process group, so a timeout can kill the whole tree.
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            command.process_group(0);
        }
        let cannot = |e: std::io::Error| format!("cannot start {}: {e}", self.program.display());
        // Its group is ended with the run on a signal; a run already stopping starts nothing.
        #[cfg(unix)]
        let (mut child, _member) =
            groups::spawn(&mut command).map_err(cannot)?.ok_or_else(|| format!("{}: not started, the run is stopping", self.program.display()))?;
        #[cfg(not(unix))]
        let mut child = command.spawn().map_err(cannot)?;
        let mut tree = Some(Tree::of(&child));

        let (tx, rx) = mpsc::channel::<(u8, Option<Vec<u8>>)>();
        if let Some(mut out) = child.stdout.take() {
            let tx = tx.clone();
            thread::spawn(move || pump(&mut out, 1, &tx));
        }
        if let Some(mut err) = child.stderr.take() {
            let tx = tx.clone();
            thread::spawn(move || pump(&mut err, 2, &tx));
        }
        drop(tx);
        if let (Some(mut pipe), Some(data)) = (child.stdin.take(), self.stdin) {
            thread::spawn(move || {
                let _ = pipe.write_all(&data);
            });
        }

        let mut output = Output::default();
        let mut open = 2u8;
        // A timeout too far ahead to name (`--timeout 18446744073709551615`) is no timeout.
        let deadline = started.checked_add(self.timeout);
        let status = loop {
            while let Ok(msg) = rx.try_recv() {
                take(&mut output, &mut open, msg);
            }
            match child.try_wait() {
                Ok(Some(status)) => break Some(status),
                Ok(None) => {}
                Err(_) => break None,
            }
            if deadline.is_some_and(|d| Instant::now() >= d) || self.control.as_ref().is_some_and(Control::stopped) {
                if let Some(tree) = tree.take() {
                    tree.kill();
                }
                let _ = child.kill();
                let _ = child.wait();
                output.timed_out = true;
                break None;
            }
            match rx.recv_timeout(Duration::from_millis(15)) {
                Ok(msg) => take(&mut output, &mut open, msg),
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                // Both pipes have ended, so the wait returns at once: the
                // child is polled every 15 ms instead of in a busy loop.
                Err(mpsc::RecvTimeoutError::Disconnected) => thread::sleep(Duration::from_millis(15)),
            }
        };
        let drain_until = Instant::now() + DRAIN_GRACE;
        while open > 0 {
            let left = drain_until.saturating_duration_since(Instant::now());
            if left.is_zero() || self.control.as_ref().is_some_and(Control::stopped) {
                break;
            }
            let wait = if self.control.is_some() { left.min(Duration::from_millis(15)) } else { left };
            match rx.recv_timeout(wait) {
                Ok(msg) => take(&mut output, &mut open, msg),
                Err(mpsc::RecvTimeoutError::Timeout) => {}
                Err(mpsc::RecvTimeoutError::Disconnected) => break,
            }
        }
        // MCP tools must not leave background descendants behind after the
        // command completes, even if the leader exited before cancellation.
        if self.control.is_some()
            && let Some(tree) = tree
        {
            tree.finish();
        }
        output.code = status.and_then(|s| s.code());
        output.ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        Ok(output)
    }
}

fn pump(reader: &mut impl Read, stream: u8, tx: &mpsc::Sender<(u8, Option<Vec<u8>>)>) {
    let mut buf = vec![0u8; 1 << 16];
    loop {
        match reader.read(&mut buf) {
            Ok(0) => break,
            Ok(n) => {
                if tx.send((stream, Some(buf[..n].to_vec()))).is_err() {
                    return;
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::Interrupted => {}
            Err(_) => break,
        }
    }
    let _ = tx.send((stream, None));
}

fn take(output: &mut Output, open: &mut u8, (stream, data): (u8, Option<Vec<u8>>)) {
    match data {
        Some(bytes) if stream == 1 => output.stdout.extend_from_slice(&bytes),
        Some(bytes) => output.stderr.extend_from_slice(&bytes),
        None => *open = open.saturating_sub(1),
    }
}

/// The child and everything it started; `Child::kill` alone leaves
/// grandchildren (rustc, `MSBuild` nodes) running.
fn kill_tree(pid: u32) {
    #[cfg(windows)]
    {
        let system = std::env::var_os("SystemRoot").map_or_else(|| PathBuf::from(r"C:\Windows"), PathBuf::from);
        // Killing is cleanup, not a request command: it must still run after
        // cancellation and must never recursively clean up another taskkill.
        let mut killer = Cmd::new(system.join("System32").join("taskkill.exe"));
        killer.control = None;
        let _ = killer.args(["/PID", &pid.to_string(), "/T", "/F"]).timeout(Duration::from_secs(10)).run();
    }
    #[cfg(unix)]
    {
        // The child leads its own process group (`process_group(0)` at spawn).
        let _ = Command::new("kill").args(["-KILL", "--", &format!("-{pid}")]).stdin(Stdio::null()).stdout(Stdio::null()).stderr(Stdio::null()).status();
    }
    #[cfg(not(any(windows, unix)))]
    {
        let _ = pid;
    }
}

/// An executable on PATH, else the first fallback that exists. See [`which_in`].
pub fn which(name: &str, fallbacks: &[PathBuf]) -> Option<PathBuf> {
    which_in(name, std::env::var_os("PATH").as_deref(), fallbacks)
}

/// `name` in the absolute folders of `path` (a PATH value), else the first
/// absolute fallback that exists (a relative one, from an empty HOME or
/// `CARGO_HOME`, would be looked up in the scanned folder). On Windows a name without an extension is
/// `<name>.exe` there; only when no folder and no fallback has one, the
/// `.bat` and `.cmd` shims npm installs (`ast-grep.cmd`) are looked for on
/// `path`, in the default PATHEXT order, so a found `.exe` never changes.
/// std runs a batch file through `cmd.exe` with its own quoting, and
/// refuses an argument it cannot quote.
fn which_in(name: &str, path: Option<&OsStr>, fallbacks: &[PathBuf]) -> Option<PathBuf> {
    let windows_name = cfg!(windows) && Path::new(name).extension().is_none();
    // The first PATH folder that holds one of `files` (in their order).
    let on_path = |files: &[String]| -> Option<PathBuf> {
        let mut dirs = std::env::split_paths(path?).filter(|dir| !dir.as_os_str().is_empty() && dir.is_absolute());
        dirs.find_map(|dir| files.iter().map(|f| dir.join(f)).find(|c| c.is_file()))
    };
    let program = if windows_name { format!("{name}.exe") } else { name.to_string() };
    let shims = || windows_name.then(|| on_path(&[format!("{name}.bat"), format!("{name}.cmd")])).flatten();
    on_path(&[program]).or_else(|| fallbacks.iter().find(|p| p.is_absolute() && p.is_file()).cloned()).or_else(shims)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[cfg(windows)]
    #[test]
    fn timeout_kills_and_reports() {
        let system = std::env::var_os("SystemRoot").map_or_else(|| PathBuf::from(r"C:\Windows"), PathBuf::from);
        let ping = system.join("System32").join("ping.exe");
        let out = Cmd::new(ping).args(["-n", "30", "127.0.0.1"]).timeout(Duration::from_millis(500)).run().unwrap();
        assert!(out.timed_out);
        assert!(out.ms < 10_000);
    }

    #[cfg(unix)]
    #[test]
    fn timeout_kills_the_process_group() {
        let dir = std::env::temp_dir().join(format!("mt-pgroup-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let pid_file = dir.join("pid");
        let script = format!("sleep 30 & echo $! > '{}'; wait", pid_file.display());
        let out = Cmd::new("sh").args(["-c", script.as_str()]).timeout(Duration::from_millis(500)).run().unwrap();
        assert!(out.timed_out);
        // A surviving grandchild would hold the pipes open for DRAIN_GRACE.
        assert!(out.ms < 2_500, "{} ms", out.ms);
        let pid = std::fs::read_to_string(&pid_file).unwrap().trim().to_string();
        let alive = || Command::new("kill").args(["-0", pid.as_str()]).stderr(Stdio::null()).status().is_ok_and(|s| s.success());
        let deadline = Instant::now() + Duration::from_secs(5);
        while alive() && Instant::now() < deadline {
            thread::sleep(Duration::from_millis(50));
        }
        assert!(!alive(), "grandchild {pid} survived the timeout");
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn chunks_stay_under_the_line_limit_and_keep_every_item() {
        // 600 paths of ~150 units (one with `ş`, one with quotes): ~94000 units in all.
        let items: Vec<String> = (0..600).map(|i| format!("deep/{}/ş\"q\\{i:04}.py", "x".repeat(140))).collect();
        let fixed = Cmd::new("C:/tools/ruff.exe").args(["check", "--output-format", "json"]).line_len();
        let parts = chunks(fixed, &items);
        assert!(parts.len() >= 4, "{}", parts.len());
        for p in &parts {
            assert_ne!(p.len(), 0);
            assert!(fixed + p.iter().map(|s| arg_len(s.as_ref())).sum::<usize>() <= MAX_LINE);
        }
        assert_eq!(parts.concat(), items, "every item once, in order");
        assert_eq!(chunks(fixed, &[] as &[String]).len(), 0);
        let huge = vec!["y".repeat(MAX_LINE + 10), "z".into()];
        assert_eq!(chunks(fixed, &huge).len(), 2, "an oversized item stands alone");
        assert_eq!(arg_len(OsStr::new("aş\"")), 3 + 1 + 3);
    }

    #[test]
    fn run_chunked_runs_a_long_list() {
        // This test binary lists tests by any number of filters: ~60000 units
        // on one line would fail on Windows (os error 206).
        let items: Vec<String> = (0..400).map(|i| format!("{}{i}", "p".repeat(150))).collect();
        let outs = Cmd::new(std::env::current_exe().unwrap()).args(["--list", "--format", "terse"]).run_chunked(&items).unwrap();
        assert!(outs.len() > 1 && outs.iter().all(Output::ok), "{}", outs.len());
    }

    #[test]
    fn missing_program_is_an_error_not_a_panic() {
        assert!(Cmd::new("definitely-not-a-program-modern-tara").run().is_err());
    }

    /// `--timeout 18446744073709551615` used to overflow `Instant + Duration` (a panic).
    #[test]
    fn a_timeout_too_far_ahead_is_no_timeout() {
        let out = Cmd::new(std::env::current_exe().unwrap()).args(["--list", "--format", "terse"]).timeout(Duration::MAX).run().unwrap();
        assert!(out.ok() && !out.timed_out);
    }

    /// npm installs `ast-grep.cmd`; only `.exe` used to be looked for. An
    /// `.exe` (on PATH, then in a fallback folder) still always wins.
    #[test]
    fn which_finds_batch_shims_on_windows_after_any_exe() {
        let dir = std::env::temp_dir().join(format!("mt-which-{}", std::process::id()));
        let (first, second, fallback) = (dir.join("first"), dir.join("second"), dir.join("fallback"));
        for d in [&first, &second, &fallback] {
            std::fs::create_dir_all(d).unwrap();
        }
        std::fs::write(first.join("shim-tool.cmd"), "@echo off\r\n").unwrap();
        std::fs::write(second.join("shim-tool.bat"), "@echo off\r\n").unwrap();
        std::fs::write(first.join("plain-tool"), "").unwrap();
        let path = std::env::join_paths([&first, &second]).unwrap();
        let exe = fallback.join("shim-tool.exe");
        if cfg!(windows) {
            assert_eq!(which_in("shim-tool", Some(&path), &[]), Some(first.join("shim-tool.cmd")), "the first PATH folder with a shim");
            std::fs::write(&exe, "").unwrap();
            assert_eq!(which_in("shim-tool", Some(&path), std::slice::from_ref(&exe)), Some(exe.clone()), "a fallback .exe before any shim");
            std::fs::write(second.join("shim-tool.exe"), "").unwrap();
            assert_eq!(which_in("shim-tool", Some(&path), std::slice::from_ref(&exe)), Some(second.join("shim-tool.exe")), "a PATH .exe first");
            assert_eq!(which_in("plain-tool", Some(&path), &[]), None, "no extension, no program on Windows");
        } else {
            assert_eq!(which_in("shim-tool", Some(&path), &[]), None, "no shim lookup off Windows");
            assert_eq!(which_in("plain-tool", Some(&path), &[]), Some(first.join("plain-tool")));
        }
        assert_eq!(which_in("none-such", None, std::slice::from_ref(&exe)).is_some(), exe.is_file(), "no PATH: the fallbacks");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// An empty HOME or `CARGO_HOME` makes a fallback like `.cargo/bin/cargo`:
    /// relative, so it would be found in (and run from) the scanned folder.
    #[test]
    fn which_never_takes_a_relative_fallback() {
        // `Cargo.toml` is a file in the test's working folder, the crate root.
        let relative = PathBuf::from("Cargo.toml");
        assert!(relative.is_file() && !relative.is_absolute());
        assert_eq!(which_in("whatever", None, std::slice::from_ref(&relative)), None);
        let absolute = std::env::current_dir().unwrap().join(&relative);
        assert_eq!(which_in("whatever", None, &[relative, absolute.clone()]), Some(absolute));
    }

    /// A shim runs through cmd.exe with its arguments intact, and chunked calls
    /// keep cmd.exe's line (8191) instead of `CreateProcess`'s.
    #[cfg(windows)]
    #[test]
    fn batch_shims_run_with_their_arguments_in_short_chunks() {
        let dir = std::env::temp_dir().join(format!("mt-shim-{}", std::process::id()));
        std::fs::create_dir_all(&dir).unwrap();
        let shim = dir.join("echo-args.cmd");
        std::fs::write(&shim, "@echo off\r\necho [%*]\r\n").unwrap();
        let out = Cmd::new(&shim).args(["a b", "100%", "c"]).run().unwrap();
        let text = out.stdout_text();
        assert!(out.ok() && text.contains("a b") && text.contains("100%") && text.contains(" c]"), "{text}");
        let items: Vec<String> = (0..120).map(|i| format!("{}{i}", "p".repeat(150))).collect();
        let outs = Cmd::new(&shim).arg("x").run_chunked(&items).unwrap();
        assert!(outs.len() >= 3 && outs.iter().all(Output::ok), "{} chunks", outs.len());
        let joined: String = outs.iter().map(Output::stdout_text).collect();
        assert!(items.iter().all(|i| joined.contains(i.as_str())), "every item once");
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Helper process for `killing_the_run_ends_its_tools`: ties its children
    /// to itself, starts a sleeper (this binary again) and waits.
    #[test]
    fn run_helper() {
        let Some(pid_file) = std::env::var_os("MT_RUN_HELPER") else { return };
        contain_children();
        let exe = std::env::current_exe().unwrap();
        let _ =
            Cmd::new(exe).args(["--exact", "proc::tests::sleeper_helper", "--nocapture"]).env("MT_SLEEPER", &pid_file).timeout(Duration::from_secs(90)).run();
    }

    /// The sleeper: writes its process id, then sleeps.
    #[test]
    fn sleeper_helper() {
        let Some(pid_file) = std::env::var_os("MT_SLEEPER") else { return };
        std::fs::write(PathBuf::from(&pid_file).with_extension("tmp"), std::process::id().to_string()).unwrap();
        std::fs::rename(PathBuf::from(&pid_file).with_extension("tmp"), &pid_file).unwrap();
        thread::sleep(Duration::from_secs(90));
    }

    /// Helper for `a_timeout_kills_a_grandchild_whose_parent_exited`: starts
    /// the middle helper, waits for it, then sleeps.
    #[test]
    fn orphan_parent_helper() {
        let Some(pid_file) = std::env::var_os("MT_ORPHAN_PARENT") else { return };
        let exe = std::env::current_exe().unwrap();
        let _ = Command::new(&exe).args(["--exact", "proc::tests::orphan_middle_helper", "--nocapture"]).env("MT_ORPHAN_MIDDLE", &pid_file).status();
        thread::sleep(Duration::from_secs(90));
    }

    /// Starts the sleeper, waits until it wrote its id, and exits: the
    /// sleeper's parent is gone.
    #[test]
    #[expect(clippy::zombie_processes, reason = "the sleeper must outlive this helper, its parent")]
    fn orphan_middle_helper() {
        let Some(pid_file) = std::env::var_os("MT_ORPHAN_MIDDLE") else { return };
        let exe = std::env::current_exe().unwrap();
        let _sleeper = Command::new(&exe).args(["--exact", "proc::tests::sleeper_helper", "--nocapture"]).env("MT_SLEEPER", &pid_file).spawn().unwrap();
        let until = Instant::now() + Duration::from_secs(30);
        while !Path::new(&pid_file).is_file() && Instant::now() < until {
            thread::sleep(Duration::from_millis(20));
        }
    }

    /// `taskkill /T` follows parent ids, so a grandchild whose parent had
    /// exited outlived the timeout on Windows; the child's Job Object holds it.
    #[test]
    fn a_timeout_kills_a_grandchild_whose_parent_exited() {
        let dir = std::env::temp_dir().join(format!("mt-orphan-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let pid_file = dir.join("sleeper.pid");
        let out = Cmd::new(std::env::current_exe().unwrap())
            .args(["--exact", "proc::tests::orphan_parent_helper", "--nocapture"])
            .env("MT_ORPHAN_PARENT", &pid_file)
            .timeout(Duration::from_secs(8))
            .run()
            .unwrap();
        assert!(out.timed_out, "{}", out.stderr_text());
        let pid = std::fs::read_to_string(&pid_file).expect("the sleeper never started");
        let until = Instant::now() + Duration::from_secs(10);
        while alive(&pid) && Instant::now() < until {
            thread::sleep(Duration::from_millis(100));
        }
        let survived = alive(&pid);
        if survived {
            kill_tree(pid.parse().unwrap());
        }
        let _ = std::fs::remove_dir_all(&dir);
        assert!(!survived, "grandchild {pid} outlived the timeout");
    }

    /// Helper for `a_grandchild_started_before_the_child_joined_its_job_is_killed`:
    /// starts the sleeper and stays alive as its parent.
    #[test]
    #[expect(clippy::zombie_processes, reason = "the test kills this helper's tree; the sleeper is never waited for here")]
    fn tree_parent_helper() {
        let Some(pid_file) = std::env::var_os("MT_TREE_PARENT") else { return };
        let exe = std::env::current_exe().unwrap();
        let _sleeper = Command::new(&exe).args(["--exact", "proc::tests::sleeper_helper", "--nocapture"]).env("MT_SLEEPER", &pid_file).spawn().unwrap();
        thread::sleep(Duration::from_secs(90));
    }

    /// On Windows the child joins its own job just after it starts, so a
    /// grandchild it starts in that instant is not in the job: closing the job
    /// alone left it running. Here the job is made after the grandchild started.
    #[test]
    fn a_grandchild_started_before_the_child_joined_its_job_is_killed() {
        let dir = std::env::temp_dir().join(format!("mt-prejob-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let pid_file = dir.join("sleeper.pid");
        let mut command = Command::new(std::env::current_exe().unwrap());
        command
            .args(["--exact", "proc::tests::tree_parent_helper", "--nocapture"])
            .env("MT_TREE_PARENT", &pid_file)
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        // As `Cmd::run` starts a tool: its own process group.
        #[cfg(unix)]
        {
            use std::os::unix::process::CommandExt;
            command.process_group(0);
        }
        let mut child = command.spawn().unwrap();
        let until = Instant::now() + Duration::from_secs(60);
        while !pid_file.is_file() && Instant::now() < until {
            thread::sleep(Duration::from_millis(20));
        }
        let pid = std::fs::read_to_string(&pid_file).unwrap_or_default();
        let tree = Tree::of(&child);
        tree.kill();
        let _ = child.kill();
        let _ = child.wait();
        assert!(!pid.is_empty(), "the sleeper never started");
        let until = Instant::now() + Duration::from_secs(10);
        while alive(&pid) && Instant::now() < until {
            thread::sleep(Duration::from_millis(100));
        }
        let survived = alive(&pid);
        if survived {
            kill_tree(pid.parse().unwrap());
        }
        let _ = std::fs::remove_dir_all(&dir);
        assert!(!survived, "grandchild {pid}, started before the child joined its job, outlived the kill");
    }

    /// Helper for `a_tool_ignoring_the_signal_is_killed_and_nothing_new_starts`:
    /// a tool that ignores SIGINT runs, the helper signals itself, then tries
    /// to start another tool and writes what happened.
    #[cfg(unix)]
    #[test]
    fn stubborn_helper() {
        let Some(dir) = std::env::var_os("MT_STUBBORN") else { return };
        let dir = PathBuf::from(dir);
        contain_children();
        let script = format!("trap '' INT TERM HUP QUIT; echo $$ > '{}'; while :; do sleep 1; done", dir.join("tool.pid").display());
        let tool = thread::spawn(move || Cmd::new("sh").args(["-c", script.as_str()]).timeout(Duration::from_secs(90)).run());
        let until = Instant::now() + Duration::from_secs(30);
        while !dir.join("tool.pid").is_file() && Instant::now() < until {
            thread::sleep(Duration::from_millis(20));
        }
        Command::new("kill").args(["-s", "INT", &std::process::id().to_string()]).status().unwrap();
        thread::sleep(Duration::from_millis(500));
        let late = Cmd::new("sh").args(["-c", &format!("touch '{}'", dir.join("late").display())]).run();
        std::fs::write(dir.join("late.txt"), late.map_or_else(|e| e, |_| "started".to_string())).unwrap();
        thread::sleep(Duration::from_secs(30));
        let _ = tool.join();
    }

    /// A tool that ignores the passed-on SIGINT is killed after [`STOP_GRACE`],
    /// and a tool asked for after the signal never starts.
    #[cfg(unix)]
    #[test]
    fn a_tool_ignoring_the_signal_is_killed_and_nothing_new_starts() {
        use std::os::unix::process::ExitStatusExt;
        let dir = std::env::temp_dir().join(format!("mt-stubborn-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let started = Instant::now();
        let status = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "proc::tests::stubborn_helper", "--nocapture"])
            .env("MT_STUBBORN", &dir)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .unwrap();
        let took = started.elapsed();
        let pid = std::fs::read_to_string(dir.join("tool.pid")).expect("the tool never started").trim().to_string();
        let until = Instant::now() + Duration::from_secs(5);
        while alive(&pid) && Instant::now() < until {
            thread::sleep(Duration::from_millis(50));
        }
        let survived = alive(&pid);
        if survived {
            kill_tree(pid.parse().unwrap());
        }
        let late = std::fs::read_to_string(dir.join("late.txt")).unwrap_or_default();
        let late_ran = dir.join("late").exists();
        let _ = std::fs::remove_dir_all(&dir);
        assert!(!survived, "tool {pid} ignored SIGINT and outlived the run");
        assert!(late.contains("not started, the run is stopping") && !late_ran, "a tool started after the signal: {late:?}");
        assert!(status.signal() == Some(2) || status.code() == Some(130), "{status:?}");
        assert!(took >= STOP_GRACE && took < Duration::from_secs(25), "{took:?}: the kill did not wait for the grace, or never came");
    }

    /// Helper for `a_second_signal_kills_the_tools_without_the_grace`: a tool
    /// that ignores SIGINT runs; the helper notes the time, signals itself,
    /// waits until the handler has taken that signal (a new tool is then
    /// refused: two signals still pending read as one), signals itself again
    /// and would then sleep on.
    #[cfg(unix)]
    #[test]
    fn double_signal_helper() {
        let Some(dir) = std::env::var_os("MT_DOUBLE_SIGNAL") else { return };
        let dir = PathBuf::from(dir);
        contain_children();
        let script = format!("trap '' INT TERM HUP QUIT; echo $$ > '{}'; while :; do sleep 1; done", dir.join("tool.pid").display());
        let tool = thread::spawn(move || Cmd::new("sh").args(["-c", script.as_str()]).timeout(Duration::from_secs(90)).run());
        let until = Instant::now() + Duration::from_secs(30);
        while !dir.join("tool.pid").is_file() && Instant::now() < until {
            thread::sleep(Duration::from_millis(20));
        }
        let now = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis();
        std::fs::write(dir.join("sent"), now.to_string()).unwrap();
        let me = std::process::id().to_string();
        Command::new("kill").args(["-s", "INT", &me]).status().unwrap();
        let until = Instant::now() + Duration::from_secs(10);
        while Cmd::new("true").run().is_ok() && Instant::now() < until {
            thread::sleep(Duration::from_millis(10));
        }
        Command::new("kill").args(["-s", "INT", &me]).status().unwrap();
        thread::sleep(Duration::from_secs(30));
        let _ = tool.join();
    }

    /// A second signal (Ctrl+C again) ends the wait for the tools at once:
    /// the run ends well before [`STOP_GRACE`], and the tool is killed.
    #[cfg(unix)]
    #[test]
    fn a_second_signal_kills_the_tools_without_the_grace() {
        use std::os::unix::process::ExitStatusExt;
        let dir = std::env::temp_dir().join(format!("mt-double-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let status = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "proc::tests::double_signal_helper", "--nocapture"])
            .env("MT_DOUBLE_SIGNAL", &dir)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .status()
            .unwrap();
        let ended = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).unwrap().as_millis();
        let sent: u128 = std::fs::read_to_string(dir.join("sent")).expect("the helper never signalled").trim().parse().unwrap();
        let pid = std::fs::read_to_string(dir.join("tool.pid")).expect("the tool never started").trim().to_string();
        let until = Instant::now() + Duration::from_secs(5);
        while alive(&pid) && Instant::now() < until {
            thread::sleep(Duration::from_millis(50));
        }
        let survived = alive(&pid);
        if survived {
            kill_tree(pid.parse().unwrap());
        }
        let _ = std::fs::remove_dir_all(&dir);
        assert!(!survived, "tool {pid} outlived the second signal");
        assert!(status.signal() == Some(2) || status.code() == Some(130), "{status:?}");
        let took = Duration::from_millis(u64::try_from(ended.saturating_sub(sent)).unwrap_or(u64::MAX));
        assert!(took < STOP_GRACE, "{took:?} from the first signal: the second one did not cut the grace short");
    }

    fn alive(pid: &str) -> bool {
        if cfg!(windows) {
            let system = std::env::var_os("SystemRoot").map_or_else(|| PathBuf::from(r"C:\Windows"), PathBuf::from);
            let filter = format!("PID eq {pid}");
            let out = Command::new(system.join("System32").join("tasklist.exe")).args(["/FI", filter.as_str(), "/NH", "/FO", "CSV"]).output().unwrap();
            String::from_utf8_lossy(&out.stdout).contains(&format!("\"{pid}\""))
        } else {
            Command::new("kill").args(["-0", pid]).stderr(Stdio::null()).status().is_ok_and(|s| s.success())
        }
    }

    /// A run that is killed (Windows: `TerminateProcess`, as `taskkill /F` or
    /// a CI cancel) or interrupted (Unix: SIGINT, as Ctrl+C) used to leave its
    /// tools running: here the sleeper must end with the run.
    #[test]
    fn killing_the_run_ends_its_tools() {
        let dir = std::env::temp_dir().join(format!("mt-contain-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).unwrap();
        let pid_file = dir.join("sleeper.pid");
        let mut helper = Command::new(std::env::current_exe().unwrap())
            .args(["--exact", "proc::tests::run_helper", "--nocapture"])
            .env("MT_RUN_HELPER", &pid_file)
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let started = Instant::now();
        while !pid_file.is_file() && started.elapsed() < Duration::from_secs(60) {
            thread::sleep(Duration::from_millis(50));
        }
        let pid = std::fs::read_to_string(&pid_file).unwrap_or_else(|_| {
            let _ = helper.kill();
            panic!("the sleeper never started")
        });
        assert!(alive(&pid), "sleeper {pid} is not running");
        if cfg!(windows) {
            helper.kill().unwrap();
        } else {
            Command::new("kill").args(["-s", "INT", &helper.id().to_string()]).status().unwrap();
        }
        let _ = helper.wait();
        let until = Instant::now() + Duration::from_secs(10);
        while alive(&pid) && Instant::now() < until {
            thread::sleep(Duration::from_millis(100));
        }
        let survived = alive(&pid);
        if survived {
            kill_tree(pid.parse().unwrap());
        }
        let _ = std::fs::remove_dir_all(&dir);
        assert!(!survived, "sleeper {pid} outlived the run");
    }
}
