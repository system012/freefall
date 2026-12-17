//! The bundled brain (public #1213).
//!
//! The MSI puts the client in `bin\` (on PATH) and the brain's Python one
//! folder up, in `brain\python\`. A client started by hand connected to a
//! brain nobody had started and stopped at "connection refused". Now, when
//! nothing listens at `--brain` and the bundled brain is there, the client
//! starts it, waits until it listens, and stops it when the run ends, as the
//! Linux AppImage's AppRun does. If the brain exits first, or never listens,
//! the error carries the brain's own output.
//!
//! OS-neutral: the tests stand a shell script in for the brain's Python.

use std::io::{BufRead, BufReader, Read};
use std::net::{SocketAddr, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, ExitStatus, Stdio};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant};

/// How long a brain may take to listen. Its first start can be slow while
/// Windows scans the files; the Start menu entry waits as long.
pub const START_WAIT: Duration = Duration::from_secs(60);
/// The most brain output lines kept for an error (the last ones).
const KEEP_LINES: usize = 200;

/// The bundled brain's Python for the client at `exe`:
/// `<install>\bin\freefall-windows.exe` -> `<install>\brain\python\python.exe`.
/// None outside an install (a cargo build, a copied binary).
pub fn bundled_python(exe: &Path) -> Option<PathBuf> {
    let python = exe.parent()?.parent()?.join("brain").join("python").join("python.exe");
    python.is_file().then_some(python)
}

/// Optional CLI arguments and environment overrides forwarded when launching
/// the bundled brain.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct BrainLaunchOptions {
    pub provider: Option<String>,
    pub decider: Option<String>,
    pub stt: Option<String>,
    pub stt_language: Option<String>,
    pub live_provider: Option<String>,
    pub tts: Option<String>,
    /// Optional owner secret passed to the brain via `FREEFALL_OWNER_TOKEN` so
    /// the launching desktop app can prove ownership (required for Drive mode).
    pub owner_token: Option<String>,
}

/// The brain command `freefall-brain.cmd` runs, on `addr`.
pub fn command(python: &Path, addr: SocketAddr) -> Command {
    command_with_options(python, addr, &BrainLaunchOptions::default())
}

/// [`command`] with optional `--provider`, `--decider`, `--stt`, and
/// `--stt-language` flags plus `FREEFALL_LIVE_PROVIDER` and `FREEFALL_TTS`
/// environment variables applied when present and non-empty.
pub fn command_with_options(python: &Path, addr: SocketAddr, opts: &BrainLaunchOptions) -> Command {
    let mut cmd = Command::new(python);
    // -I: isolated, so user site-packages, PYTHONPATH and PYTHONUSERBASE
    // cannot load code into the brain (as freefall-brain.cmd).
    cmd.args(["-I", "-B", "-m", "freefall.cli", "serve", "--host"])
        .arg(addr.ip().to_string())
        .arg("--port")
        .arg(addr.port().to_string());
    if let Some(provider) = opts.provider.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        cmd.arg("--provider").arg(provider);
    }
    if let Some(decider) = opts.decider.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        cmd.arg("--decider").arg(decider);
    }
    if let Some(stt) = opts.stt.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        cmd.arg("--stt").arg(stt);
    }
    if let Some(lang) = opts.stt_language.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        cmd.arg("--stt-language").arg(lang);
    }
    if let Some(live) = opts.live_provider.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        cmd.env("FREEFALL_LIVE_PROVIDER", live);
    }
    if let Some(tts) = opts.tts.as_deref().map(str::trim).filter(|s| !s.is_empty()) {
        cmd.env("FREEFALL_TTS", tts);
    }
    // The brain exits when its stdin closes: when this client exits,
    // even if it crashes, so no brain outlives the run.
    cmd.env("FREEFALL_EXIT_WITH_APP", "1");
    // A brain given an owner token serves only the app holding it.
    if let Some(tok) = opts.owner_token.as_deref().map(str::trim).filter(|s| s.len() >= 32) {
        cmd.env("FREEFALL_OWNER_TOKEN", tok);
    } else {
        cmd.env_remove("FREEFALL_OWNER_TOKEN");
    }
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

