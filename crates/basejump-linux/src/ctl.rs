//! Control surface for the Linux front-end.
//!
//! `basejump voice` publishes its live state to a [`Board`] and serves a small
//! newline-delimited JSON protocol on `$XDG_RUNTIME_DIR/basejump/ctl.sock`:
//!
//! ```text
//! {"cmd":"watch"}          -> streams one JSON status object per line, on every change
//! {"cmd":"stop"}           -> abort the running turn
//! {"cmd":"new-session"}    -> reset the agent session
//! {"cmd":"tts-on|tts-off"} -> toggle spoken replies
//! {"cmd":"standby-on|standby-off"}
//! {"cmd":"coach-on|coach-off"}
//! {"cmd":"wake-on|wake-off"}   -> require the wake word
//! {"cmd":"confirm-allow|confirm-deny"}
//! {"cmd":"ask <text>"}     -> run a text turn (the command bar)
//! {"cmd":"quit"}
//! ```
//!
//! `basejump ctl <cmd>` is the matching client, so the Omarchy shell plugin (or a
//! hotkey, or a script) can read state and drive the assistant without knowing
//! anything about the internals.

use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use serde::{Deserialize, Serialize};
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use tokio::net::{UnixListener, UnixStream};
use tokio::sync::broadcast;
use tracing::debug;

/// One coach-mode annotation, in logical display coordinates (the same space the
/// planner picks its coordinates in), so an overlay can draw it directly.
#[derive(Debug, Clone, Serialize, Deserialize, PartialEq)]
pub struct Annotation {
    pub x: f64,
    pub y: f64,
    pub width: Option<f64>,
    pub height: Option<f64>,
    pub label: String,
    pub shape: Option<String>,
    pub to_x: Option<f64>,
    pub to_y: Option<f64>,
}

/// Kokoro voices, the TTS the config example points at. Offered in the UI so a
/// voice can be picked without editing config.toml and restarting.
pub const VOICES: &[&str] = &[
    "af_heart",
    "af_alloy",
    "af_aoede",
    "af_bella",
    "af_jessica",
    "af_kore",
    "af_nicole",
    "af_nova",
    "af_river",
    "af_sarah",
    "af_sky",
    "am_adam",
    "am_echo",
    "am_eric",
    "am_fenrir",
    "am_liam",
    "am_michael",
    "am_onyx",
    "am_puck",
    "am_santa",
    "bf_alice",
    "bf_emma",
    "bf_isabella",
    "bf_lily",
    "bm_daniel",
    "bm_fable",
    "bm_george",
    "bm_lewis",
];

/// Live state mirrored to the UI. Kept flat and string-friendly so QML can bind
/// to it without a parser.
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Status {
    /// idle | listening | thinking | acting | confirm | paused | offline
    pub state: String,
    /// Free-text detail for the current state (the prompt, the action, the question).
    pub detail: String,
    /// Last transcript heard from the user.
    pub transcript: String,
    /// Last reply the assistant gave.
    pub answer: String,
    pub tts: bool,
    /// False while listening is toggled off: the microphone is released and
    /// nothing said is acted on.
    pub listening: bool,
    pub standby: bool,
    pub coach: bool,
    pub wake_required: bool,
    pub voice: String,
    /// Selectable TTS voices.
    pub voices: Vec<String>,
    /// Most recent actions, oldest first.
    pub recent: Vec<String>,
    /// Coach-mode annotations to draw over the desktop.
    pub annotations: Vec<Annotation>,
}

impl Default for Status {
    fn default() -> Self {
        Self {
            state: "idle".into(),
            detail: String::new(),
            transcript: String::new(),
            answer: String::new(),
            tts: false,
            listening: true,
            standby: false,
            coach: false,
            wake_required: false,
            voice: String::new(),
            voices: VOICES.iter().map(|v| v.to_string()).collect(),
            recent: Vec::new(),
            annotations: Vec::new(),
        }
    }
}

/// Shared, watchable snapshot of the assistant's state.
pub struct Board {
    status: Mutex<Status>,
    tx: broadcast::Sender<Status>,
}

impl Board {
    pub fn new() -> Arc<Self> {
        let (tx, _rx) = broadcast::channel(64);
        Arc::new(Self {
            status: Mutex::new(Status::default()),
            tx,
        })
    }

