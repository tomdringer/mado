use std::collections::HashMap;
use std::sync::atomic::Ordering;

use slint::SharedPixelBuffer;

use crate::pane_tree::NodeId;
use super::font::FontRaster;
use super::pty_session::PtySession;
use super::renderer::render_terminal;

/// Compute the display title for a pane given its shell PID and CWD basename.
/// Spawns `pgrep` + `ps` to detect a running foreground process; falls back to
/// the CWD basename when the shell is idle.
///
/// **Must be called from a background thread** — process spawning blocks.
pub fn compute_pane_title(pid: Option<u32>, cwd_basename: Option<String>) -> String {
    if let Some(shell_pid) = pid {
        let pgrep = std::process::Command::new("pgrep")
            .args(["-P", &shell_pid.to_string()])
            .output();
        if let Ok(out) = pgrep {
            let stdout = String::from_utf8_lossy(&out.stdout);
            if let Some(child_pid) = stdout.trim().lines().next() {
                let child_pid = child_pid.trim();
                if !child_pid.is_empty() {
                    if let Ok(ps) = std::process::Command::new("ps")
                        .args(["-o", "comm=", "-p", child_pid])
                        .output()
                    {
                        let comm = String::from_utf8_lossy(&ps.stdout);
                        let comm = comm.trim().to_string();
                        if !comm.is_empty() {
                            return comm;
                        }
                    }
                }
            }
        }
    }
    cwd_basename.unwrap_or_default()
}

/// Return the absolute path of the first `.md` argument in the foreground
/// process running under `pid`, or `None` if no such argument is found.
/// Relative paths are resolved against `cwd`.
///
/// **Must be called from a background thread** — process spawning blocks.
pub fn get_foreground_md_file(pid: Option<u32>, cwd: Option<String>) -> Option<String> {
    let shell_pid = pid?;
    let pgrep = std::process::Command::new("pgrep")
        .args(["-P", &shell_pid.to_string()])
        .output()
        .ok()?;
    let stdout = String::from_utf8(pgrep.stdout).ok()?;
    let child_pid = stdout.trim().lines().next()?.trim().to_string();
    if child_pid.is_empty() { return None; }
    // Linux: read argv and cwd straight from /proc. No external tools needed
    // (lsof isn't in a base Arch install) and NUL-separated argv keeps
    // filenames containing spaces intact.
    #[cfg(target_os = "linux")]
    let (md_arg, proc_cwd) = {
        let cmdline = std::fs::read(format!("/proc/{child_pid}/cmdline")).ok()?;
        let md_arg = cmdline
            .split(|&b| b == 0)
            .skip(1)
            .filter_map(|a| std::str::from_utf8(a).ok())
            .find(|a| a.to_lowercase().ends_with(".md"))?
            .to_string();
        if std::path::Path::new(&md_arg).is_absolute() {
            return Some(md_arg);
        }
        // Prefer the pane's OSC-7 CWD (see the macOS branch for why).
        let proc_cwd = if cwd.is_none() {
            std::fs::read_link(format!("/proc/{child_pid}/cwd"))
                .ok()
                .map(|p| p.to_string_lossy().into_owned())
        } else {
            None
        };
        (md_arg, proc_cwd)
    };

    #[cfg(not(target_os = "linux"))]
    let (md_arg, proc_cwd) = {
        let ps = std::process::Command::new("ps")
            .args(["-o", "args=", "-p", &child_pid])
            .output()
            .ok()?;
        let args_str = String::from_utf8(ps.stdout).ok()?;
        // Find the first argv[1..] token that ends in .md
        let md_arg = args_str.trim()
            .split_whitespace()
            .skip(1)
            .find(|a| a.to_lowercase().ends_with(".md"))?
            .to_string();
        if std::path::Path::new(&md_arg).is_absolute() {
            return Some(md_arg);
        }

        // Relative path — prefer the pane's OSC-7 CWD (shell's directory when nvim
        // was opened) over lsof, which can return a different directory if nvim
        // changed its own cwd (e.g. via a rooter plugin).
        // lsof is kept as fallback: parse the -Fn block for *our* pid to avoid
        // picking up the first '/' line from an unrelated process.
        let proc_cwd = if cwd.is_none() {
            std::process::Command::new("lsof")
                .args(["-p", &child_pid, "-d", "cwd", "-Fn"])
                .output()
                .ok()
                .and_then(|o| String::from_utf8(o.stdout).ok())
                .and_then(|s| {
                    // lsof -Fn groups output by process: "p<pid>\nf<fd>\nn<path>"
                    // Find the block that starts with our pid before reading the name.
                    let target = format!("p{child_pid}");
                    let mut in_target = false;
                    for line in s.lines() {
                        if line == target { in_target = true; continue; }
                        if in_target {
                            if line.starts_with('p') { break; } // next process
                            if line.starts_with('n') { return Some(line[1..].to_string()); }
                        }
                    }
                    None
                })
        } else {
            None
        };
        (md_arg, proc_cwd)
    };

    let base = cwd.or(proc_cwd).unwrap_or_default();
    if base.is_empty() { return None; }
    Some(format!("{}/{}", base.trim_end_matches('/'), md_arg))
}

