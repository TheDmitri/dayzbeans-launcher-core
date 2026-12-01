//! Discord Rich Presence over the client's local IPC socket — the port of
//! `discord-service.ts`'s transport. The protocol: 8-byte header
//! `{opcode: u32le, len: u32le}` + JSON payload; handshake `{v, client_id}`
//! (op 0), commands like SET_ACTIVITY (op 1, framed as `{cmd,args,nonce}`).
//!
//! Pure std. All IPC runs on one worker thread fed latest-wins, so a Discord
//! that stops answering never blocks a command or the join flow; every read
//! is bounded and a timeout drops the connection (15 s reconnect cooldown).
//! On Windows the pipe `\\.\pipe\discord-ipc-0` is opened as a regular file,
//! whose reads cannot time out: a helper thread reads frames into a channel
//! and the worker waits on it with `recv_timeout`.

use std::io::{Read, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use serde_json::{json, Value};

use launcher_core::discord_presence::{build_presence, to_ipc_activity};

const DISCORD_CLIENT_ID: &str = "1443203144690438164";
/// Reconnect backoff: don't hammer a Discord that isn't there.
const RECONNECT_COOLDOWN: Duration = Duration::from_secs(15);
/// How long the worker waits for any one frame from Discord.
const REPLY_TIMEOUT: Duration = Duration::from_secs(3);

type Frame = (u32, Vec<u8>);

fn read_frame_from(r: &mut impl Read) -> std::io::Result<Frame> {
    let mut hdr = [0u8; 8];
    r.read_exact(&mut hdr)?;
    let op = u32::from_le_bytes(hdr[..4].try_into().unwrap());
    let len = u32::from_le_bytes(hdr[4..].try_into().unwrap()) as usize;
    if len > 1024 * 1024 {
        return Err(std::io::ErrorKind::InvalidData.into());
    }
    let mut buf = vec![0u8; len];
    r.read_exact(&mut buf)?;
    Ok((op, buf))
}

enum Pipe {
    #[cfg(unix)]
    Unix(std::os::unix::net::UnixStream),
    /// Writes go to the file; reads arrive from the reader thread. Dropping the
    /// connection drops the receiver, and the reader exits on its next frame or
    /// when Discord closes the pipe (a synchronous read cannot be interrupted
    /// without overlapped I/O; one parked thread per dropped connection, at
    /// most one per cooldown, is the price of staying in std).
    #[cfg(windows)]
    File {
        writer: std::fs::File,
        frames: std::sync::mpsc::Receiver<std::io::Result<Frame>>,
    },
    #[cfg(not(any(unix, windows)))]
    #[allow(dead_code)]
    None,
}

impl Pipe {
    fn read_frame(&mut self) -> std::io::Result<Frame> {
        match self {
            // read_timeout is set at connect, so read_exact is bounded.
            #[cfg(unix)]
            Pipe::Unix(s) => read_frame_from(s),
            #[cfg(windows)]
            Pipe::File { frames, .. } => {
                use std::sync::mpsc::RecvTimeoutError;
                match frames.recv_timeout(REPLY_TIMEOUT) {
                    Ok(r) => r,
                    Err(RecvTimeoutError::Timeout) => Err(std::io::ErrorKind::TimedOut.into()),
                    Err(RecvTimeoutError::Disconnected) => Err(std::io::ErrorKind::BrokenPipe.into()),
                }
            }
            #[cfg(not(any(unix, windows)))]
            Pipe::None => Err(std::io::ErrorKind::Unsupported.into()),
        }
    }
    fn write_all(&mut self, buf: &[u8]) -> std::io::Result<()> {
        match self {
            #[cfg(unix)]
            Pipe::Unix(s) => s.write_all(buf),
            #[cfg(windows)]
            Pipe::File { writer, .. } => writer.write_all(buf),
            #[cfg(not(any(unix, windows)))]
            Pipe::None => Err(std::io::ErrorKind::Unsupported.into()),
        }
    }
}

/// The Discord IPC socket candidates, in order.
#[cfg_attr(not(unix), allow(dead_code))]
fn socket_candidates() -> Vec<PathBuf> {
    let mut dirs = Vec::new();
    for var in ["XDG_RUNTIME_DIR", "TMPDIR", "TMP", "TEMP"] {
        if let Ok(v) = std::env::var(var) {
            dirs.push(PathBuf::from(v));
        }
    }
    dirs.push(PathBuf::from("/tmp"));
    dirs.dedup();
    // Flatpak and Snap Discord put their socket in a per-app subdirectory.
    if let Ok(v) = std::env::var("XDG_RUNTIME_DIR") {
        let run = PathBuf::from(v);
        dirs.push(run.join("app/com.discordapp.Discord"));
        dirs.push(run.join("snap.discord"));
    }
    let mut out = Vec::new();
    for i in 0..10 {
        for dir in &dirs {
            out.push(dir.join(format!("discord-ipc-{i}")));
        }
    }
    out
}

fn open_pipe() -> std::io::Result<Pipe> {
    #[cfg(unix)]
    {
        use std::os::unix::net::UnixStream;
        for path in socket_candidates() {
            if let Ok(s) = UnixStream::connect(&path) {
                // A Discord that stops answering must not hold the worker.
                let _ = s.set_read_timeout(Some(REPLY_TIMEOUT));
                let _ = s.set_write_timeout(Some(REPLY_TIMEOUT));
                return Ok(Pipe::Unix(s));
            }
        }
        Err(std::io::ErrorKind::NotFound.into())
    }
    #[cfg(windows)]
    {
        for i in 0..10 {
            let path = format!("\\\\.\\pipe\\discord-ipc-{i}");
            if let Ok(f) = std::fs::OpenOptions::new().read(true).write(true).open(&path) {
                let mut reader = f.try_clone()?;
                let (tx, rx) = std::sync::mpsc::channel();
                std::thread::Builder::new().name("discord-ipc-read".into()).spawn(move || loop {
                    let r = read_frame_from(&mut reader);
                    let failed = r.is_err();
                    if tx.send(r).is_err() || failed {
                        break;
                    }
                })?;
                return Ok(Pipe::File { writer: f, frames: rx });
            }
        }
        Err(std::io::ErrorKind::NotFound.into())
    }
    #[cfg(not(any(unix, windows)))]
    {
        Err(std::io::ErrorKind::Unsupported.into())
    }
}

struct Connection {
    pipe: Pipe,
    nonce: u64,
}

impl Connection {
    fn frame(op: u32, payload: &Value) -> Vec<u8> {
        let body = serde_json::to_vec(payload).unwrap_or_default();
        let mut out = Vec::with_capacity(8 + body.len());
        out.extend_from_slice(&op.to_le_bytes());
        out.extend_from_slice(&(body.len() as u32).to_le_bytes());
        out.extend_from_slice(&body);
        out
    }

    fn read_frame(&mut self) -> std::io::Result<Frame> {
        self.pipe.read_frame()
    }

    fn connect() -> std::io::Result<Self> {
        let mut conn = Self { pipe: open_pipe()?, nonce: 0 };
        // Handshake (op 0).
        let hs = Self::frame(0, &json!({ "v": 1, "client_id": DISCORD_CLIENT_ID }));
        conn.pipe.write_all(&hs)?;
        // Discord replies READY (op 1) or an error frame.
        let (_op, buf) = conn.read_frame()?;
        let v: Value = serde_json::from_slice(&buf).unwrap_or_default();
        if v.get("cmd").and_then(Value::as_str) == Some("DISPATCH")
            && v.get("evt").and_then(Value::as_str) == Some("READY")
        {
            return Ok(conn);
        }
        Err(std::io::ErrorKind::ConnectionRefused.into())
    }

    /// SET_ACTIVITY, then read up to Discord's reply to it. Unread replies
    /// pile up in the socket until Discord's writes, then ours, block.
    fn set_activity(&mut self, pid: u32, activity: Value) -> std::io::Result<()> {
        self.nonce += 1;
        let nonce = self.nonce.to_string();
        let frame = Self::frame(
            1,
            &json!({
                "cmd": "SET_ACTIVITY",
                "args": { "pid": pid, "activity": activity },
                "nonce": nonce,
            }),
        );
        self.pipe.write_all(&frame)?;
        for _ in 0..8 {
            let (op, buf) = self.read_frame()?;
            match op {
                // CLOSE: Discord is dropping us; the caller reconnects.
                2 => return Err(std::io::ErrorKind::ConnectionAborted.into()),
                // PING → PONG with the same payload.
                3 => {
                    let v: Value = serde_json::from_slice(&buf).unwrap_or_default();
                    self.pipe.write_all(&Self::frame(4, &v))?;
                }
                _ => {
                    let v: Value = serde_json::from_slice(&buf).unwrap_or_default();
                    if v.get("nonce").and_then(Value::as_str) == Some(nonce.as_str()) {
                        if v.get("evt").and_then(Value::as_str) == Some("ERROR") {
                            eprintln!("discord: SET_ACTIVITY refused: {}", v["data"]);
                        }
                        return Ok(());
                    }
                }
            }
        }
        Ok(())
    }

    fn send_activity(&mut self, pid: u32, activity: &Value) -> std::io::Result<()> {
        let now = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .map(|d| d.as_millis() as i64)
            .unwrap_or(0);
        self.set_activity(pid, to_ipc_activity(activity, now))
    }

    fn clear_activity(&mut self, pid: u32) -> std::io::Result<()> {
        self.set_activity(pid, Value::Null)
    }
}

/// One unit of work for the presence worker. Only the latest one matters.
enum Job {
    /// `startup`: the retry presence, skipped once anything has connected so
    /// a join's presence is never overwritten with 'browsing'.
    Presence { data: Value, hide_server: bool, startup: bool },
    Clear,
}

struct Shared {
    pending: Mutex<Option<Job>>,
    wake: Condvar,
    connected: AtomicBool,
    /// Jobs the worker has finished; connect_on_startup waits on it.
    finished: Mutex<u64>,
    finished_cv: Condvar,
}

/// The worker's own state: only this thread touches the connection.
struct Worker {
    shared: Arc<Shared>,
    conn: Option<Connection>,
    last_try: Instant,
    /// epoch-ms the 'browsing' presence anchors to — set at first presence.
    session_start: i64,
}

impl Worker {
    fn run(mut self) {
        loop {
            let job = {
                let mut pending = self.shared.pending.lock().unwrap_or_else(|e| e.into_inner());
                loop {
                    if let Some(job) = pending.take() {
                        break job;
                    }
                    pending = self.shared.wake.wait(pending).unwrap_or_else(|e| e.into_inner());
                }
            };
            self.handle(job);
            self.shared.connected.store(self.conn.is_some(), Ordering::SeqCst);
            *self.shared.finished.lock().unwrap_or_else(|e| e.into_inner()) += 1;
            self.shared.finished_cv.notify_all();
        }
    }

    fn handle(&mut self, job: Job) {
        match job {
            Job::Presence { data, hide_server, startup } => {
                if startup && self.conn.is_some() {
                    return;
                }
                if !self.ensure_conn() {
                    return;
                }
                let activity = build_presence(&data, hide_server, self.session_start_ms());
                if let Some(c) = self.conn.as_mut() {
                    if c.send_activity(std::process::id(), &activity).is_err() {
                        self.conn = None; // broken pipe or timeout → next job reconnects
                    }
                }
            }
            Job::Clear => {
                if let Some(mut c) = self.conn.take() {
                    let _ = c.clear_activity(std::process::id());
                }
            }
        }
    }

    fn session_start_ms(&mut self) -> i64 {
        if self.session_start == 0 {
            self.session_start = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis() as i64)
                .unwrap_or(0);
        }
        self.session_start
    }

    /// Lazily (re)connects; rate-limited so a missing Discord costs nothing.
    fn ensure_conn(&mut self) -> bool {
        if self.conn.is_some() {
            return true;
        }
        if self.last_try.elapsed() < RECONNECT_COOLDOWN {
            return false;
        }
        self.last_try = Instant::now();
        self.conn = Connection::connect().ok();
        self.conn.is_some()
    }
}

