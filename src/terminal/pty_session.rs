use std::io::{Read, Write};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::thread;

use portable_pty::{native_pty_system, CommandBuilder, PtySize};
use vte::Parser;

use super::terminal_state::{TerminalState, VteHandler};

pub struct PtySession {
    pub state: Arc<Mutex<TerminalState>>,
    pub dirty: Arc<AtomicBool>,
    /// Set by the reader thread when the terminal rings the bell, cleared by drain_bells.
    pub bell: Arc<AtomicBool>,
    /// PID of the shell process — used for cwd lookup when OSC 7 hasn't fired.
    pub pid: Option<u32>,
    /// Physical pixel dimensions of the pane — used to size the render buffer
    /// exactly so Slint doesn't need to scale it (which causes blurry artifacts).
    pub phys_w: usize,
    pub phys_h: usize,
    /// Set by the wait thread when the child process exits.
    pub exited:       Arc<AtomicBool>,
    /// Set to true if the process exited with status 0, false otherwise.
    pub exit_success: Arc<AtomicBool>,
    /// Milliseconds since UNIX_EPOCH of the last `write_input` call.
    /// Used to detect recent user interaction for render-throttle bypass.
    pub last_input_ms: Arc<AtomicU64>,
    writer: Box<dyn Write + Send>,
    master: Box<dyn portable_pty::MasterPty + Send>,
}

impl PtySession {
    pub fn spawn(cols: u16, rows: u16, shell: &str, cwd: Option<&str>) -> Self {
        let mut cmd = CommandBuilder::new(shell);
        Self::set_env(&mut cmd, cwd);
        Self::launch(cols, rows, cmd, &[])
    }

    /// Spawn a shell with `pre_bytes` injected into the terminal state before
    /// the reader thread starts — guaranteed to appear before any shell output.
    pub fn spawn_with_banner(cols: u16, rows: u16, shell: &str, cwd: Option<&str>, pre_bytes: &[u8]) -> Self {
        let mut cmd = CommandBuilder::new(shell);
        Self::set_env(&mut cmd, cwd);
        Self::launch(cols, rows, cmd, pre_bytes)
    }

    /// Spawn with an explicit program + argument list and optional extra env vars.
    pub fn spawn_cmd(cols: u16, rows: u16, program: &str, args: &[&str],
                     cwd: Option<&str>, extra_env: &[(&str, &str)]) -> Self {
        let mut cmd = CommandBuilder::new(program);
        for arg in args {
            cmd.arg(arg);
        }
        Self::set_env(&mut cmd, cwd);
        for (k, v) in extra_env {
            cmd.env(k, v);
        }
        Self::launch(cols, rows, cmd, &[])
    }

    /// Apply standard environment variables to a CommandBuilder.
    fn set_env(cmd: &mut CommandBuilder, cwd: Option<&str>) {
        cmd.env("TERM", "xterm-256color");
        cmd.env("COLORTERM", "truecolor");
        // Explicitly propagate STARSHIP_CONFIG so shells pick up Mado's theme palette
        // even if the PTY system doesn't inherit the full parent environment.
        if let Ok(sc) = std::env::var("STARSHIP_CONFIG") {
            cmd.env("STARSHIP_CONFIG", sc);
        }
        if let Some(dir) = cwd {
            cmd.cwd(dir);
        }
    }