/// Encode pasted text with libghostty (bracketed-paste markers, newline
/// handling). Falls back to the raw bytes if encoding fails.
fn encode_paste(data: &[u8], bracketed: bool) -> Vec<u8> {
    let mut input = data.to_vec();
    let mut out = vec![0u8; data.len() + 16];
    match libghostty_vt::paste::encode(&mut input, bracketed, &mut out) {
        Ok(n) => { out.truncate(n); out }
        Err(_) => data.to_vec(),
    }
}

pub struct TerminalRegistry {
    pub sessions: HashMap<NodeId, PtySession>,
    /// Sessions parked for background projects: project-code → (node-id → session).
    /// Parked sessions are still running but not rendered. When the user switches
    /// back to a project, its sessions are moved back into `sessions` and resized.
    pub parked: HashMap<String, HashMap<NodeId, PtySession>>,
    pub font: FontRaster,
    pub scale: f32,
    pub font_size: f32,
    pub font_family: String,
    pub shell: String,
    /// Commands to inject (pre-type) into panes after a delay on restore.
    /// Maps node-id → (command text, time queued). Flushed by `flush_injects`.
    pub pending_injects: HashMap<NodeId, (String, std::time::Instant)>,
}

impl TerminalRegistry {
    pub fn new(font_size: f32, scale: f32, shell: String, font_family: String) -> Self {
        TerminalRegistry {
            sessions: HashMap::new(),
            parked: HashMap::new(),
            font: FontRaster::new(font_size, scale, &font_family),
            scale,
            font_size,
            font_family,
            shell,
            pending_injects: HashMap::new(),
        }
    }

    /// Rebuild the font at a new size. Call `resize` for each pane afterwards
    /// so PTY dimensions update to match the new cell size.
    pub fn set_font_size(&mut self, font_size: f32) {
        self.font_size = font_size;
        self.font = FontRaster::new(font_size, self.scale, &self.font_family);
        // Set the AtomicBool dirty flag — this is what drain_dirty actually checks.
        for sess in self.sessions.values_mut() {
            sess.dirty.store(true, Ordering::Relaxed);
        }
    }

    /// Rebuild the font for a new display scale factor. As with
    /// `set_font_size`, call `resize` for each pane afterwards.
    pub fn set_scale(&mut self, scale: f32) {
        self.scale = scale;
        self.set_font_size(self.font_size);
    }