/// The service: a handle on the presence worker.
pub struct DiscordService {
    shared: Arc<Shared>,
}

impl DiscordService {
    pub fn new() -> Self {
        let shared = Arc::new(Shared {
            pending: Mutex::new(None),
            wake: Condvar::new(),
            connected: AtomicBool::new(false),
            finished: Mutex::new(0),
            finished_cv: Condvar::new(),
        });
        let worker = Worker {
            shared: shared.clone(),
            conn: None,
            last_try: Instant::now() - RECONNECT_COOLDOWN,
            session_start: 0,
        };
        let _ = std::thread::Builder::new()
            .name("discord-presence".into())
            .spawn(move || worker.run());
        Self { shared }
    }

    /// Hands a job to the worker, replacing any job it has not started.
    /// `if_idle` leaves an already-queued job in place instead.
    fn submit(&self, job: Job, if_idle: bool) -> bool {
        // The e2e harness must not show its fake joins on the tester's Discord.
        if crate::e2e_active() {
            return false;
        }
        let mut pending = self.shared.pending.lock().unwrap_or_else(|e| e.into_inner());
        if if_idle && pending.is_some() {
            return false;
        }
        *pending = Some(job);
        self.shared.wake.notify_one();
        true
    }

    fn finished(&self) -> u64 {
        *self.shared.finished.lock().unwrap_or_else(|e| e.into_inner())
    }