/// [`command`] with stored provider API keys from `store` injected into the
/// child environment when not already set. Secret values are never logged or
/// written to disk.
pub fn command_with_creds(
    python: &Path,
    addr: SocketAddr,
    store: &dyn crate::cred::CredStore,
    env_present: &dyn Fn(&str) -> bool,
) -> Command {
    command_with_creds_and_options(python, addr, store, env_present, &BrainLaunchOptions::default())
}

/// [`command_with_options`] with stored provider API keys from `store` injected
/// into the child environment when not already set.
pub fn command_with_creds_and_options(
    python: &Path,
    addr: SocketAddr,
    store: &dyn crate::cred::CredStore,
    env_present: &dyn Fn(&str) -> bool,
    opts: &BrainLaunchOptions,
) -> Command {
    let mut cmd = command_with_options(python, addr, opts);
    for (k, v) in crate::cred::collect_provider_keys(store, env_present) {
        cmd.env(k, v);
    }
    cmd
}

/// Whether something accepts connections at `addr`.
pub fn listening(addr: SocketAddr) -> bool {
    TcpStream::connect_timeout(&addr, Duration::from_millis(300)).is_ok()
}

/// Polls until nothing listens on `addr`, up to `wait`.
///
/// Returns `true` once the port stops accepting connections before the deadline,
/// or `false` if something is still listening when `wait` elapses.
pub fn wait_until_stopped(addr: SocketAddr, wait: Duration) -> bool {
    let start = Instant::now();
    loop {
        if !listening(addr) {
            return true;
        }
        if start.elapsed() >= wait {
            return false;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
}

/// A brain this client started. Dropping it stops the brain.
pub struct StartedBrain {
    child: Child,
    output: Arc<Mutex<Vec<String>>>,
    readers: Vec<JoinHandle<()>>,
}

impl StartedBrain {
    /// Start `cmd` and wait up to `wait` for it to listen at `addr`. The
    /// error says why it did not, with what the brain printed.
    pub fn start(mut cmd: Command, addr: SocketAddr, wait: Duration) -> Result<Self, String> {
        let mut child = cmd
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|e| {
                format!(
                    "cannot start the bundled brain ({}): {e}",
                    cmd.get_program().to_string_lossy()
                )
            })?;
        let output = Arc::new(Mutex::new(Vec::new()));
        let mut readers = Vec::new();
        if let Some(out) = child.stdout.take() {
            readers.push(read_lines(out, output.clone()));
        }
        if let Some(err) = child.stderr.take() {
            readers.push(read_lines(err, output.clone()));
        }
        let mut brain = StartedBrain { child, output, readers };
        let start = Instant::now();
        loop {
            if let Ok(Some(status)) = brain.child.try_wait() {
                brain.stop();
                return Err(format!(
                    "the brain exited ({}) before it listened on {addr}.{}",
                    describe(status),
                    brain.printed()
                ));
            }
            if listening(addr) {
                return Ok(brain);
            }
            if start.elapsed() >= wait {
                brain.stop();
                return Err(format!(
                    "the brain did not listen on {addr} within {} s, so it was stopped.{}",
                    wait.as_secs(),
                    brain.printed()
                ));
            }
            std::thread::sleep(Duration::from_millis(200));
        }
    }

    /// The brain's notes so far (missing keys, the checker it fell back to).
    pub fn notes(&self) -> Vec<String> {
        let lines = self.output.lock().unwrap_or_else(|e| e.into_inner());
        lines.iter().filter(|l| l.starts_with("note:")).cloned().collect()
    }

    /// When the brain has exited during the run: why, with its output.
    pub fn exited(&mut self) -> Option<String> {
        let status = self.child.try_wait().ok().flatten()?;
        self.stop();
        Some(format!(
            "the brain exited ({}) during the run.{}",
            describe(status),
            self.printed()
        ))
    }

    /// Stop the brain and collect the rest of its output. Safe to repeat.
    fn stop(&mut self) {
        drop(self.child.stdin.take());
        let _ = self.child.kill();
        let _ = self.child.wait();
        for reader in self.readers.drain(..) {
            let _ = reader.join();
        }
    }

    /// What the brain printed, one `brain:` line each, for an error.
    fn printed(&self) -> String {
        let lines = self.output.lock().unwrap_or_else(|e| e.into_inner());
        if lines.is_empty() {
            return " It printed nothing.".into();
        }
        let mut text = String::from(" Its output:");
        for line in lines.iter() {
            text.push_str("\nbrain: ");
            text.push_str(line);
        }
        text
    }
}

impl Drop for StartedBrain {
    fn drop(&mut self) {
        self.stop();
    }
}

fn read_lines(stream: impl Read + Send + 'static, output: Arc<Mutex<Vec<String>>>) -> JoinHandle<()> {
    std::thread::spawn(move || {
        let mut reader = BufReader::new(stream);
        let mut buf = Vec::new();
        while matches!(reader.read_until(b'\n', &mut buf), Ok(n) if n > 0) {
            let line = String::from_utf8_lossy(&buf).trim_end().to_string();
            buf.clear();
            let mut lines = output.lock().unwrap_or_else(|e| e.into_inner());
            lines.push(line);
            if lines.len() > KEEP_LINES {
                lines.remove(0);
            }
        }
    })
}

fn describe(status: ExitStatus) -> String {
    match status.code() {
        Some(code) => format!("exit code {code}"),
        None => "stopped by a signal".into(),
    }
}

/// Before a run: if nothing listens at `url` and this client is the one in
/// an install, start the bundled brain. `Ok(None)` when a brain (or anything
/// else) already listens, or there is no bundled brain: the run then
/// connects, or says it cannot reach the brain, as before.
pub fn ensure(url: &str, exe: &Path, wait: Duration) -> Result<Option<StartedBrain>, String> {
    ensure_with_options(url, exe, wait, &BrainLaunchOptions::default())
}

/// [`ensure`] with explicit [`BrainLaunchOptions`] forwarded as brain CLI flags.
pub fn ensure_with_options(
    url: &str,
    exe: &Path,
    wait: Duration,
    opts: &BrainLaunchOptions,
) -> Result<Option<StartedBrain>, String> {
    let addr = freefall_client_core::transport::loopback_addr(url)?;
    if listening(addr) {
        return Ok(None);
    }
    let Some(python) = bundled_python(exe) else {
        return Ok(None);
    };
    eprintln!("No brain is running at {addr}: starting the bundled brain. It stops when this run ends.");
    let store = crate::cred::default_store();
    let cmd = command_with_creds_and_options(&python, addr, store.as_ref(), &|k| std::env::var_os(k).is_some(), opts);
    StartedBrain::start(cmd, addr, wait).map(Some)
}

/// The hint added to "cannot reach the brain" when this client did not
/// start one (no bundled brain next to it, or a brain that stopped).
pub const START_HINT: &str = "Start the brain first: run freefall-brain.cmd in another terminal and leave it open, \
     or start Freefall from the Start menu. If you pass --brain with another port, give the brain the same port \
     (freefall-brain.cmd --port N).";

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;

    fn free_addr() -> SocketAddr {
        TcpListener::bind("127.0.0.1:0").unwrap().local_addr().unwrap()
    }

    #[test]
    fn the_bundled_python_is_one_folder_above_bin() {
        let root = std::env::temp_dir().join(format!("freefall-brain-layout-{}", std::process::id()));
        let python = root.join("brain").join("python");
        std::fs::create_dir_all(&python).unwrap();
        std::fs::create_dir_all(root.join("bin")).unwrap();
        let exe = root.join("bin").join("freefall-windows.exe");
        assert_eq!(bundled_python(&exe), None, "no python.exe yet");
        std::fs::write(python.join("python.exe"), b"").unwrap();
        assert_eq!(bundled_python(&exe), Some(python.join("python.exe")));
        assert_eq!(bundled_python(Path::new("freefall-windows.exe")), None);
        std::fs::remove_dir_all(&root).unwrap();
    }

    #[test]
    fn the_command_is_freefall_brain_cmd_on_the_clients_port() {
        let addr: SocketAddr = "127.0.0.1:8799".parse().unwrap();
        let cmd = command(Path::new("python.exe"), addr);
        let args: Vec<_> = cmd.get_args().map(|a| a.to_string_lossy().into_owned()).collect();
        assert_eq!(
            args,
            [
                "-I",
                "-B",
                "-m",
                "freefall.cli",
                "serve",
                "--host",
                "127.0.0.1",
                "--port",
                "8799"
            ]
        );
        let envs: Vec<_> = cmd.get_envs().collect();
        assert!(envs.contains(&("FREEFALL_EXIT_WITH_APP".as_ref(), Some("1".as_ref()))));
        assert!(envs.contains(&("FREEFALL_OWNER_TOKEN".as_ref(), None)));
    }

    #[test]
    fn command_with_options_forwards_non_empty_cli_flags_and_creds() {
        use crate::cred::{CredStore, MemoryCredStore};

        let store = MemoryCredStore::new();
        store.set("ANTHROPIC_API_KEY", "sk-ant-test").unwrap();
        let addr: SocketAddr = "127.0.0.1:8799".parse().unwrap();
        let opts = BrainLaunchOptions {
            provider: Some("anthropic:claude-sonnet-4-5".into()),
            decider: Some(" local ".into()),
            stt: Some("parakeet:v3".into()),
            stt_language: Some("  en  ".into()),
            live_provider: Some("openai-realtime:gpt-realtime-2.1".into()),
            tts: Some("openai:gpt-4o-mini-tts".into()),
            owner_token: None,
        };
        let cmd = command_with_creds_and_options(Path::new("python.exe"), addr, &store, &|_| false, &opts);
        let args: Vec<_> = cmd.get_args().map(|a| a.to_string_lossy().into_owned()).collect();
        assert_eq!(
            args,
            [
                "-I",
                "-B",
                "-m",
                "freefall.cli",
                "serve",
                "--host",
                "127.0.0.1",
                "--port",
                "8799",
                "--provider",
                "anthropic:claude-sonnet-4-5",
                "--decider",
                "local",
                "--stt",
                "parakeet:v3",
                "--stt-language",
                "en",
            ]
        );
        let envs: Vec<_> = cmd.get_envs().collect();
        assert!(envs.contains(&("ANTHROPIC_API_KEY".as_ref(), Some("sk-ant-test".as_ref()))));
        assert!(envs.contains(&(
            "FREEFALL_LIVE_PROVIDER".as_ref(),
            Some("openai-realtime:gpt-realtime-2.1".as_ref())
        )));
        assert!(envs.contains(&("FREEFALL_TTS".as_ref(), Some("openai:gpt-4o-mini-tts".as_ref()))));

        // Blank / whitespace-only options must be omitted.
        let blank = BrainLaunchOptions {
            provider: Some("   ".into()),
            decider: Some("".into()),
            stt: Some("".into()),
            stt_language: None,
            live_provider: Some("  ".into()),
            tts: Some("".into()),
            owner_token: None,
        };
        let cmd_blank = command_with_options(Path::new("python.exe"), addr, &blank);
        let blank_args: Vec<_> = cmd_blank.get_args().map(|a| a.to_string_lossy().into_owned()).collect();
        assert_eq!(
            blank_args,
            [
                "-I",
                "-B",
                "-m",
                "freefall.cli",
                "serve",
                "--host",
                "127.0.0.1",
                "--port",
                "8799"
            ]
        );
        let blank_envs: Vec<_> = cmd_blank.get_envs().collect();
        assert!(
            !blank_envs
                .iter()
                .any(|(k, _)| *k == std::ffi::OsStr::new("FREEFALL_LIVE_PROVIDER"))
        );
        assert!(
            !blank_envs
                .iter()
                .any(|(k, _)| *k == std::ffi::OsStr::new("FREEFALL_TTS"))
        );
    }

    #[test]
    fn wait_until_stopped_observes_port_release() {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        assert!(listening(addr));
        assert!(!wait_until_stopped(addr, Duration::from_millis(80)));
        drop(listener);
        assert!(wait_until_stopped(addr, Duration::from_secs(2)));
    }

    #[test]
    fn injects_stored_provider_keys_without_overriding_existing_env() {
        use crate::cred::{CredStore, MemoryCredStore};

        let store = MemoryCredStore::new();
        store.set("OPENAI_API_KEY", "sk-from-cred").unwrap();
        store.set("GEMINI_API_KEY", "gm-from-cred").unwrap();
        let addr: SocketAddr = "127.0.0.1:8799".parse().unwrap();
        let cmd = command_with_creds(Path::new("python.exe"), addr, &store, &|k| k == "OPENAI_API_KEY");
        let envs: Vec<_> = cmd.get_envs().collect();
        assert!(envs.contains(&("GEMINI_API_KEY".as_ref(), Some("gm-from-cred".as_ref()))));
        assert!(
            !envs.iter().any(|(k, _)| *k == std::ffi::OsStr::new("OPENAI_API_KEY")),
            "existing env var must not be overwritten"
        );
    }

    #[test]
    fn nothing_starts_outside_an_install_or_when_a_brain_listens() {
        let exe = Path::new("freefall-windows.exe");
        let addr = free_addr();
        assert!(
            ensure(&format!("ws://{addr}/v1/session"), exe, START_WAIT)
                .unwrap()
                .is_none()
        );
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let url = format!("ws://{}/v1/session", listener.local_addr().unwrap());
        assert!(ensure(&url, exe, START_WAIT).unwrap().is_none());
        assert!(ensure("ws://example.com:8765/v1/session", exe, START_WAIT).is_err());
    }

    #[test]
    fn a_missing_brain_program_says_so() {
        let err = StartedBrain::start(Command::new("freefall-no-such-python"), free_addr(), START_WAIT)
            .err()
            .unwrap();
        assert!(
            err.starts_with("cannot start the bundled brain (freefall-no-such-python):"),
            "{err}"
        );
    }

    #[cfg(unix)]
    fn sh(script: &str) -> Command {
        let mut cmd = Command::new("sh");
        cmd.args(["-c", script]);
        cmd
    }

    #[cfg(unix)]
    #[test]
    fn a_brain_that_exits_at_once_reports_its_own_output() {
        let cmd = sh("echo 'brain python: test'; echo 'ModuleNotFoundError: No module named freefall' >&2; exit 3");
        let addr = free_addr();
        let err = StartedBrain::start(cmd, addr, START_WAIT).err().unwrap();
        assert!(
            err.starts_with(&format!("the brain exited (exit code 3) before it listened on {addr}.")),
            "{err}"
        );
        assert!(
            err.contains("\nbrain: ModuleNotFoundError: No module named freefall"),
            "{err}"
        );
        assert!(err.contains("\nbrain: brain python: test"), "{err}");
    }

    #[cfg(unix)]
    #[test]
    fn a_silent_brain_that_never_listens_is_stopped() {
        let start = Instant::now();
        let err = StartedBrain::start(sh("exec sleep 30"), free_addr(), Duration::from_millis(500))
            .err()
            .unwrap();
        assert!(err.contains("did not listen"), "{err}");
        assert!(err.ends_with("It printed nothing."), "{err}");
        assert!(start.elapsed() < Duration::from_secs(10), "stopped, not waited out");
    }

    #[cfg(unix)]
    #[test]
    fn a_listening_brain_is_used_and_stopped_on_drop() {
        // A stand-in brain that prints a note and then listens until killed.
        let addr = free_addr();
        let script = format!(
            "echo 'note: model x needs KEY, which is not set'; \
             exec python3 -c 'import socket, time; s = socket.socket(); \
             s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1); s.bind((\"127.0.0.1\", {})); s.listen(); time.sleep(60)'",
            addr.port()
        );
        let mut brain = StartedBrain::start(sh(&script), addr, Duration::from_secs(20)).unwrap();
        assert_eq!(brain.notes(), ["note: model x needs KEY, which is not set"]);
        assert!(brain.exited().is_none(), "still running");
        drop(brain);
        assert!(!listening(addr), "the brain stopped with the run");
    }

    #[cfg(unix)]
    #[test]
    fn a_brain_that_dies_during_the_run_says_why() {
        let addr = free_addr();
        let script = format!(
            "exec python3 -c 'import socket, sys, time; s = socket.socket(); \
             s.setsockopt(socket.SOL_SOCKET, socket.SO_REUSEADDR, 1); s.bind((\"127.0.0.1\", {})); s.listen(); \
             time.sleep(1); print(\"error: boom\", file=sys.stderr); sys.exit(4)'",
            addr.port()
        );
        let mut brain = StartedBrain::start(sh(&script), addr, Duration::from_secs(20)).unwrap();
        let deadline = Instant::now() + Duration::from_secs(20);
        let why = loop {
            if let Some(why) = brain.exited() {
                break why;
            }
            assert!(Instant::now() < deadline, "the stand-in brain should exit");
            std::thread::sleep(Duration::from_millis(100));
        };
        assert_eq!(
            why,
            "the brain exited (exit code 4) during the run. Its output:\nbrain: error: boom"
        );
    }
}