    /// Spawn a shell at `id`. `cwd` sets the initial working directory; pass
    /// `None` to inherit from the current process (default shell behaviour).
    pub fn spawn(&mut self, id: NodeId, logical_w: f32, logical_h: f32, cwd: Option<&str>) {
        let (cols, rows, pw, ph) = self.logical_to_cells(logical_w, logical_h);
        let mut session = PtySession::spawn(cols as u16, rows as u16, &self.shell.clone(), cwd);
        session.phys_w = pw;
        session.phys_h = ph;
        self.sessions.insert(id, session);
    }

    /// Spawn an arbitrary program+args at `id` with optional extra env vars.
    pub fn spawn_cmd(&mut self, id: NodeId, logical_w: f32, logical_h: f32,
                     program: &str, args: &[&str], cwd: Option<&str>,
                     extra_env: &[(&str, &str)]) {
        let (cols, rows, pw, ph) = self.logical_to_cells(logical_w, logical_h);
        let mut session = PtySession::spawn_cmd(cols as u16, rows as u16, program, args, cwd, extra_env);
        session.phys_w = pw;
        session.phys_h = ph;
        self.sessions.insert(id, session);
    }

    /// Spawn the shell with `banner` already in the terminal state before the
    /// reader thread starts — guaranteed to appear before any shell output.
    pub fn spawn_with_banner(&mut self, id: NodeId, logical_w: f32, logical_h: f32,
                              cwd: Option<&str>, banner: &[u8]) {
        let (cols, rows, pw, ph) = self.logical_to_cells(logical_w, logical_h);
        let mut session = PtySession::spawn_with_banner(
            cols as u16, rows as u16, &self.shell.clone(), cwd, banner);
        session.phys_w = pw;
        session.phys_h = ph;
        self.sessions.insert(id, session);
    }

    /// Return the working directory for a session via OSC 7.
    /// OSC 7 is emitted by Starship (configured by Mado) on every prompt,
    /// so it's accurate even inside subshells and over SSH.
    pub fn get_cwd(&self, id: NodeId) -> Option<String> {
        self.sessions.get(&id)?.term().cwd()
    }

    /// Shell PID for the session at `id`.
    pub fn get_pid(&self, id: NodeId) -> Option<u32> {
        self.sessions.get(&id)?.pid
    }

    /// Collect cwds for every id in `ids`.
    pub fn collect_cwds(&self, ids: &[NodeId]) -> HashMap<NodeId, String> {
        ids.iter()
            .filter_map(|&id| self.get_cwd(id).map(|cwd| (id, cwd)))
            .collect()
    }

    pub fn remove(&mut self, id: NodeId) {
        self.sessions.remove(&id);
    }

    /// Rename a session key — used when the pane tree promotes a sibling leaf
    /// into its parent's slot, changing the node ID without changing the PTY.
    pub fn remap_id(&mut self, old_id: NodeId, new_id: NodeId) {
        if let Some(sess) = self.sessions.remove(&old_id) {
            self.sessions.insert(new_id, sess);
        }
    }

    /// Move the given sessions out of `sessions` into the parked map for `project`.
    /// The PTY threads keep running; they just won't be rendered until restored.
    pub fn park_project(&mut self, project: &str, leaf_ids: &[NodeId]) {
        let park = self.parked.entry(project.to_string()).or_default();
        park.clear();
        for &id in leaf_ids {
            if let Some(sess) = self.sessions.remove(&id) {
                park.insert(id, sess);
            }
        }
    }