    pub fn is_connected(&self) -> bool {
        self.shared.connected.load(Ordering::SeqCst)
    }

    /// discord-update-presence: queue build + send; never blocks. True when
    /// queued — whether Discord is there is only known later (is_connected).
    pub fn update_presence(&self, data: &Value, hide_server: bool) -> bool {
        self.submit(Job::Presence { data: data.clone(), hide_server, startup: false }, false)
    }

    pub fn clear(&self) -> bool {
        self.submit(Job::Clear, false);
        true
    }

    /// Startup presence, like Electron's connect() → 'ready' → browsing: a few
    /// tries spaced past the reconnect cooldown, for a Discord started after
    /// the launcher (Electron: 5 attempts). Stops once anything has connected —
    /// a join's presence is never overwritten with 'browsing'. Runs on its own
    /// thread and only waits on the worker.
    pub fn connect_on_startup(&self, hide_server: impl Fn() -> bool) {
        for attempt in 0..5 {
            if attempt > 0 {
                std::thread::sleep(RECONNECT_COOLDOWN + Duration::from_secs(1));
            }
            if self.is_connected() {
                return;
            }
            let before = self.finished();
            let job = Job::Presence {
                data: json!({ "state": "browsing" }),
                hide_server: hide_server(),
                startup: true,
            };
            // A queued job will connect on its own; check again next round.
            if !self.submit(job, true) {
                if crate::e2e_active() {
                    return;
                }
                continue;
            }
            // Connect + one reply, each bounded by REPLY_TIMEOUT.
            let deadline = Instant::now() + REPLY_TIMEOUT * 3;
            let mut done = self.shared.finished.lock().unwrap_or_else(|e| e.into_inner());
            while *done == before {
                let left = deadline.saturating_duration_since(Instant::now());
                if left.is_zero() {
                    break;
                }
                done = self.shared.finished_cv.wait_timeout(done, left).unwrap_or_else(|e| e.into_inner()).0;
            }
            drop(done);
            if self.is_connected() {
                return;
            }
        }
    }