    pub fn snapshot(&self) -> Status {
        self.status
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    /// Mutate the status and wake every watcher.
    pub fn update(&self, f: impl FnOnce(&mut Status)) {
        let snapshot = {
            let mut guard = self.status.lock().unwrap_or_else(|e| e.into_inner());
            f(&mut guard);
            guard.clone()
        };
        let _ = self.tx.send(snapshot);
    }

    pub fn subscribe(&self) -> broadcast::Receiver<Status> {
        self.tx.subscribe()
    }
}

pub fn socket_path() -> PathBuf {
    let base = std::env::var("XDG_RUNTIME_DIR")
        .map(PathBuf::from)
        .unwrap_or_else(|_| std::env::temp_dir());
    base.join("basejump").join("ctl.sock")
}

/// Accept control connections until the process exits.
pub async fn serve(
    board: Arc<Board>,
    on_command: Arc<dyn Fn(String) + Send + Sync>,
) -> std::io::Result<()> {
    serve_at(&socket_path(), board, on_command).await
}

/// Same, on an explicit socket path (used by the tests).
pub async fn serve_at(
    path: &std::path::Path,
    board: Arc<Board>,
    on_command: Arc<dyn Fn(String) + Send + Sync>,
) -> std::io::Result<()> {
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let _ = std::fs::remove_file(path);
    let listener = UnixListener::bind(path)?;
    debug!(socket = %path.display(), "control socket listening");

    loop {
        let (stream, _) = listener.accept().await?;
        let board = board.clone();
        let on_command = on_command.clone();
        tokio::spawn(async move { handle(stream, board, on_command).await });
    }
}

async fn write_status(w: &mut tokio::net::unix::OwnedWriteHalf, status: &Status) -> bool {
    match serde_json::to_string(status) {
        Ok(line) => w.write_all(line.as_bytes()).await.is_ok() && w.write_all(b"\n").await.is_ok(),
        Err(_) => false,
    }
}

async fn handle(
    stream: UnixStream,
    board: Arc<Board>,
    on_command: Arc<dyn Fn(String) + Send + Sync>,
) {
    let (r, mut w) = stream.into_split();
    let mut lines = BufReader::new(r).lines();
    let Ok(Some(first)) = lines.next_line().await else {
        return;
    };
    let cmd = first.trim().to_string();

    if cmd == "watch" {
        let mut rx = board.subscribe();
        if !write_status(&mut w, &board.snapshot()).await {
            return;
        }
        loop {
            match rx.recv().await {
                Ok(status) => {
                    if !write_status(&mut w, &status).await {
                        return;
                    }
                }
                Err(broadcast::error::RecvError::Lagged(n)) => {
                    debug!(skipped = n, "control watcher lagged");
                }
                Err(broadcast::error::RecvError::Closed) => return,
            }
        }
    }

    if !cmd.is_empty() {
        on_command(cmd);
    }
    let _ = write_status(&mut w, &board.snapshot()).await;
}

/// `basejump ctl <cmd...>` / `basejump ctl watch`.
pub async fn run_ctl(args: &[String]) -> Result<(), Box<dyn std::error::Error>> {
    let cmd = args.join(" ");
    if cmd.trim().is_empty() {
        return Err("usage: basejump ctl <watch|stop|new-session|tts-on|tts-off|standby-on|standby-off|coach-on|coach-off|wake-on|wake-off|confirm-allow|confirm-deny|ask <text>|quit>".into());
    }
    if cmd.trim() == "watch" {
        return watch().await;
    }

    let path = socket_path();
    let stream = UnixStream::connect(&path).await.map_err(|e| {
        format!(
            "basejump voice is not running (no control socket at {}: {e})",
            path.display()
        )
    })?;

    let (r, mut w) = stream.into_split();
    w.write_all(cmd.as_bytes()).await?;
    w.write_all(b"\n").await?;

    let mut lines = BufReader::new(r).lines();
    while let Some(line) = lines.next_line().await? {
        if line.trim().is_empty() {
            continue;
        }
        println!("{line}");
        break;
    }
    Ok(())
}

/// Long-lived watcher for the UI: stays connected across `basejump voice` restarts
/// and emits `{"state":"offline"}` while it is not running, so a widget can hold
/// exactly one process and no polling timer.
async fn watch() -> Result<(), Box<dyn std::error::Error>> {
    use std::io::Write;
    use std::time::Duration;

    let path = socket_path();
    let offline = serde_json::to_string(&Status {
        state: "offline".into(),
        ..Default::default()
    })?;
    let mut last_line = String::new();
    let mut emit = |line: String| {
        if line == last_line {
            return;
        }
        println!("{line}");
        let _ = std::io::stdout().flush();
        last_line = line;
    };

    loop {
        match UnixStream::connect(&path).await {
            Ok(stream) => {
                let (r, mut w) = stream.into_split();
                w.write_all(b"watch\n").await?;
                let mut lines = BufReader::new(r).lines();
                loop {
                    match lines.next_line().await {
                        Ok(Some(line)) if !line.trim().is_empty() => emit(line),
                        Ok(Some(_)) => {}
                        // Daemon exited: report offline and go back to waiting.
                        Ok(None) | Err(_) => break,
                    }
                }
                emit(offline.clone());
            }
            Err(_) => emit(offline.clone()),
        }
        tokio::time::sleep(Duration::from_secs(2)).await;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;

    fn temp_socket(name: &str) -> PathBuf {
        std::env::temp_dir()
            .join(format!("basejump-ctl-{}-{name}", std::process::id()))
            .join("ctl.sock")
    }

    async fn wait_for_socket(path: &std::path::Path) {
        for _ in 0..100 {
            if path.exists() {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("control socket never appeared at {}", path.display());
    }

    #[test]
    fn board_publishes_updates_to_subscribers() {
        let board = Board::new();
        let mut rx = board.subscribe();
        board.update(|s| {
            s.state = "thinking".into();
            s.detail = "open firefox".into();
        });
        let seen = rx.try_recv().expect("watcher should receive the update");
        assert_eq!(seen.state, "thinking");
        assert_eq!(seen.detail, "open firefox");
        assert_eq!(board.snapshot().state, "thinking");
    }

    #[test]
    fn status_serializes_flat_json_for_qml() {
        let s = Status {
            state: "confirm".into(),
            ..Default::default()
        };
        let json = serde_json::to_string(&s).unwrap();
        assert!(json.contains("\"state\":\"confirm\""));
        assert!(json.contains("\"tts\":false"));
        // The UI renders the voice picker from this without asking again.
        assert!(json.contains("\"voices\":["));
    }

    #[test]
    fn annotations_round_trip_through_status() {
        let mut s = Status::default();
        s.annotations.push(Annotation {
            x: 100.0,
            y: 200.0,
            width: Some(40.0),
            height: Some(20.0),
            label: "Send".into(),
            shape: Some("circle".into()),
            to_x: None,
            to_y: None,
        });
        let json = serde_json::to_string(&s).unwrap();
        let back: Status = serde_json::from_str(&json).unwrap();
        assert_eq!(back.annotations.len(), 1);
        assert_eq!(back.annotations[0].label, "Send");
        assert_eq!(back.annotations[0].x, 100.0);
    }

    #[tokio::test]
    async fn watch_streams_every_change_and_commands_reach_the_daemon() {
        let path = temp_socket("watch");
        let board = Board::new();
        let commands: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));

        let seen = commands.clone();
        let on_command: Arc<dyn Fn(String) + Send + Sync> = Arc::new(move |cmd| {
            seen.lock().unwrap().push(cmd);
        });

        let serve_path = path.clone();
        let serve_board = board.clone();
        let server = tokio::spawn(async move {
            let _ = serve_at(&serve_path, serve_board, on_command).await;
        });
        wait_for_socket(&path).await;

        // A watcher gets the current status immediately, then every change.
        let stream = UnixStream::connect(&path).await.unwrap();
        let (r, mut w) = stream.into_split();
        w.write_all(b"watch\n").await.unwrap();
        let mut lines = BufReader::new(r).lines();

        let first = lines.next_line().await.unwrap().unwrap();
        let first: Status = serde_json::from_str(&first).unwrap();
        assert_eq!(first.state, "idle");

        board.update(|s| {
            s.state = "thinking".into();
            s.detail = "open firefox".into();
        });
        let second = lines.next_line().await.unwrap().unwrap();
        let second: Status = serde_json::from_str(&second).unwrap();
        assert_eq!(second.state, "thinking");
        assert_eq!(second.detail, "open firefox");

        // A one-shot command is delivered and answered with the current status.
        let stream = UnixStream::connect(&path).await.unwrap();
        let (r, mut w) = stream.into_split();
        w.write_all(b"stop\n").await.unwrap();
        let mut lines = BufReader::new(r).lines();
        let reply = lines.next_line().await.unwrap().unwrap();
        let reply: Status = serde_json::from_str(&reply).unwrap();
        assert_eq!(reply.state, "thinking");
        assert_eq!(commands.lock().unwrap().as_slice(), ["stop".to_string()]);

        server.abort();
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }

    #[tokio::test]
    async fn ask_command_keeps_its_argument_text() {
        let path = temp_socket("ask");
        let board = Board::new();
        let commands: Arc<Mutex<Vec<String>>> = Arc::new(Mutex::new(Vec::new()));
        let seen = commands.clone();
        let on_command: Arc<dyn Fn(String) + Send + Sync> = Arc::new(move |cmd| {
            seen.lock().unwrap().push(cmd);
        });

        let serve_path = path.clone();
        let serve_board = board.clone();
        let server = tokio::spawn(async move {
            let _ = serve_at(&serve_path, serve_board, on_command).await;
        });
        wait_for_socket(&path).await;

        let stream = UnixStream::connect(&path).await.unwrap();
        let (r, mut w) = stream.into_split();
        w.write_all("ask what is on my screen\n".as_bytes())
            .await
            .unwrap();
        let mut lines = BufReader::new(r).lines();
        let _ = lines.next_line().await.unwrap();

        assert_eq!(
            commands.lock().unwrap().as_slice(),
            ["ask what is on my screen".to_string()]
        );

        server.abort();
        let _ = std::fs::remove_dir_all(path.parent().unwrap());
    }
}