    /// Restore parked sessions for `project` into `sessions`, resizing each to
    /// match the current pane geometry. For any pane whose id is not in the park
    /// (e.g. the layout changed on disk), a fresh session is spawned from the
    /// saved cwd. If no park exists at all, every pane gets a fresh session.
    ///
    /// `panes` is a slice of `(node_id, logical_width, logical_height)`.
    /// `pane_cwds` is the cwd map returned by `PaneTree::from_saved`.
    /// `snapshots` maps leaf id → ANSI bytes (base64-encoded) to inject as a
    /// visual banner before the shell prompt appears on fresh spawns.
    pub fn restore_or_spawn_project(
        &mut self,
        project: &str,
        panes: &[(NodeId, f32, f32)],
        pane_cwds: &HashMap<NodeId, String>,
        snapshots: &HashMap<NodeId, String>,
        last_commands: &HashMap<NodeId, String>,
    ) {
        if let Some(mut park) = self.parked.remove(project) {
            for &(id, w, h) in panes {
                if let Some(sess) = park.remove(&id) {
                    // Parked session still live — no banner needed.
                    self.sessions.insert(id, sess);
                    self.resize(id, w, h);
                } else {
                    let cwd = pane_cwds.get(&id).map(|s| s.as_str());
                    self.spawn_with_optional_banner(id, w, h, cwd, snapshots.get(&id), last_commands.get(&id));
                }
            }
        } else {
            for &(id, w, h) in panes {
                let cwd = pane_cwds.get(&id).map(|s| s.as_str());
                self.spawn_with_optional_banner(id, w, h, cwd, snapshots.get(&id), last_commands.get(&id));
            }
        }
    }

    fn spawn_with_optional_banner(
        &mut self,
        id: NodeId,
        w: f32,
        h: f32,
        cwd: Option<&str>,
        snapshot: Option<&String>,
        last_command: Option<&String>,
    ) {
        self.spawn(id, w, h, cwd);

        // Queue last command for pre-typing after the shell prompt is ready.
        if let Some(cmd) = last_command {
            if !cmd.is_empty() {
                self.pending_injects.insert(id, (cmd.clone(), std::time::Instant::now()));
            }
        }

        let encoded = match snapshot {
            Some(s) => s,
            None => return,
        };

        use base64::Engine as _;
        let banner_bytes = match base64::engine::general_purpose::STANDARD.decode(encoded) {
            Ok(b) if !b.is_empty() => b,
            _ => return,
        };

        // Write the saved history into the new terminal and scroll it above
        // the view, so the screen starts clean and the user can scroll up.
        if let Some(sess) = self.sessions.get(&id) {
            sess.term().restore_history(&banner_bytes);
            sess.dirty.store(true, Ordering::Relaxed);
        }
    }

    /// Pre-type `command` into pane `id` after ~500ms delay (user presses Enter to run).
    #[allow(dead_code)]
    pub fn queue_inject(&mut self, id: NodeId, command: String) {
        if !command.is_empty() {
            self.pending_injects.insert(id, (command, std::time::Instant::now()));
        }
    }

    /// Write any queued inject commands whose delay has elapsed into their PTY.
    /// Call this on every render tick — the delay check is internal.
    pub fn flush_injects(&mut self) {
        let threshold = std::time::Duration::from_millis(600);
        let now = std::time::Instant::now();
        let ready: Vec<(NodeId, String)> = self.pending_injects
            .iter()
            .filter(|(_, (_, t))| now.duration_since(*t) >= threshold)
            .map(|(&id, (cmd, _))| (id, cmd.clone()))
            .collect();
        for (id, _) in &ready {
            self.pending_injects.remove(id);
        }
        for (id, cmd) in ready {
            if let Some(sess) = self.sessions.get_mut(&id) {
                sess.write_input(cmd.as_bytes());
            }
        }
    }

    /// Return the foreground process name for `id`, or the CWD basename when at
    /// Capture the full command line of any running foreground process for `id`.
    /// Used when saving a workspace to restore the pre-typed command on next launch.
    fn get_foreground_command(&self, id: NodeId) -> Option<String> {
        let sess = self.sessions.get(&id)?;
        let shell_pid = sess.pid?;

        let pgrep = std::process::Command::new("pgrep")
            .args(["-P", &shell_pid.to_string()])
            .output()
            .ok()?;
        let stdout = String::from_utf8(pgrep.stdout).ok()?;
        let child_pid = stdout.trim().lines().next()?.trim().to_string();
        if child_pid.is_empty() { return None; }

        // Get full argument list.
        let ps = std::process::Command::new("ps")
            .args(["-o", "args=", "-p", &child_pid])
            .output()
            .ok()?;
        let cmd = String::from_utf8(ps.stdout).ok()?;
        let cmd = cmd.trim().to_string();
        if cmd.is_empty() { None } else { Some(cmd) }
    }