    // ---- Convenience states (port of discord-service.ts helpers) ----

    pub fn set_browsing(&self, hide_server: bool) -> bool {
        self.update_presence(&json!({ "state": "browsing" }), hide_server)
    }

    pub fn set_viewing_server(
        &self,
        server_name: &str,
        server_ip: Option<&str>,
        server_port: Option<u16>,
        player_count: Option<u32>,
        max_players: Option<u32>,
        is_premium: bool,
        hide_server: bool,
    ) -> bool {
        self.update_presence(
            &json!({
                "state": "viewing",
                "serverName": server_name,
                "serverIp": server_ip,
                "serverPort": server_port,
                "playerCount": player_count,
                "maxPlayers": max_players,
                "isPremiumServer": is_premium,
            }),
            hide_server,
        )
    }

    pub fn set_connecting(
        &self,
        server_name: &str,
        server_ip: &str,
        server_port: u16,
        is_premium: bool,
        hide_server: bool,
    ) -> bool {
        self.update_presence(
            &json!({
                "state": "connecting",
                "serverName": server_name,
                "serverIp": server_ip,
                "serverPort": server_port,
                "isPremiumServer": is_premium,
            }),
            hide_server,
        )
    }

    pub fn set_downloading(
        &self,
        mod_count: u32,
        download_progress: Option<u32>,
        server_name: &str,
        server_ip: &str,
        server_port: u16,
        is_premium: bool,
        hide_server: bool,
    ) -> bool {
        self.update_presence(
            &json!({
                "state": "downloading",
                "modCount": mod_count,
                "downloadProgress": download_progress,
                "serverName": server_name,
                "serverIp": server_ip,
                "serverPort": server_port,
                "isPremiumServer": is_premium,
            }),
            hide_server,
        )
    }

    pub fn set_playing(
        &self,
        server_name: &str,
        server_ip: &str,
        server_port: u16,
        is_premium: bool,
        hide_server: bool,
        player_count: Option<u32>,
        max_players: Option<u32>,
    ) -> bool {
        self.update_presence(
            &json!({
                "state": "playing",
                "serverName": server_name,
                "serverIp": server_ip,
                "serverPort": server_port,
                "isPremiumServer": is_premium,
                "playerCount": player_count,
                "maxPlayers": max_players,
            }),
            hide_server,
        )
    }

    pub fn set_managing_mods(&self, mod_count: Option<u32>, hide_server: bool) -> bool {
        self.update_presence(&json!({ "state": "mods", "modCount": mod_count }), hide_server)
    }
}