    fn launch(cols: u16, rows: u16, cmd: CommandBuilder, pre_bytes: &[u8]) -> Self {
        let pty_system = native_pty_system();
        let pair = pty_system.openpty(PtySize {
            rows,
            cols,
            pixel_width: 0,
            pixel_height: 0,
        }).expect("openpty failed");

        let program = cmd.get_argv().first()
            .map(|p| p.to_string_lossy().into_owned())
            .unwrap_or_default();

        let exited:       Arc<AtomicBool> = Arc::new(AtomicBool::new(false));
        let exit_success: Arc<AtomicBool> = Arc::new(AtomicBool::new(true));

        // A missing or broken program (e.g. a mistyped plugin command) must not
        // take down the whole app: show the error in the pane and mark it as
        // exited with failure instead.
        let mut spawn_error: Option<String> = None;
        let pid = match pair.slave.spawn_command(cmd) {
            Ok(mut child) => {
                let pid = child.process_id();
                let exited_w       = Arc::clone(&exited);
                let exit_success_w = Arc::clone(&exit_success);
                thread::spawn(move || {
                    if let Ok(status) = child.wait() {
                        exit_success_w.store(status.success(), Ordering::Relaxed);
                    }
                    exited_w.store(true, Ordering::Relaxed);
                });
                pid
            }
            Err(e) => {
                eprintln!("mado: could not start '{program}': {e}");
                spawn_error = Some(format!("\x1b[31mmado: could not start '{program}'\x1b[0m\r\n{e}\r\n"));
                exit_success.store(false, Ordering::Relaxed);
                exited.store(true, Ordering::Relaxed);
                None
            }
        };

        // Drop slave after spawning so the master gets EOF when child exits
        drop(pair.slave);

        let state = Arc::new(Mutex::new(TerminalState::new(cols as usize, rows as usize)));
        let dirty = Arc::new(AtomicBool::new(true));
        let bell  = Arc::new(AtomicBool::new(false));
        let writer = pair.master.take_writer().expect("take_writer failed");

        // Inject pre_bytes BEFORE the reader thread starts — no contention possible.
        let error_bytes = spawn_error.as_deref().unwrap_or("").as_bytes();
        if !pre_bytes.is_empty() || !error_bytes.is_empty() {
            let mut parser = Parser::new();
            let mut st = state.lock().unwrap();
            let mut handler = VteHandler(&mut *st);
            for &b in pre_bytes.iter().chain(error_bytes) {
                parser.advance(&mut handler, b);
            }
            dirty.store(true, Ordering::Relaxed);
        }

        // Background reader thread — lock once per buffer read (not per byte).
        {
            let state = Arc::clone(&state);
            let dirty = Arc::clone(&dirty);
            let bell  = Arc::clone(&bell);
            let mut reader = pair.master.try_clone_reader().expect("clone_reader failed");
            thread::spawn(move || {
                let mut parser = Parser::new();
                let mut buf = [0u8; 4096];
                loop {
                    match reader.read(&mut buf) {
                        Ok(0) | Err(_) => break,
                        Ok(n) => {
                            {
                                let mut st = state.lock().unwrap();
                                let mut handler = VteHandler(&mut *st);
                                for &b in &buf[..n] {
                                    parser.advance(&mut handler, b);
                                }
                                if st.bell {
                                    st.bell = false;
                                    bell.store(true, Ordering::Relaxed);
                                }
                            }
                            dirty.store(true, Ordering::Relaxed);
                        }
                    }
                }
            });
        }

        let phys_w = cols as usize; // placeholder; registry sets real values after spawn
        let phys_h = rows as usize;
        let last_input_ms = Arc::new(AtomicU64::new(0));
        PtySession { state, dirty, bell, pid, phys_w, phys_h, exited, exit_success, last_input_ms, writer, master: pair.master }
    }

    pub fn resize(&mut self, cols: u16, rows: u16, phys_w: usize, phys_h: usize) {
        self.phys_w = phys_w;
        self.phys_h = phys_h;
        let _ = self.master.resize(PtySize { rows, cols, pixel_width: 0, pixel_height: 0 });
        self.state.lock().unwrap().resize(cols as usize, rows as usize);
        // Signal the timer that this session needs re-rendering
        self.dirty.store(true, Ordering::Relaxed);
    }

    pub fn write_input(&mut self, data: &[u8]) {
        let now_ms = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_millis() as u64;
        self.last_input_ms.store(now_ms, Ordering::Relaxed);
        let _ = self.writer.write_all(data);
    }

    /// Inject raw bytes (e.g. ANSI art) directly into the terminal state,
    /// bypassing the PTY. Safe to call from the main thread.
    #[allow(dead_code)]
    pub fn inject_bytes(&self, data: &[u8]) {
        let mut parser = Parser::new();
        let mut st = self.state.lock().unwrap();
        let mut handler = VteHandler(&mut *st);
        for &b in data {
            parser.advance(&mut handler, b);
        }
        self.dirty.store(true, Ordering::Relaxed);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_program_reports_error_instead_of_panicking() {
        let session = PtySession::spawn_cmd(200, 10, "mado-no-such-program", &[], None, &[]);

        assert!(session.exited.load(Ordering::Relaxed));
        assert!(!session.exit_success.load(Ordering::Relaxed));
        assert_eq!(session.pid, None);

        let st = session.state.lock().unwrap();
        let first_row: String = st.cells[..st.cols].iter().map(|c| c.ch).collect();
        assert!(first_row.contains("could not start"), "row was: {first_row:?}");
    }
}