    /// Collect the data needed for background title computation.
    /// Returns `(id, shell_pid, cwd_basename)` for every active session.
    /// Cheap to call on the main thread — no process spawning.
    pub fn collect_title_inputs(&self) -> Vec<(NodeId, Option<u32>, Option<String>)> {
        self.sessions.iter().map(|(&id, sess)| {
            let cwd_basename = sess.term().cwd()
                .and_then(|cwd| {
                    std::path::Path::new(&cwd)
                        .file_name()
                        .and_then(|n| n.to_str())
                        .map(|s| s.to_string())
                });
            (id, sess.pid, cwd_basename)
        }).collect()
    }

    /// Collect foreground commands for each id in `ids` (skipping panes at shell prompt).
    pub fn collect_last_commands(&self, ids: &[NodeId]) -> HashMap<NodeId, String> {
        ids.iter()
            .filter_map(|&id| self.get_foreground_command(id).map(|cmd| (id, cmd)))
            .collect()
    }

    pub fn resize(&mut self, id: NodeId, logical_w: f32, logical_h: f32) {
        let (cols, rows, pw, ph) = self.logical_to_cells(logical_w, logical_h);
        let (cw, ch) = (self.font.cell_w, self.font.cell_h);
        if let Some(sess) = self.sessions.get_mut(&id) {
            sess.resize(cols as u16, rows as u16, pw, ph, cw, ch);
        }
    }

    /// Returns (cursor_col, cursor_row, cols, rows, in_alt_screen) for a pane.
    pub fn cursor_info(&self, id: NodeId) -> Option<(usize, usize, usize, usize, bool)> {
        self.sessions.get(&id).map(|sess| {
            let t = sess.term();
            let (col, row) = t.cursor();
            (col, row, t.cols(), t.rows(), t.in_alt_screen())
        })
    }

    pub fn write_key(&mut self, id: NodeId, data: &[u8]) {
        if let Some(sess) = self.sessions.get_mut(&id) {
            // Jump back to live view when sending input so output is visible.
            sess.term().scroll_to_bottom();
            sess.dirty.store(true, Ordering::Relaxed);
            sess.write_input(data);
        }
    }

    /// Paste `data` into pane `id` the way Ghostty does: wrapped in
    /// bracketed-paste markers (ESC[200~ … ESC[201~) when the running program
    /// enabled mode 2004, so shells and editors know it was pasted rather than
    /// typed; otherwise newlines are sent as carriage returns.
    pub fn paste(&mut self, id: NodeId, data: &[u8]) {
        let Some(sess) = self.sessions.get_mut(&id) else { return };
        let bracketed = sess.term().bracketed_paste();
        let bytes = encode_paste(data, bracketed);
        sess.term().scroll_to_bottom();
        sess.dirty.store(true, Ordering::Relaxed);
        sess.write_input(&bytes);
    }

    /// Scroll a terminal's view by `delta_rows` rows.
    /// Positive = toward older output; negative = toward live output.
    /// In alternate-screen mode (nvim, helix, etc.) scroll is forwarded as
    /// cursor-up/down key sequences so the app can handle it natively.
    pub fn scroll(&mut self, id: NodeId, delta_rows: i32) {
        if delta_rows == 0 { return; }
        if let Some(sess) = self.sessions.get_mut(&id) {
            let in_alt = sess.term().in_alt_screen();

            if in_alt {
                // Forward to the running app as cursor up/down sequences.
                let seq: &[u8] = if delta_rows > 0 { b"\x1b[A" } else { b"\x1b[B" };
                let n = delta_rows.unsigned_abs() as usize;
                for _ in 0..n.min(10) {
                    sess.write_input(seq);
                }
            } else {
                sess.term().scroll_view(delta_rows);
                sess.dirty.store(true, Ordering::Relaxed);
            }
        }
    }

    /// Inject raw bytes (ANSI sequences, text) directly into a session's
    /// terminal state, bypassing the PTY. Used for the welcome banner.
    #[allow(dead_code)]
    pub fn inject_bytes(&self, id: NodeId, data: &[u8]) {
        if let Some(sess) = self.sessions.get(&id) {
            sess.inject_bytes(data);
        }
    }

    /// Consume and return any pending `open_file` path set by OSC 9001 for `id`.
    pub fn take_open_file(&self, id: NodeId) -> Option<String> {
        self.sessions.get(&id)?.term().take_open_file()
    }

    /// Return the current column count for a session (defaults to 80).
    #[allow(dead_code)]
    pub fn cols(&self, id: NodeId) -> usize {
        self.sessions.get(&id)
            .map(|s| s.term().cols())
            .unwrap_or(80)
    }

    /// Force the session for `id` to re-render on the next timer tick.
    pub fn mark_dirty(&self, id: NodeId) {
        if let Some(sess) = self.sessions.get(&id) {
            sess.dirty.store(true, Ordering::Relaxed);
        }
    }

    /// Characters of one display row (scrollback-aware), padded to the column
    /// count. Used for double-click word selection.
    pub fn display_row_chars(&self, id: NodeId, drow: usize) -> Vec<char> {
        let Some(sess) = self.sessions.get(&id) else { return Vec::new() };
        sess.term().row_chars(drow)
    }

    /// Extract the text covered by `sel` (already normalized, in display-row space)
    /// from the session's scrollback + screen buffer.
    pub fn get_selection_text(&self, id: NodeId, sel: ((usize, usize), (usize, usize))) -> String {
        let Some(sess) = self.sessions.get(&id) else { return String::new() };
        let term = sess.term();
        let ((c0, r0), (c1, r1)) = sel;
        let mut text = String::new();
        for drow in r0..=r1 {
            let row_chars = term.row_chars(drow);
            if row_chars.is_empty() { continue; }
            let start_col = if drow == r0 { c0 } else { 0 };
            let end_col = if drow == r1 { c1 } else { row_chars.len() - 1 };
            let end_col = end_col.min(row_chars.len() - 1);
            if start_col <= end_col {
                let line: String = row_chars[start_col..=end_col].iter().collect();
                text.push_str(line.trim_end_matches(' '));
            }
            if drow < r1 { text.push('\n'); }
        }
        text
    }

    /// Capture the last `max_scroll_rows` lines of the pane (screen plus
    /// scrollback) as VT bytes, base64-encoded, for restoring the pane's
    /// history when its workspace is reopened. `None` for alt-screen panes
    /// (nvim, helix, etc.) whose content is transient.
    pub fn snapshot_ansi(&self, id: NodeId, max_scroll_rows: usize) -> Option<String> {
        const MAX_BYTES: usize = 64 * 1024;
        let mut out = self.sessions.get(&id)?.term().snapshot_vt(max_scroll_rows)?;
        if out.len() > MAX_BYTES {
            out.drain(..out.len() - MAX_BYTES);
        }
        use base64::Engine as _;
        Some(base64::engine::general_purpose::STANDARD.encode(&out))
    }

    /// Collect ANSI snapshots for every id in `ids`, skipping alt-screen panes.
    pub fn collect_snapshots(&self, ids: &[NodeId]) -> HashMap<NodeId, String> {
        ids.iter()
            .filter_map(|&id| self.snapshot_ansi(id, 100).map(|s| (id, s)))
            .collect()
    }

    /// Returns (id, physical-pixel buffer) pairs for all dirty sessions.
    /// `selection` carries the active pane selection so it is baked into the render.
    /// `skip_render` — if `Some(id)`, that session's dirty flag is still consumed
    /// (preventing flag accumulation) but no pixel buffer is rendered for it.
    /// This eliminates the race where a PTY thread sets dirty between an external
    /// clear and this call.
    pub fn drain_dirty(
        &mut self,
        selection: Option<(NodeId, ((usize, usize), (usize, usize)))>,
        skip_render: Option<NodeId>,
    ) -> Vec<(NodeId, SharedPixelBuffer<slint::Rgba8Pixel>)> {
        // Keep background projects' terminals current, so their programs get
        // replies to terminal queries and their output doesn't pile up.
        for park in self.parked.values() {
            for sess in park.values() {
                drop(sess.term());
            }
        }
        let font = &self.font;
        self.sessions.iter_mut()
            .filter_map(|(id, sess)| {
                if sess.dirty.load(Ordering::Relaxed) {
                    sess.dirty.store(false, Ordering::Relaxed);
                    if skip_render == Some(*id) {
                        return None;
                    }
                    let sel = selection.and_then(|(sid, range)| {
                        if sid == *id { Some(range) } else { None }
                    });
                    let (pw, ph) = (sess.phys_w, sess.phys_h);
                    render_terminal(&mut sess.term(), font, sel, pw, ph)
                        .map(|buf| (*id, buf))
                } else {
                    None
                }
            })
            .collect()
    }

    /// Returns the ids of all sessions that have a pending bell, clearing the flag.
    pub fn drain_bells(&mut self) -> Vec<NodeId> {
        self.sessions.iter_mut()
            .filter_map(|(id, sess)| {
                if sess.bell.swap(false, Ordering::Relaxed) {
                    Some(*id)
                } else {
                    None
                }
            })
            .collect()
    }

    /// Clear the visible screen for `id` and re-process `banner` bytes into it.
    /// Used to re-center the welcome banner after the window is resized before
    /// the user has typed anything.
    pub fn reinject_banner(&self, id: NodeId, banner: &[u8]) {
        if let Some(sess) = self.sessions.get(&id) {
            sess.term().redraw_banner(banner);
            sess.dirty.store(true, Ordering::Relaxed);
        }
    }

    /// Estimate the terminal column count for a given logical pane width.
    pub fn logical_to_cols(&self, logical_w: f32) -> usize {
        let phys_w = (logical_w * self.scale) as usize;
        (phys_w / self.font.cell_w.max(1)).max(1)
    }



    /// Maximum logical pixel width that yields at most `max_cols` columns.
    pub fn max_logical_w(&self, max_cols: usize) -> f32 {
        (max_cols * self.font.cell_w.max(1)) as f32 / self.scale.max(0.001)
    }

    /// Convert logical pixel dimensions to (cols, rows, phys_w, phys_h).
    fn logical_to_cells(&self, lw: f32, lh: f32) -> (usize, usize, usize, usize) {
        let phys_w = (lw * self.scale) as usize;
        let phys_h = (lh * self.scale) as usize;
        let cw = self.font.cell_w.max(1);
        let ch = self.font.cell_h.max(1);
        ((phys_w / cw).max(1), (phys_h / ch).max(1), phys_w.max(1), phys_h.max(1))
    }
}

#[cfg(test)]
mod paste_tests {
    use super::encode_paste;

    #[test]
    fn bracketed_paste_wraps_in_markers() {
        assert_eq!(encode_paste(b"ls -la", true), b"\x1b[200~ls -la\x1b[201~".to_vec());
    }

    #[test]
    fn plain_paste_sends_newlines_as_carriage_returns() {
        assert_eq!(encode_paste(b"echo a\necho b", false), b"echo a\recho b".to_vec());
    }
}
