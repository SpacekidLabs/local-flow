mod adaptive;
mod notes;
mod shortcuts;

use std::{
    collections::HashMap,
    fs,
    io::{BufRead, BufReader, Write},
    path::{Path, PathBuf},
    process::{Child, ChildStdin, Command, Stdio},
    sync::{
        atomic::{AtomicBool, AtomicU32, AtomicU64, Ordering},
        mpsc::{self, Receiver, RecvTimeoutError, Sender},
        Arc, Mutex,
    },
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use serde::{Deserialize, Serialize};
use tauri::{
    menu::{CheckMenuItem, Menu, MenuItem, PredefinedMenuItem},
    tray::{TrayIcon, TrayIconBuilder},
    Emitter, LogicalSize, Manager, PhysicalPosition, Position, Size,
};

const BUBBLE_COMPACT_WIDTH: f64 = 64.0;
const BUBBLE_COMPACT_HEIGHT: f64 = 36.0;
const BUBBLE_EXPANDED_WIDTH: f64 = 380.0;
const BUBBLE_EXPANDED_HEIGHT: f64 = 72.0;
const FIRST_PARTIAL_DELAY: Duration = Duration::from_millis(1150);
const PARTIAL_INTERVAL: Duration = Duration::from_millis(2600);
const PARTIAL_WINDOW_SECONDS: usize = 8;
const AUDIO_PREALLOCATE_SECONDS: usize = 30;
const MAX_HOTWORDS_CHARS: usize = 500;
const MAX_CONTEXT_CHARS: usize = 240;
static LAST_HISTORY_PRUNE_DAY: AtomicU64 = AtomicU64::new(u64::MAX);

#[derive(Debug, Clone, Serialize)]
struct StatusPayload {
    state: String,
    message: Option<String>,
    transcript: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
struct TranscriptPayload {
    text: String,
}

#[derive(Debug, Clone, Serialize)]
struct FinalTranscriptPayload {
    text: String,
    raw_text: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct TranscriptHistoryEntry {
    timestamp: u64,
    text: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    raw_text: Option<String>,
}

#[derive(Debug, Clone, Serialize)]
struct AudioLevelPayload {
    level: f32,
}

#[derive(Debug, Clone, Serialize)]
struct NoteDictationPayload {
    note_id: String,
    text: String,
}

#[derive(Debug, Clone, Serialize)]
struct NoteDictationStatePayload {
    note_id: String,
    state: String,
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
enum DictationTarget {
    #[default]
    External,
    TestField,
    NoteEditor(String),
}

impl DictationTarget {
    fn is_in_app(&self) -> bool {
        !matches!(self, Self::External)
    }
}

#[derive(Debug, Serialize)]
struct PermissionStatus {
    microphone: String,
    accessibility: bool,
    input_monitoring: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
struct AppSettings {
    onboarding_completed: bool,
    launch_at_login: bool,
    transcript_logging: bool,
    log_retention_days: u32,
    dictation_hotwords: String,
    adaptive_learning_enabled: bool,
    live_preview_enabled: bool,
    dictation_hotkey: String,
    fn_hold_to_talk: bool,
}

impl Default for AppSettings {
    fn default() -> Self {
        Self {
            onboarding_completed: false,
            launch_at_login: false,
            transcript_logging: false,
            log_retention_days: 30,
            dictation_hotwords: String::new(),
            adaptive_learning_enabled: true,
            live_preview_enabled: false,
            dictation_hotkey: shortcuts::DEFAULT_FALLBACK.to_string(),
            fn_hold_to_talk: false,
        }
    }
}

#[derive(Debug, Serialize)]
struct AppSnapshot {
    settings: AppSettings,
    permissions: PermissionStatus,
}

#[derive(Debug, Serialize)]
struct DiagnosticsPayload {
    settings: AppSettings,
    permissions: PermissionStatus,
    worker_path: String,
    worker_exists: bool,
    model_path: String,
    model_exists: bool,
    python_path: String,
    log_path: String,
    transcript_log_path: String,
    logs: String,
    transcript_logs: String,
    fn_listener_available: bool,
}

#[derive(Debug, Deserialize)]
struct WorkerMessage {
    #[serde(rename = "type")]
    message_type: String,
    text: Option<String>,
    raw_text: Option<String>,
    message: Option<String>,
    recording_id: Option<u64>,
    sequence: Option<u64>,
    queue_ms: Option<f64>,
    decode_ms: Option<f64>,
    speech_seconds: Option<f64>,
}

#[derive(Debug)]
struct RecordingResponseState {
    latest_partial_sequence: Option<u64>,
    partials_stale: bool,
    target: DictationTarget,
}

#[derive(Debug, Default)]
struct WorkerResponseState {
    recordings: HashMap<u64, RecordingResponseState>,
    active_recording_id: Option<u64>,
}

impl WorkerResponseState {
    fn begin_recording(&mut self, recording_id: u64, target: DictationTarget) {
        self.recordings.insert(
            recording_id,
            RecordingResponseState {
                latest_partial_sequence: None,
                partials_stale: false,
                target,
            },
        );
        self.active_recording_id = Some(recording_id);
    }

    fn note_partial_sent(&mut self, recording_id: u64, sequence: u64) {
        if let Some(recording) = self.recordings.get_mut(&recording_id) {
            if !recording.partials_stale {
                recording.latest_partial_sequence = Some(sequence);
            }
        }
    }

    fn mark_partials_stale(&mut self, recording_id: u64) {
        if let Some(recording) = self.recordings.get_mut(&recording_id) {
            recording.partials_stale = true;
        }
    }

    fn accepts_partial(&self, recording_id: Option<u64>, sequence: Option<u64>) -> bool {
        let (Some(recording_id), Some(sequence)) = (recording_id, sequence) else {
            return false;
        };
        self.recordings
            .get(&recording_id)
            .map(|recording| {
                !recording.partials_stale && recording.latest_partial_sequence == Some(sequence)
            })
            .unwrap_or(false)
    }

    fn take_final(&mut self, recording_id: Option<u64>) -> Option<DictationTarget> {
        let recording_id = recording_id?;
        let recording = self.recordings.remove(&recording_id)?;
        if self.active_recording_id == Some(recording_id) {
            self.active_recording_id = None;
        }
        Some(recording.target)
    }

    fn accepts_error(&self, recording_id: Option<u64>, sequence: Option<u64>) -> bool {
        match recording_id {
            None => true,
            Some(recording_id) => {
                let Some(recording) = self.recordings.get(&recording_id) else {
                    return false;
                };
                match (sequence, recording.latest_partial_sequence) {
                    (Some(sequence), Some(latest_partial_sequence))
                        if sequence <= latest_partial_sequence =>
                    {
                        self.accepts_partial(Some(recording_id), Some(sequence))
                    }
                    // Final commands receive a sequence from the worker even though Rust
                    // only assigns explicit sequence numbers to partial commands.
                    _ => true,
                }
            }
        }
    }

    fn target_for(&self, recording_id: Option<u64>) -> DictationTarget {
        recording_id
            .and_then(|id| self.recordings.get(&id))
            .or_else(|| {
                self.active_recording_id
                    .and_then(|id| self.recordings.get(&id))
            })
            .map(|recording| recording.target.clone())
            .unwrap_or_default()
    }

    fn discard(&mut self, recording_id: u64) {
        self.recordings.remove(&recording_id);
        if self.active_recording_id == Some(recording_id) {
            self.active_recording_id = None;
        }
    }
}

type SharedWorkerResponseState = Arc<Mutex<WorkerResponseState>>;

struct RecordingSession {
    id: u64,
    app: tauri::AppHandle,
    sample_rate: u32,
    samples: Arc<Mutex<Vec<f32>>>,
    audio_level: Arc<AtomicU32>,
    hotwords: String,
    prompt: String,
    target: DictationTarget,
    live_preview_enabled: bool,
    _stream: cpal::Stream,
}

struct Worker {
    stdin: Arc<Mutex<ChildStdin>>,
    _child: Mutex<Child>,
}

#[derive(Clone)]
struct WorkerClient {
    stdin: Arc<Mutex<ChildStdin>>,
}

struct LocalFlow {
    _worker: Worker,
    audio_tx: Sender<AudioCommand>,
    current_recording_id: AtomicU64,
    correction_generation: Arc<AtomicU64>,
    dictation_target: Mutex<DictationTarget>,
    panel_initialized: AtomicBool,
}

struct TrayState {
    _tray: TrayIcon<tauri::Wry>,
    launch_at_login_item: CheckMenuItem<tauri::Wry>,
}

enum AudioCommand {
    Start {
        app: tauri::AppHandle,
        id: u64,
        target: DictationTarget,
        prompt: String,
        live_preview_enabled: bool,
    },
    Stop {
        app: tauri::AppHandle,
    },
    Cancel {
        app: tauri::AppHandle,
    },
}

impl LocalFlow {
    fn new(app: &tauri::AppHandle) -> Result<Self, String> {
        debug_log("initializing LocalFlow");
        let response_state = Arc::new(Mutex::new(WorkerResponseState::default()));
        let worker = Worker::spawn(app, response_state.clone())?;
        let (audio_tx, audio_rx) = mpsc::channel();
        spawn_audio_thread(worker.client(), audio_rx, response_state);

        Ok(Self {
            _worker: worker,
            audio_tx,
            current_recording_id: AtomicU64::new(1),
            correction_generation: Arc::new(AtomicU64::new(0)),
            dictation_target: Mutex::new(DictationTarget::External),
            panel_initialized: AtomicBool::new(false),
        })
    }

    fn start_recording(self: &Arc<Self>, app: tauri::AppHandle) -> Result<(), String> {
        let id = self.current_recording_id.fetch_add(1, Ordering::SeqCst);
        let target = self.active_dictation_target(&app);
        let prompt = recording_prompt(&app, &target);
        let live_preview_enabled = load_settings(&app).live_preview_enabled;
        self.correction_generation.fetch_add(1, Ordering::SeqCst);
        debug_log(&format!("start_recording id={id} target={target:?}"));
        // Show feedback before cpal opens the microphone. Opening an input stream can take
        // long enough that a hold-to-talk overlay otherwise feels like it never appeared.
        if !target.is_in_app() {
            show_activity_window(&app);
        }
        let _ = app.emit_to(
            "main",
            "localflow://audio-level",
            AudioLevelPayload { level: 0.0 },
        );
        if let DictationTarget::NoteEditor(note_id) = &target {
            emit_note_dictation_state(&app, note_id, "listening");
        }
        if !target.is_in_app() {
            emit_status(&app, "recording", Some("Listening..."), None);
        }
        self.audio_tx
            .send(AudioCommand::Start {
                app,
                id,
                target,
                prompt,
                live_preview_enabled,
            })
            .map_err(|_| "Audio recorder thread is unavailable.".to_string())
    }

    fn active_dictation_target(&self, app: &tauri::AppHandle) -> DictationTarget {
        let settings_focused = app
            .get_webview_window("settings")
            .and_then(|window| window.is_focused().ok())
            .unwrap_or(false);
        let mut target = self
            .dictation_target
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if target.is_in_app() && !settings_focused {
            debug_log(&format!(
                "ignoring stale in-app dictation target {target:?}; settings is not focused"
            ));
            *target = DictationTarget::External;
        }
        target.clone()
    }

    fn stop_recording(self: &Arc<Self>, app: tauri::AppHandle) -> Result<(), String> {
        debug_log("stop_recording requested");
        self.audio_tx
            .send(AudioCommand::Stop { app })
            .map_err(|_| "Audio recorder thread is unavailable.".to_string())
    }

    fn cancel_recording(self: &Arc<Self>, app: tauri::AppHandle) -> Result<(), String> {
        debug_log("cancel_recording requested");
        self.audio_tx
            .send(AudioCommand::Cancel { app })
            .map_err(|_| "Audio recorder thread is unavailable.".to_string())
    }
}

impl Worker {
    fn spawn(
        app: &tauri::AppHandle,
        response_state: SharedWorkerResponseState,
    ) -> Result<Self, String> {
        let script_path = resolve_worker_path(app);
        let model_path = resolve_model_path(app);
        debug_log(&format!(
            "worker paths script={} exists={} model={} exists={}",
            script_path.display(),
            script_path.exists(),
            model_path.display(),
            model_path.exists()
        ));

        if !script_path.exists() {
            return Err(format!(
                "Python worker is missing at {}.",
                script_path.display()
            ));
        }

        if !model_path.exists() {
            return Err(format!(
                "Local model is missing at {}. Copy distil-small.en into models/distil-small.en.",
                model_path.display()
            ));
        }

        let python = resolve_python_path();
        debug_log(&format!("python path {}", python.display()));
        let mut child = Command::new(python)
            .arg("-u")
            .arg(&script_path)
            .env("LOCALFLOW_MODEL_PATH", &model_path)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped())
            .spawn()
            .map_err(|err| format!("Could not start Python worker: {err}"))?;

        let stdin = child
            .stdin
            .take()
            .ok_or_else(|| "Could not open Python worker stdin.".to_string())?;
        let stdout = child
            .stdout
            .take()
            .ok_or_else(|| "Could not open Python worker stdout.".to_string())?;
        let stderr = child
            .stderr
            .take()
            .ok_or_else(|| "Could not open Python worker stderr.".to_string())?;

        let app_for_stdout = app.clone();
        thread::spawn(move || {
            let reader = BufReader::new(stdout);
            for line in reader.lines().flatten() {
                match serde_json::from_str::<WorkerMessage>(&line) {
                    Ok(message) => {
                        debug_log(&format!(
                            "worker stdout type={} id={:?} seq={:?} chars={} queue_ms={:?} decode_ms={:?} speech_seconds={:?}",
                            message.message_type,
                            message.recording_id,
                            message.sequence,
                            message
                                .text
                                .as_ref()
                                .map(|text| text.chars().count())
                                .unwrap_or(0),
                            message.queue_ms,
                            message.decode_ms,
                            message.speech_seconds,
                        ));
                        handle_worker_message(&app_for_stdout, &response_state, message);
                    }
                    Err(err) => emit_status(
                        &app_for_stdout,
                        "error",
                        Some(&format!("Invalid worker response: {err}")),
                        None,
                    ),
                }
            }
        });

        let app_for_stderr = app.clone();
        thread::spawn(move || {
            let reader = BufReader::new(stderr);
            for line in reader.lines().flatten() {
                debug_log(&format!("worker stderr {line}"));
                eprintln!("LocalFlow worker: {line}");
                if line.contains("No module named") || line.contains("faster_whisper") {
                    emit_status(
                        &app_for_stderr,
                        "error",
                        Some("Python dependency missing. Install worker requirements."),
                        None,
                    );
                }
            }
        });

        Ok(Self {
            stdin: Arc::new(Mutex::new(stdin)),
            _child: Mutex::new(child),
        })
    }

    fn client(&self) -> WorkerClient {
        WorkerClient {
            stdin: self.stdin.clone(),
        }
    }
}

impl WorkerClient {
    fn send(
        &self,
        command: &str,
        recording_id: u64,
        sequence: Option<u64>,
        path: &Path,
        delete_after: bool,
        hotwords: Option<&str>,
        prompt: Option<&str>,
    ) -> Result<(), String> {
        let mut payload = serde_json::json!({
            "type": command,
            "recording_id": recording_id,
            "path": path,
            "delete_after": delete_after
        });
        if let Some(sequence) = sequence {
            payload["sequence"] = serde_json::json!(sequence);
        }
        if let Some(hotwords) = hotwords.filter(|value| !value.trim().is_empty()) {
            payload["hotwords"] = serde_json::json!(hotwords);
        }
        if let Some(prompt) = prompt.filter(|value| !value.trim().is_empty()) {
            payload["context"] = serde_json::json!(prompt);
        }
        debug_log(&format!(
            "worker send command={command} id={recording_id} seq={sequence:?} path={} exists={}",
            path.display(),
            path.exists()
        ));

        let mut stdin = self
            .stdin
            .lock()
            .map_err(|_| "Python worker stdin is unavailable.".to_string())?;
        writeln!(stdin, "{payload}")
            .and_then(|_| stdin.flush())
            .map_err(|err| format!("Could not send audio to Python worker: {err}"))
    }
}

fn spawn_audio_thread(
    worker: WorkerClient,
    rx: Receiver<AudioCommand>,
    response_state: SharedWorkerResponseState,
) {
    thread::spawn(move || {
        let mut session: Option<RecordingSession> = None;
        let mut last_partial = Instant::now();
        let mut partial_seq = 0_u64;

        loop {
            match rx.recv_timeout(Duration::from_millis(45)) {
                Ok(AudioCommand::Start {
                    app,
                    id,
                    target,
                    prompt,
                    live_preview_enabled,
                }) => {
                    debug_log(&format!("audio thread start id={id} target={target:?}"));
                    if session.is_some() {
                        debug_log("audio thread ignored start because a session is active");
                        continue;
                    }
                    match create_recording_session(
                        id,
                        &app,
                        target.clone(),
                        prompt,
                        live_preview_enabled,
                    ) {
                        Ok(new_session) => {
                            debug_log(&format!(
                                "recording session started id={} sample_rate={}",
                                new_session.id, new_session.sample_rate
                            ));
                            response_state
                                .lock()
                                .unwrap_or_else(|poisoned| poisoned.into_inner())
                                .begin_recording(new_session.id, new_session.target.clone());
                            last_partial = Instant::now();
                            partial_seq = 0;
                            session = Some(new_session);
                        }
                        Err(err) => {
                            debug_log(&format!("recording start error {err}"));
                            emit_target_error(&app, &target, &err);
                        }
                    }
                }
                Ok(AudioCommand::Stop { app }) => {
                    debug_log("audio thread stop");
                    if let Some(done) = session.take() {
                        let _ = app.emit_to(
                            "main",
                            "localflow://audio-level",
                            AudioLevelPayload { level: 0.0 },
                        );
                        finalize_recording(done, &worker, &app, &response_state);
                    } else {
                        debug_log("audio thread stop ignored because no session is active");
                    }
                }
                Ok(AudioCommand::Cancel { app }) => {
                    debug_log("audio thread cancel");
                    if let Some(cancelled) = session.take() {
                        response_state
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner())
                            .discard(cancelled.id);
                        let _ = app.emit_to(
                            "main",
                            "localflow://audio-level",
                            AudioLevelPayload { level: 0.0 },
                        );
                        match cancelled.target {
                            DictationTarget::NoteEditor(note_id) => {
                                emit_note_dictation_state(&app, &note_id, "idle");
                            }
                            DictationTarget::External => {
                                emit_idle_status(&app);
                                show_bubble(&app);
                            }
                            DictationTarget::TestField => {}
                        }
                    }
                }
                Err(RecvTimeoutError::Timeout) => {
                    if let Some(active) = session.as_ref() {
                        if !active.target.is_in_app() {
                            let level = f32::from_bits(active.audio_level.load(Ordering::Relaxed));
                            let _ = active.app.emit_to(
                                "main",
                                "localflow://audio-level",
                                AudioLevelPayload { level },
                            );
                        }
                        // In-app fields receive only the authoritative final result.
                        // Decoding previews that are never rendered can otherwise delay it.
                        if active.target.is_in_app() || !active.live_preview_enabled {
                            continue;
                        }
                        let delay = if partial_seq == 0 {
                            FIRST_PARTIAL_DELAY
                        } else {
                            PARTIAL_INTERVAL
                        };
                        if last_partial.elapsed() >= delay {
                            let next_sequence = partial_seq + 1;
                            if send_partial(active, &worker, &response_state, next_sequence) {
                                partial_seq = next_sequence;
                            }
                            last_partial = Instant::now();
                        }
                    }
                }
                Err(RecvTimeoutError::Disconnected) => break,
            }
        }
    });
}

fn create_recording_session(
    id: u64,
    app: &tauri::AppHandle,
    target: DictationTarget,
    prompt: String,
    live_preview_enabled: bool,
) -> Result<RecordingSession, String> {
    let host = cpal::default_host();
    let device = host
        .default_input_device()
        .ok_or_else(|| "No microphone input device is available.".to_string())?;
    debug_log(&format!(
        "default input device {}",
        device.name().unwrap_or_else(|_| "unknown".to_string())
    ));
    let supported = device
        .default_input_config()
        .map_err(|err| format!("Could not open microphone: {err}"))?;
    let sample_rate = supported.sample_rate().0;
    let channels = supported.channels() as usize;
    let config: cpal::StreamConfig = supported.clone().into();
    let samples = Arc::new(Mutex::new(Vec::<f32>::with_capacity(
        sample_rate as usize * AUDIO_PREALLOCATE_SECONDS,
    )));
    let samples_for_stream = samples.clone();
    let audio_level = Arc::new(AtomicU32::new(0.0_f32.to_bits()));
    let level_for_stream = audio_level.clone();
    let err_fn = |err| eprintln!("LocalFlow microphone stream error: {err}");

    let stream = match supported.sample_format() {
        cpal::SampleFormat::F32 => device.build_input_stream(
            &config,
            move |data: &[f32], _| {
                let level = collect_f32(data, channels, &samples_for_stream);
                level_for_stream.store(level.to_bits(), Ordering::Relaxed);
            },
            err_fn,
            None,
        ),
        cpal::SampleFormat::I16 => device.build_input_stream(
            &config,
            move |data: &[i16], _| {
                let level = collect_i16(data, channels, &samples_for_stream);
                level_for_stream.store(level.to_bits(), Ordering::Relaxed);
            },
            err_fn,
            None,
        ),
        cpal::SampleFormat::U16 => device.build_input_stream(
            &config,
            move |data: &[u16], _| {
                let level = collect_u16(data, channels, &samples_for_stream);
                level_for_stream.store(level.to_bits(), Ordering::Relaxed);
            },
            err_fn,
            None,
        ),
        other => {
            return Err(format!("Unsupported microphone sample format: {other:?}"));
        }
    }
    .map_err(|err| format!("Could not create microphone stream: {err}"))?;

    stream
        .play()
        .map_err(|err| format!("Could not start microphone stream: {err}"))?;

    Ok(RecordingSession {
        id,
        app: app.clone(),
        sample_rate,
        samples,
        audio_level,
        hotwords: recording_hotwords(app),
        prompt,
        target,
        live_preview_enabled,
        _stream: stream,
    })
}

fn send_partial(
    session: &RecordingSession,
    worker: &WorkerClient,
    response_state: &SharedWorkerResponseState,
    sequence: u64,
) -> bool {
    let (samples, total_samples) = snapshot_recent_samples(
        &session.samples,
        session.sample_rate,
        PARTIAL_WINDOW_SECONDS,
    );
    if samples.len() < session.sample_rate as usize {
        return false;
    }
    debug_log(&format!(
        "partial seq={sequence} samples={} seconds={:.2} total_seconds={:.2}",
        samples.len(),
        samples.len() as f32 / session.sample_rate as f32,
        total_samples as f32 / session.sample_rate as f32,
    ));

    let path = temp_wav_path(session.id, &format!("partial-{sequence}"));
    if let Err(err) = write_wav(&path, session.sample_rate, &samples) {
        debug_log(&format!("partial wav write failed seq={sequence} {err}"));
        return false;
    }

    // Publish freshness before writing to the worker pipe: a very short decode could
    // otherwise reach the stdout reader before the sequence becomes visible there.
    response_state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .note_partial_sent(session.id, sequence);
    if let Err(err) = worker.send(
        "partial",
        session.id,
        Some(sequence),
        &path,
        true,
        Some(&session.hotwords),
        Some(&session.prompt),
    ) {
        debug_log(&format!("worker partial send failed seq={sequence} {err}"));
        return false;
    }

    true
}

fn finalize_recording(
    session: RecordingSession,
    worker: &WorkerClient,
    app: &tauri::AppHandle,
    response_state: &SharedWorkerResponseState,
) {
    // No partial result may update the UI once the user has released the hotkey.
    response_state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .mark_partials_stale(session.id);
    if let DictationTarget::NoteEditor(note_id) = &session.target {
        emit_note_dictation_state(app, note_id, "transcribing");
    }
    if !session.target.is_in_app() {
        emit_status(app, "transcribing", Some("Finishing locally..."), None);
    }
    let samples = snapshot_samples(&session.samples);
    debug_log(&format!(
        "finalize id={} samples={} seconds={:.2}",
        session.id,
        samples.len(),
        samples.len() as f32 / session.sample_rate as f32
    ));
    if samples.len() < (session.sample_rate as usize / 8) {
        emit_target_error(
            app,
            &session.target,
            "Recording was too short to transcribe.",
        );
        discard_recording_response(response_state, session.id);
        return;
    }

    let path = temp_wav_path(session.id, "final");
    if let Err(err) = write_wav(&path, session.sample_rate, &samples) {
        debug_log(&format!("final wav write failed {err}"));
        emit_target_error(
            app,
            &session.target,
            &format!("Could not write recording: {err}"),
        );
        discard_recording_response(response_state, session.id);
        return;
    }

    debug_log(&format!("final wav written {}", path.display()));
    if let Err(err) = worker.send(
        "final",
        session.id,
        None,
        &path,
        true,
        Some(&session.hotwords),
        Some(&session.prompt),
    ) {
        debug_log(&format!("worker final send failed {err}"));
        emit_target_error(app, &session.target, &err);
        discard_recording_response(response_state, session.id);
    }
}

fn discard_recording_response(response_state: &SharedWorkerResponseState, recording_id: u64) {
    response_state
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .discard(recording_id);
}

fn recording_prompt(app: &tauri::AppHandle, target: &DictationTarget) -> String {
    match target {
        // External fields can change between invocations, so carrying prior text
        // across applications would bias unrelated dictations. Note context is
        // filled from the selected note once the notes store is available.
        DictationTarget::External | DictationTarget::TestField => String::new(),
        DictationTarget::NoteEditor(note_id) => app
            .try_state::<Arc<notes::NotesStore>>()
            .and_then(|store| store.read(note_id).ok())
            .map(|note| note_context_prompt(&note.title, &note.body))
            .unwrap_or_default(),
    }
}

fn note_context_prompt(title: &str, body: &str) -> String {
    let title = title.trim();
    let body = body.trim();
    if title.is_empty() {
        return trailing_chars(body, MAX_CONTEXT_CHARS);
    }
    if body.is_empty() {
        return title.chars().take(MAX_CONTEXT_CHARS).collect();
    }

    // Preserve the note's subject while giving most of the prompt budget to
    // the immediately preceding prose.
    let title: String = title.chars().take(80).collect();
    let body_limit = MAX_CONTEXT_CHARS.saturating_sub(title.chars().count() + 2);
    format!("{title}. {}", trailing_chars(body, body_limit))
}

fn trailing_chars(value: &str, limit: usize) -> String {
    let count = value.chars().count();
    value.chars().skip(count.saturating_sub(limit)).collect()
}

fn emit_target_error(app: &tauri::AppHandle, target: &DictationTarget, message: &str) {
    match target {
        DictationTarget::External => {
            show_activity_window(app);
            emit_status(app, "error", Some(message), None);
        }
        DictationTarget::TestField => {
            let _ = app.emit_to(
                "settings",
                "localflow://test-error",
                TranscriptPayload {
                    text: message.to_string(),
                },
            );
        }
        DictationTarget::NoteEditor(note_id) => {
            emit_note_dictation_state(app, note_id, "idle");
            let _ = app.emit_to(
                "settings",
                "localflow://note-error",
                NoteDictationPayload {
                    note_id: note_id.clone(),
                    text: message.to_string(),
                },
            );
        }
    }
}

fn emit_note_dictation_state(app: &tauri::AppHandle, note_id: &str, state: &str) {
    let _ = app.emit_to(
        "settings",
        "localflow://note-dictation-state",
        NoteDictationStatePayload {
            note_id: note_id.to_string(),
            state: state.to_string(),
        },
    );
}

fn handle_worker_message(
    app: &tauri::AppHandle,
    response_state: &SharedWorkerResponseState,
    message: WorkerMessage,
) {
    debug_log(&format!(
        "handle worker message type={} id={:?} seq={:?}",
        message.message_type, message.recording_id, message.sequence
    ));
    match message.message_type.as_str() {
        "ready" => emit_idle_status(app),
        "partial" => {
            let (fresh, target) = {
                let state = response_state
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                (
                    state.accepts_partial(message.recording_id, message.sequence),
                    state.target_for(message.recording_id),
                )
            };
            if !fresh {
                debug_log(&format!(
                    "ignored stale partial id={:?} seq={:?}",
                    message.recording_id, message.sequence
                ));
                return;
            }
            if target.is_in_app() {
                return;
            }

            // An empty fresh partial intentionally clears text left by the previous decode.
            let text = message.text.unwrap_or_default();
            let _ = app.emit_to("main", "localflow://partial", TranscriptPayload { text });
        }
        "final" => {
            let target = response_state
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .take_final(message.recording_id);
            let Some(target) = target else {
                debug_log(&format!(
                    "ignored stale or duplicate final id={:?}",
                    message.recording_id
                ));
                return;
            };

            let text = message.text.unwrap_or_default();
            let raw_text = message
                .raw_text
                .filter(|raw| !raw.trim().is_empty())
                .unwrap_or_else(|| text.clone());
            debug_log(&format!("final text chars={}", text.chars().count()));
            if text.trim().is_empty() {
                emit_target_error(
                    app,
                    &target,
                    "No speech detected. Hold the shortcut until you finish speaking.",
                );
                return;
            }

            match target {
                DictationTarget::TestField => {
                    let _ = app.emit_to(
                        "settings",
                        "localflow://test-dictation",
                        TranscriptPayload { text },
                    );
                    return;
                }
                DictationTarget::NoteEditor(note_id) => {
                    let _ = app.emit_to(
                        "settings",
                        "localflow://note-dictation",
                        NoteDictationPayload {
                            note_id: note_id.clone(),
                            text,
                        },
                    );
                    emit_note_dictation_state(app, &note_id, "idle");
                    return;
                }
                DictationTarget::External => {}
            }

            maybe_log_transcript(app, &text, &raw_text);
            let _ = app.emit_to(
                "main",
                "localflow://final",
                FinalTranscriptPayload {
                    text: text.clone(),
                    raw_text,
                },
            );

            emit_status(app, "inserting", Some("Pasting transcript..."), Some(&text));
            match insert_text(&text) {
                Ok(()) => {
                    debug_log("insert_text ok");
                    let settings = load_settings(app);
                    if settings.adaptive_learning_enabled {
                        if let Some(flow) = app.try_state::<Arc<LocalFlow>>() {
                            let expected_generation =
                                flow.correction_generation.load(Ordering::SeqCst);
                            adaptive::schedule_correction_probe(
                                app.clone(),
                                adaptive_vocabulary_path(),
                                text.clone(),
                                flow.correction_generation.clone(),
                                expected_generation,
                            );
                        }
                    }
                    emit_status(app, "inserted", Some("Inserted."), Some(&text));
                    schedule_bubble_collapse(app, Duration::from_millis(1200));
                }
                Err(err) => {
                    debug_log(&format!("insert_text failed {err}"));
                    let _ = copy_to_clipboard(&text);
                    if err.contains("Accessibility") {
                        show_activity_window(app);
                        emit_status(app, "permission_needed", Some(&err), Some(&text));
                    } else {
                        emit_status(
                            app,
                            "copied",
                            Some(&format!("{err} Copied instead.")),
                            Some(&text),
                        );
                    }
                }
            }
        }
        "error" => {
            let (fresh, target) = {
                let state = response_state
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                (
                    state.accepts_error(message.recording_id, message.sequence),
                    state.target_for(message.recording_id),
                )
            };
            if !fresh {
                debug_log(&format!(
                    "ignored stale worker error id={:?} seq={:?}",
                    message.recording_id, message.sequence
                ));
                return;
            }

            let error_message = message
                .message
                .as_deref()
                .unwrap_or("Could not transcribe that recording. Try again.");
            emit_target_error(app, &target, error_message);
        }
        _ => {}
    }
}

fn collect_f32(input: &[f32], channels: usize, samples: &Arc<Mutex<Vec<f32>>>) -> f32 {
    let mut energy = 0.0;
    let mut count = 0;
    if let Ok(mut out) = samples.lock() {
        for frame in input.chunks(channels) {
            let sum: f32 = frame.iter().copied().sum();
            let sample = (sum / channels as f32).clamp(-1.0, 1.0);
            energy += sample * sample;
            count += 1;
            out.push(sample);
        }
    }
    normalized_audio_level(energy, count)
}

fn collect_i16(input: &[i16], channels: usize, samples: &Arc<Mutex<Vec<f32>>>) -> f32 {
    let mut energy = 0.0;
    let mut count = 0;
    if let Ok(mut out) = samples.lock() {
        for frame in input.chunks(channels) {
            let sum: f32 = frame
                .iter()
                .map(|sample| *sample as f32 / i16::MAX as f32)
                .sum();
            let sample = (sum / channels as f32).clamp(-1.0, 1.0);
            energy += sample * sample;
            count += 1;
            out.push(sample);
        }
    }
    normalized_audio_level(energy, count)
}

fn collect_u16(input: &[u16], channels: usize, samples: &Arc<Mutex<Vec<f32>>>) -> f32 {
    let mut energy = 0.0;
    let mut count = 0;
    if let Ok(mut out) = samples.lock() {
        for frame in input.chunks(channels) {
            let sum: f32 = frame
                .iter()
                .map(|sample| (*sample as f32 / u16::MAX as f32) * 2.0 - 1.0)
                .sum();
            let sample = (sum / channels as f32).clamp(-1.0, 1.0);
            energy += sample * sample;
            count += 1;
            out.push(sample);
        }
    }
    normalized_audio_level(energy, count)
}

fn normalized_audio_level(energy: f32, count: usize) -> f32 {
    if count == 0 {
        return 0.0;
    }
    ((energy / count as f32).sqrt() * 7.0).clamp(0.0, 1.0)
}

fn snapshot_samples(samples: &Arc<Mutex<Vec<f32>>>) -> Vec<f32> {
    samples
        .lock()
        .map(|samples| samples.clone())
        .unwrap_or_default()
}

fn recent_sample_window(samples: &[f32], sample_rate: u32, max_seconds: usize) -> &[f32] {
    let max_samples = (sample_rate as usize).saturating_mul(max_seconds);
    let start = samples.len().saturating_sub(max_samples);
    &samples[start..]
}

fn snapshot_recent_samples(
    samples: &Arc<Mutex<Vec<f32>>>,
    sample_rate: u32,
    max_seconds: usize,
) -> (Vec<f32>, usize) {
    samples
        .lock()
        .map(|samples| {
            let total_samples = samples.len();
            (
                recent_sample_window(&samples, sample_rate, max_seconds).to_vec(),
                total_samples,
            )
        })
        .unwrap_or_default()
}

fn write_wav(path: &Path, sample_rate: u32, samples: &[f32]) -> Result<(), hound::Error> {
    let spec = hound::WavSpec {
        channels: 1,
        sample_rate,
        bits_per_sample: 16,
        sample_format: hound::SampleFormat::Int,
    };
    let mut writer = hound::WavWriter::create(path, spec)?;
    for sample in samples {
        let value = (sample.clamp(-1.0, 1.0) * i16::MAX as f32) as i16;
        writer.write_sample(value)?;
    }
    writer.finalize()
}

fn temp_wav_path(recording_id: u64, kind: &str) -> PathBuf {
    let millis = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis();
    std::env::temp_dir().join(format!("localflow-{recording_id}-{kind}-{millis}.wav"))
}

fn repo_root() -> PathBuf {
    PathBuf::from(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .unwrap_or_else(|| Path::new("."))
        .to_path_buf()
}

fn resolve_worker_path(app: &tauri::AppHandle) -> PathBuf {
    if let Ok(path) = std::env::var("LOCALFLOW_WORKER_PATH") {
        return PathBuf::from(path);
    }

    if let Ok(resource_dir) = app.path().resource_dir() {
        for bundled in [
            resource_dir.join("worker").join("transcriber.py"),
            resource_dir
                .join("_up_")
                .join("worker")
                .join("transcriber.py"),
        ] {
            if bundled.exists() {
                return bundled;
            }
        }
    }

    repo_root().join("worker").join("transcriber.py")
}

fn resolve_model_path(app: &tauri::AppHandle) -> PathBuf {
    if let Ok(path) = std::env::var("LOCALFLOW_MODEL_PATH") {
        return PathBuf::from(path);
    }

    if let Ok(resource_dir) = app.path().resource_dir() {
        for bundled in [
            resource_dir.join("models").join("distil-small.en"),
            resource_dir
                .join("_up_")
                .join("models")
                .join("distil-small.en"),
        ] {
            if bundled.exists() {
                return bundled;
            }
        }
    }

    repo_root().join("models").join("distil-small.en")
}

fn resolve_python_path() -> PathBuf {
    if let Ok(path) = std::env::var("LOCALFLOW_PYTHON") {
        return PathBuf::from(path);
    }

    let venv_python = repo_root().join(".venv").join("bin").join("python");
    if venv_python.exists() {
        return venv_python;
    }

    PathBuf::from("python3")
}

fn fallback_hotkey(settings: &AppSettings) -> global_hotkey::hotkey::HotKey {
    shortcuts::parse_fallback(&settings.dictation_hotkey).unwrap_or_else(|_| {
        shortcuts::parse_fallback(shortcuts::DEFAULT_FALLBACK)
            .expect("the built-in fallback shortcut must be valid")
    })
}

fn shortcut_label(settings: &AppSettings) -> String {
    let fallback = shortcuts::label(fallback_hotkey(settings));
    if settings.fn_hold_to_talk {
        format!("Fn or {fallback}")
    } else {
        fallback
    }
}

fn shortcut_hint(app: &tauri::AppHandle) -> String {
    format!("Hold {}", shortcut_label(&load_settings(app)))
}

fn emit_idle_status(app: &tauri::AppHandle) {
    let message = shortcut_hint(app);
    emit_status(app, "idle", Some(&message), None);
}

fn emit_status(
    app: &tauri::AppHandle,
    state: &str,
    message: Option<&str>,
    transcript: Option<&str>,
) {
    let _ = app.emit_to(
        "main",
        "localflow://status",
        StatusPayload {
            state: state.to_string(),
            message: message.map(ToString::to_string),
            transcript: transcript.map(ToString::to_string),
        },
    );
}

fn schedule_bubble_collapse(app: &tauri::AppHandle, delay: Duration) {
    let app = app.clone();
    thread::spawn(move || {
        thread::sleep(delay);
        emit_idle_status(&app);
        show_bubble(&app);
    });
}

#[cfg(target_os = "macos")]
fn elevate_overlay_window(window: &tauri::WebviewWindow) {
    use objc2_app_kit::{NSWindow, NSWindowCollectionBehavior};

    // kCGOverlayWindowLevel. This stays above application, floating, status, and menu windows
    // without entering the screen-saver/lock-screen levels.
    const OVERLAY_WINDOW_LEVEL: isize = 102;

    let window_for_main_thread = window.clone();
    let _ = window.run_on_main_thread(move || {
        let Ok(native_window) = window_for_main_thread.ns_window() else {
            return;
        };
        let native_window = unsafe { &*(native_window.cast::<NSWindow>()) };
        let mut behavior = native_window.collectionBehavior();
        behavior.remove(
            NSWindowCollectionBehavior::MoveToActiveSpace
                | NSWindowCollectionBehavior::Managed
                | NSWindowCollectionBehavior::Stationary
                | NSWindowCollectionBehavior::ParticipatesInCycle
                | NSWindowCollectionBehavior::FullScreenPrimary
                | NSWindowCollectionBehavior::FullScreenNone
                | NSWindowCollectionBehavior::FullScreenAllowsTiling
                | NSWindowCollectionBehavior::Primary
                | NSWindowCollectionBehavior::Auxiliary,
        );
        behavior.insert(
            NSWindowCollectionBehavior::CanJoinAllSpaces
                | NSWindowCollectionBehavior::Transient
                | NSWindowCollectionBehavior::IgnoresCycle
                | NSWindowCollectionBehavior::FullScreenAuxiliary
                | NSWindowCollectionBehavior::FullScreenDisallowsTiling
                | NSWindowCollectionBehavior::CanJoinAllApplications,
        );
        native_window.setCollectionBehavior(behavior);
        native_window.setHidesOnDeactivate(false);
        native_window.setCanHide(false);
        native_window.setAcceptsMouseMovedEvents(true);
        native_window.setIgnoresMouseEvents(false);
        native_window.setLevel(OVERLAY_WINDOW_LEVEL);
        native_window.orderFrontRegardless();
        debug_log(&format!(
            "overlay native level={} collection_behavior={}",
            native_window.level(),
            native_window.collectionBehavior().0
        ));
    });
}

#[cfg(not(target_os = "macos"))]
fn elevate_overlay_window(_window: &tauri::WebviewWindow) {}

#[cfg(target_os = "macos")]
fn install_overlay_hover_tracking(app: &tauri::AppHandle) {
    use objc2::AnyThread;
    use objc2_app_kit::{NSTrackingArea, NSTrackingAreaOptions, NSView};

    let Some(window) = app.get_webview_window("main") else {
        debug_log("could not install overlay hover tracking: main window unavailable");
        return;
    };

    let result = window.with_webview(|webview| unsafe {
        let view: &NSView = &*webview.inner().cast();
        let options = NSTrackingAreaOptions::MouseEnteredAndExited
            | NSTrackingAreaOptions::MouseMoved
            | NSTrackingAreaOptions::ActiveAlways
            | NSTrackingAreaOptions::InVisibleRect;
        let area = NSTrackingArea::initWithRect_options_owner_userInfo(
            NSTrackingArea::alloc(),
            view.bounds(),
            options,
            Some(view),
            None,
        );
        view.addTrackingArea(&area);
    });

    match result {
        Ok(()) => debug_log("installed always-active overlay hover tracking"),
        Err(error) => debug_log(&format!(
            "could not install overlay hover tracking: {error}"
        )),
    }
}

#[cfg(not(target_os = "macos"))]
fn install_overlay_hover_tracking(_app: &tauri::AppHandle) {}

#[cfg(target_os = "macos")]
fn animate_overlay_resize(window: &tauri::WebviewWindow, width: f64, height: f64) {
    use objc2_app_kit::NSWindow;

    let window_for_main_thread = window.clone();
    let _ = window.run_on_main_thread(move || {
        let Ok(native_window) = window_for_main_thread.ns_window() else {
            return;
        };
        let native_window = unsafe { &*(native_window.cast::<NSWindow>()) };
        let mut target_frame = native_window.frame();
        target_frame.origin.x += (target_frame.size.width - width) / 2.0;
        target_frame.size.width = width;
        target_frame.size.height = height;
        native_window.setFrame_display_animate(target_frame, true, true);
    });
}

#[cfg(not(target_os = "macos"))]
fn animate_overlay_resize(_window: &tauri::WebviewWindow, _width: f64, _height: f64) {}

fn show_bubble_at_size(app: &tauri::AppHandle, width: f64, height: f64) {
    if let Some(window) = app.get_webview_window("main") {
        let _ = app.emit_to("main", "localflow://view", "bubble");
        let _ = window.set_focusable(false);
        let _ = window.set_visible_on_all_workspaces(true);
        let _ = window.unminimize();
        // On macOS Tao implements this setter as an asynchronous change to the much lower
        // NSFloatingWindowLevel. Calling it here can run after `elevate_overlay_window` and
        // silently demote the HUD. The native presentation below is the sole macOS authority.
        #[cfg(not(target_os = "macos"))]
        let _ = window.set_always_on_top(true);
        // Match the familiar dictation affordance: compact and centered just above the Dock.
        // Monitor geometry is physical pixels, so scale the logical window dimensions too.
        let cursor_monitor = window
            .cursor_position()
            .ok()
            .and_then(|cursor| window.monitor_from_point(cursor.x, cursor.y).ok().flatten());
        let current_monitor = window.current_monitor().ok().flatten();
        let monitor = cursor_monitor.or_else(|| window.current_monitor().ok().flatten());
        let animate_resize = window.is_visible().unwrap_or(false)
            && current_monitor
                .as_ref()
                .zip(monitor.as_ref())
                .map(|(current, target)| current.position() == target.position())
                .unwrap_or(false);

        if animate_resize {
            animate_overlay_resize(&window, width, height);
        } else {
            let _ = window.set_size(Size::Logical(LogicalSize { width, height }));
        }

        if let Some(monitor) = monitor {
            if !animate_resize {
                let size = monitor.size();
                let pos = monitor.position();
                let scale = monitor.scale_factor();
                let width = (width * scale).round() as i32;
                let height = (height * scale).round() as i32;
                let bottom_margin = (84.0 * scale).round() as i32;
                let x = pos.x + ((size.width as i32 - width) / 2).max(12);
                let y = pos.y + (size.height as i32 - height - bottom_margin).max(12);
                let _ = window.set_position(Position::Physical(PhysicalPosition { x, y }));
            }
        }
        let _ = window.show();
        elevate_overlay_window(&window);
    }
}

fn show_bubble(app: &tauri::AppHandle) {
    debug_log("showing compact bubble");
    show_bubble_at_size(app, BUBBLE_COMPACT_WIDTH, BUBBLE_COMPACT_HEIGHT);
}

fn show_activity_window(app: &tauri::AppHandle) {
    debug_log("showing expanded bubble");
    show_bubble_at_size(app, BUBBLE_EXPANDED_WIDTH, BUBBLE_EXPANDED_HEIGHT);
}

fn show_panel(app: &tauri::AppHandle, view: &str) {
    emit_idle_status(app);
    show_bubble(app);
    if let Some(window) = app.get_webview_window("settings") {
        let _ = app.emit_to("settings", "localflow://view", view);
        let first_show = app
            .try_state::<Arc<LocalFlow>>()
            .map(|flow| !flow.panel_initialized.swap(true, Ordering::SeqCst))
            .unwrap_or(false);
        if first_show {
            let _ = window.set_size(Size::Logical(LogicalSize {
                width: 940.0,
                height: 720.0,
            }));
            let _ = window.center();
        }
        let _ = window.set_focusable(true);
        let _ = window.set_always_on_top(false);
        let _ = window.unminimize();
        let _ = window.show();
        let _ = window.set_focus();
    }
}

fn show_new_note(app: &tauri::AppHandle) {
    show_panel(app, "diagnostics");
    let _ = app.emit_to("settings", "localflow://open-settings-page", "notes");
}

fn clear_dictation_target(app: &tauri::AppHandle) {
    if let Some(flow) = app.try_state::<Arc<LocalFlow>>() {
        let mut target = flow
            .dictation_target
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if target.is_in_app() {
            debug_log(&format!(
                "settings lost focus; resetting dictation target from {target:?}"
            ));
            *target = DictationTarget::External;
        }
    }
}

#[tauri::command]
fn collapse_bubble(app: tauri::AppHandle) {
    show_bubble(&app);
}

#[tauri::command]
fn expand_bubble(app: tauri::AppHandle) {
    show_activity_window(&app);
}

#[tauri::command]
fn begin_overlay_dictation(app: tauri::AppHandle) -> Result<(), String> {
    shortcuts::dispatch(&app)?.press(shortcuts::ShortcutSource::Overlay);
    Ok(())
}

#[tauri::command]
fn end_overlay_dictation(app: tauri::AppHandle) -> Result<(), String> {
    shortcuts::dispatch(&app)?.release(shortcuts::ShortcutSource::Overlay);
    Ok(())
}

#[tauri::command]
fn close_panel(app: tauri::AppHandle) {
    clear_dictation_target(&app);
    if let Some(window) = app.get_webview_window("settings") {
        let _ = window.hide();
    }
    show_bubble(&app);
}

#[tauri::command]
fn copy_text(text: String) -> Result<(), String> {
    copy_to_clipboard(&text)
}

#[tauri::command]
fn check_permissions() -> PermissionStatus {
    permission_status()
}

#[tauri::command]
fn get_app_snapshot(app: tauri::AppHandle) -> AppSnapshot {
    AppSnapshot {
        settings: load_settings(&app),
        permissions: permission_status(),
    }
}

#[tauri::command]
fn complete_onboarding(
    app: tauri::AppHandle,
    launch_at_login: bool,
) -> Result<AppSnapshot, String> {
    let mut settings = load_settings(&app);
    settings.onboarding_completed = true;
    settings.launch_at_login = launch_at_login;
    save_settings(&app, &settings)?;
    set_launch_agent(&app, launch_at_login)?;
    update_tray_launch_item(&app, launch_at_login);
    close_panel(app.clone());
    Ok(AppSnapshot {
        settings,
        permissions: permission_status(),
    })
}

#[tauri::command]
fn set_launch_at_login(app: tauri::AppHandle, enabled: bool) -> Result<AppSnapshot, String> {
    let mut settings = load_settings(&app);
    settings.launch_at_login = enabled;
    save_settings(&app, &settings)?;
    set_launch_agent(&app, enabled)?;
    update_tray_launch_item(&app, enabled);
    Ok(AppSnapshot {
        settings,
        permissions: permission_status(),
    })
}

#[tauri::command]
fn set_transcript_logging(app: tauri::AppHandle, enabled: bool) -> Result<AppSnapshot, String> {
    let mut settings = load_settings(&app);
    settings.transcript_logging = enabled;
    save_settings(&app, &settings)?;
    Ok(AppSnapshot {
        settings,
        permissions: permission_status(),
    })
}

#[tauri::command]
fn set_live_preview(app: tauri::AppHandle, enabled: bool) -> Result<AppSnapshot, String> {
    let mut settings = load_settings(&app);
    settings.live_preview_enabled = enabled;
    save_settings(&app, &settings)?;
    let _ = app.emit("localflow://settings", settings.clone());
    Ok(AppSnapshot {
        settings,
        permissions: permission_status(),
    })
}

#[tauri::command]
fn set_dictation_hotkey(app: tauri::AppHandle, hotkey: String) -> Result<AppSnapshot, String> {
    let hotkey = shortcuts::parse_fallback(&hotkey)?;
    shortcuts::update_fallback(&app, hotkey)?;
    let mut settings = load_settings(&app);
    settings.dictation_hotkey = shortcuts::fallback_value(hotkey);
    save_settings(&app, &settings)?;
    let _ = app.emit("localflow://settings", settings.clone());
    emit_idle_status(&app);
    Ok(AppSnapshot {
        settings,
        permissions: permission_status(),
    })
}

#[tauri::command]
fn set_fn_hold_to_talk(app: tauri::AppHandle, enabled: bool) -> Result<AppSnapshot, String> {
    shortcuts::set_fn_enabled(&app, enabled)?;
    let mut settings = load_settings(&app);
    settings.fn_hold_to_talk = enabled;
    save_settings(&app, &settings)?;
    let _ = app.emit("localflow://settings", settings.clone());
    emit_idle_status(&app);
    Ok(AppSnapshot {
        settings,
        permissions: permission_status(),
    })
}

#[tauri::command]
fn set_log_retention_days(app: tauri::AppHandle, days: u32) -> Result<AppSnapshot, String> {
    let mut settings = load_settings(&app);
    settings.log_retention_days = days.clamp(1, 3650);
    save_settings(&app, &settings)?;
    Ok(AppSnapshot {
        settings,
        permissions: permission_status(),
    })
}

#[tauri::command]
fn set_dictation_hotwords(app: tauri::AppHandle, hotwords: String) -> Result<AppSnapshot, String> {
    let mut settings = load_settings(&app);
    settings.dictation_hotwords = normalize_hotwords(&hotwords);
    save_settings(&app, &settings)?;
    Ok(AppSnapshot {
        settings,
        permissions: permission_status(),
    })
}

#[tauri::command]
fn set_adaptive_learning(app: tauri::AppHandle, enabled: bool) -> Result<AppSnapshot, String> {
    let mut settings = load_settings(&app);
    settings.adaptive_learning_enabled = enabled;
    save_settings(&app, &settings)?;
    if !enabled {
        if let Some(flow) = app.try_state::<Arc<LocalFlow>>() {
            flow.correction_generation.fetch_add(1, Ordering::SeqCst);
        }
    }
    Ok(AppSnapshot {
        settings,
        permissions: permission_status(),
    })
}

#[tauri::command]
fn read_adaptive_vocabulary() -> adaptive::AdaptiveVocabularySnapshot {
    adaptive::read_snapshot(&adaptive_vocabulary_path())
}

#[tauri::command]
fn remove_learned_term(term: String) -> Result<adaptive::AdaptiveVocabularySnapshot, String> {
    adaptive::remove_learned_term(&adaptive_vocabulary_path(), &term)
}

#[tauri::command]
fn read_transcript_history(limit: usize) -> Vec<TranscriptHistoryEntry> {
    transcript_history(limit.clamp(1, 100))
}

#[tauri::command]
async fn list_notes(
    store: tauri::State<'_, Arc<notes::NotesStore>>,
    query: Option<String>,
    limit: Option<usize>,
) -> Result<Vec<notes::NoteSummary>, String> {
    let store = store.inner().clone();
    let query = query.unwrap_or_default();
    let limit = limit.unwrap_or(100).clamp(1, 200);
    tauri::async_runtime::spawn_blocking(move || {
        store.list(&query, limit).map_err(|err| err.to_string())
    })
    .await
    .map_err(|err| format!("Notes task failed: {err}"))?
}

#[tauri::command]
async fn read_note(
    store: tauri::State<'_, Arc<notes::NotesStore>>,
    id: String,
) -> Result<notes::Note, String> {
    let store = store.inner().clone();
    tauri::async_runtime::spawn_blocking(move || store.read(&id).map_err(|err| err.to_string()))
        .await
        .map_err(|err| format!("Notes task failed: {err}"))?
}

#[tauri::command]
async fn create_note(
    store: tauri::State<'_, Arc<notes::NotesStore>>,
    title: Option<String>,
    body: Option<String>,
) -> Result<notes::Note, String> {
    let store = store.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        store
            .create(title.unwrap_or_default(), body.unwrap_or_default())
            .map_err(|err| err.to_string())
    })
    .await
    .map_err(|err| format!("Notes task failed: {err}"))?
}

#[tauri::command]
async fn save_note(
    store: tauri::State<'_, Arc<notes::NotesStore>>,
    id: String,
    title: String,
    body: String,
    base_revision: u64,
) -> Result<notes::Note, String> {
    let store = store.inner().clone();
    tauri::async_runtime::spawn_blocking(move || {
        store
            .save(&id, title, body, base_revision)
            .map_err(|err| err.to_string())
    })
    .await
    .map_err(|err| format!("Notes task failed: {err}"))?
}

#[tauri::command]
async fn delete_note(
    store: tauri::State<'_, Arc<notes::NotesStore>>,
    id: String,
) -> Result<(), String> {
    let store = store.inner().clone();
    tauri::async_runtime::spawn_blocking(move || store.delete(&id).map_err(|err| err.to_string()))
        .await
        .map_err(|err| format!("Notes task failed: {err}"))?
}

#[tauri::command]
fn set_test_field_active(flow: tauri::State<'_, Arc<LocalFlow>>, active: bool) {
    let mut target = flow
        .dictation_target
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if active {
        *target = DictationTarget::TestField;
    } else if *target == DictationTarget::TestField {
        *target = DictationTarget::External;
    }
}

#[tauri::command]
fn set_note_field_active(flow: tauri::State<'_, Arc<LocalFlow>>, note_id: String, active: bool) {
    let mut target = flow
        .dictation_target
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if active {
        *target = DictationTarget::NoteEditor(note_id);
    } else if matches!(&*target, DictationTarget::NoteEditor(active_id) if active_id == &note_id) {
        *target = DictationTarget::External;
    }
}

#[tauri::command]
fn open_onboarding(app: tauri::AppHandle) {
    show_panel(&app, "onboarding");
}

#[tauri::command]
fn open_diagnostics(app: tauri::AppHandle) {
    show_panel(&app, "diagnostics");
}

#[tauri::command]
fn open_general_settings(app: tauri::AppHandle) {
    show_panel(&app, "diagnostics");
    let _ = app.emit_to("settings", "localflow://open-settings-page", "dictation");
}

#[tauri::command]
fn open_new_note(app: tauri::AppHandle) {
    show_new_note(&app);
}

#[tauri::command]
fn read_diagnostics(app: tauri::AppHandle) -> DiagnosticsPayload {
    let worker_path = resolve_worker_path(&app);
    let model_path = resolve_model_path(&app);
    let python_path = resolve_python_path();
    let log_path = app_log_path();
    let transcript_log_path = transcript_log_path();

    DiagnosticsPayload {
        settings: load_settings(&app),
        permissions: permission_status(),
        worker_exists: worker_path.exists(),
        worker_path: worker_path.display().to_string(),
        model_exists: model_path.exists(),
        model_path: model_path.display().to_string(),
        python_path: python_path.display().to_string(),
        log_path: log_path.display().to_string(),
        transcript_log_path: transcript_log_path.display().to_string(),
        logs: tail_file(&log_path, 180),
        transcript_logs: tail_file(&transcript_log_path, 120),
        fn_listener_available: shortcuts::fn_listener_available(&app),
    }
}

fn permission_status() -> PermissionStatus {
    PermissionStatus {
        microphone: "unknown".to_string(),
        accessibility: accessibility_trusted(),
        input_monitoring: "not_required".to_string(),
    }
}

#[tauri::command]
fn open_permission_settings() -> Result<(), String> {
    open_accessibility_settings()
}

#[tauri::command]
fn open_keyboard_settings() -> Result<(), String> {
    #[cfg(target_os = "macos")]
    {
        Command::new("open")
            .arg("x-apple.systempreferences:com.apple.Keyboard-Settings.extension")
            .spawn()
            .map_err(|err| format!("Could not open Keyboard Settings: {err}"))?;
    }
    Ok(())
}

fn open_accessibility_settings() -> Result<(), String> {
    #[cfg(target_os = "macos")]
    {
        Command::new("open")
            .arg("x-apple.systempreferences:com.apple.preference.security?Privacy_Accessibility")
            .spawn()
            .map_err(|err| format!("Could not open System Settings: {err}"))?;
    }
    Ok(())
}

fn app_support_dir() -> PathBuf {
    if let Ok(home) = std::env::var("HOME") {
        PathBuf::from(home)
            .join("Library")
            .join("Application Support")
            .join("LocalFlow")
    } else {
        std::env::temp_dir().join("LocalFlow")
    }
}

fn logs_dir() -> PathBuf {
    app_support_dir().join("logs")
}

fn app_log_path() -> PathBuf {
    logs_dir().join("localflow.log")
}

fn transcript_log_path() -> PathBuf {
    logs_dir().join("transcripts.log")
}

fn adaptive_vocabulary_path() -> PathBuf {
    app_support_dir().join("learned-vocabulary.json")
}

fn settings_path() -> PathBuf {
    app_support_dir().join("settings.json")
}

fn load_settings(_app: &tauri::AppHandle) -> AppSettings {
    let path = settings_path();
    fs::read_to_string(path)
        .ok()
        .and_then(|raw| serde_json::from_str::<AppSettings>(&raw).ok())
        .unwrap_or_default()
}

fn normalize_hotwords(value: &str) -> String {
    merge_hotword_sources(value, "", MAX_HOTWORDS_CHARS)
}

fn recording_hotwords(app: &tauri::AppHandle) -> String {
    let settings = load_settings(app);
    if !settings.adaptive_learning_enabled {
        return normalize_hotwords(&settings.dictation_hotwords);
    }
    let learned = adaptive::learned_hotwords(&adaptive_vocabulary_path(), MAX_HOTWORDS_CHARS);
    merge_hotword_sources(&settings.dictation_hotwords, &learned, MAX_HOTWORDS_CHARS)
}

fn merge_hotword_sources(primary: &str, secondary: &str, max_chars: usize) -> String {
    let mut output = String::new();
    let mut seen = std::collections::HashSet::new();
    for source in [primary, secondary] {
        for raw_term in source.split([',', ';']) {
            let term = raw_term.split_whitespace().collect::<Vec<_>>().join(" ");
            if term.is_empty() || !seen.insert(term.to_lowercase()) {
                continue;
            }
            let separator = if output.is_empty() { "" } else { ", " };
            if output.chars().count() + separator.len() + term.chars().count() > max_chars {
                continue;
            }
            output.push_str(separator);
            output.push_str(&term);
        }
    }
    output
}

fn save_settings(_app: &tauri::AppHandle, settings: &AppSettings) -> Result<(), String> {
    let path = settings_path();
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|err| format!("Could not create settings dir: {err}"))?;
    }
    let raw = serde_json::to_string_pretty(settings)
        .map_err(|err| format!("Could not serialize settings: {err}"))?;
    fs::write(path, raw).map_err(|err| format!("Could not save settings: {err}"))
}

fn launch_agent_path() -> PathBuf {
    if let Ok(home) = std::env::var("HOME") {
        PathBuf::from(home)
            .join("Library")
            .join("LaunchAgents")
            .join("dev.localflow.desktop.plist")
    } else {
        std::env::temp_dir().join("dev.localflow.desktop.plist")
    }
}

fn set_launch_agent(_app: &tauri::AppHandle, enabled: bool) -> Result<(), String> {
    let path = launch_agent_path();
    if enabled {
        let executable = std::env::current_exe()
            .map_err(|err| format!("Could not resolve LocalFlow executable: {err}"))?;
        let executable = escape_xml(&executable.display().to_string());
        let plist = format!(
            r#"<?xml version="1.0" encoding="UTF-8"?>
<!DOCTYPE plist PUBLIC "-//Apple//DTD PLIST 1.0//EN" "http://www.apple.com/DTDs/PropertyList-1.0.dtd">
<plist version="1.0">
<dict>
  <key>Label</key>
  <string>dev.localflow.desktop</string>
  <key>ProgramArguments</key>
  <array>
    <string>{executable}</string>
  </array>
  <key>RunAtLoad</key>
  <true/>
</dict>
</plist>
"#
        );
        if let Some(parent) = path.parent() {
            fs::create_dir_all(parent)
                .map_err(|err| format!("Could not create LaunchAgents dir: {err}"))?;
        }
        fs::write(path, plist).map_err(|err| format!("Could not write LaunchAgent: {err}"))?;
    } else if path.exists() {
        fs::remove_file(path).map_err(|err| format!("Could not remove LaunchAgent: {err}"))?;
    }
    Ok(())
}

fn escape_xml(value: &str) -> String {
    value
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&quot;")
        .replace('\'', "&apos;")
}

fn update_tray_launch_item(app: &tauri::AppHandle, enabled: bool) {
    if let Some(tray) = app.try_state::<TrayState>() {
        let _ = tray.launch_at_login_item.set_checked(enabled);
    }
}

fn tail_file(path: &Path, max_lines: usize) -> String {
    fs::read_to_string(path)
        .map(|raw| {
            let mut lines = raw.lines().rev().take(max_lines).collect::<Vec<_>>();
            lines.reverse();
            lines.join("\n")
        })
        .unwrap_or_default()
}

fn transcript_history(limit: usize) -> Vec<TranscriptHistoryEntry> {
    fs::read_to_string(transcript_log_path())
        .map(|raw| parse_transcript_history(&raw, limit))
        .unwrap_or_default()
}

fn parse_transcript_history(raw: &str, limit: usize) -> Vec<TranscriptHistoryEntry> {
    raw.lines()
        .rev()
        .filter_map(parse_transcript_history_line)
        .filter(|entry| !entry.text.is_empty())
        .take(limit)
        .collect()
}

fn parse_transcript_history_line(line: &str) -> Option<TranscriptHistoryEntry> {
    if let Ok(mut entry) = serde_json::from_str::<TranscriptHistoryEntry>(line) {
        entry.text = entry.text.trim().to_string();
        entry.raw_text = entry
            .raw_text
            .map(|raw| raw.trim().to_string())
            .filter(|raw| !raw.is_empty() && raw != &entry.text);
        return Some(entry);
    }

    let (timestamp, text) = line.split_once('\t')?;
    Some(TranscriptHistoryEntry {
        timestamp: timestamp.parse().ok()?,
        text: text.trim().to_string(),
        raw_text: None,
    })
}

fn maybe_log_transcript(app: &tauri::AppHandle, text: &str, raw_text: &str) {
    let settings = load_settings(app);
    if !settings.transcript_logging {
        return;
    }
    let path = transcript_log_path();
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or_default();
    let day = timestamp / (24 * 60 * 60);
    let previous_day = LAST_HISTORY_PRUNE_DAY.load(Ordering::Relaxed);
    if previous_day != day
        && LAST_HISTORY_PRUNE_DAY
            .compare_exchange(previous_day, day, Ordering::Relaxed, Ordering::Relaxed)
            .is_ok()
    {
        prune_transcript_log(&path, timestamp, settings.log_retention_days);
    }
    if let Ok(mut file) = fs::OpenOptions::new().create(true).append(true).open(path) {
        let entry = TranscriptHistoryEntry {
            timestamp,
            text: text.trim().replace('\n', " "),
            raw_text: {
                let raw = raw_text.trim().replace('\n', " ");
                (raw != text.trim()).then_some(raw)
            },
        };
        if serde_json::to_writer(&mut file, &entry).is_ok() && writeln!(file).is_ok() {
            let _ = app.emit_to("settings", "localflow://history-appended", entry);
        }
    }
}

fn prune_transcript_log(path: &Path, now: u64, retention_days: u32) {
    let Ok(raw) = fs::read_to_string(path) else {
        return;
    };
    let cutoff = now.saturating_sub(retention_days as u64 * 24 * 60 * 60);
    let kept = raw
        .lines()
        .filter(|line| {
            parse_transcript_history_line(line)
                .map(|entry| entry.timestamp >= cutoff)
                .unwrap_or(true)
        })
        .collect::<Vec<_>>()
        .join("\n");
    let _ = fs::write(
        path,
        if kept.is_empty() {
            kept
        } else {
            format!("{kept}\n")
        },
    );
}

#[cfg(target_os = "macos")]
fn accessibility_trusted() -> bool {
    #[link(name = "ApplicationServices", kind = "framework")]
    extern "C" {
        fn AXIsProcessTrusted() -> bool;
    }
    unsafe { AXIsProcessTrusted() }
}

#[cfg(not(target_os = "macos"))]
fn accessibility_trusted() -> bool {
    false
}

fn copy_to_clipboard(text: &str) -> Result<(), String> {
    debug_log(&format!("copy_to_clipboard chars={}", text.chars().count()));
    let mut clipboard =
        arboard::Clipboard::new().map_err(|err| format!("Could not access clipboard: {err}"))?;
    let result = clipboard
        .set_text(text.to_string())
        .map_err(|err| format!("Could not copy transcript: {err}"));
    if let Err(err) = &result {
        debug_log(&format!("copy_to_clipboard failed {err}"));
    } else {
        debug_log("copy_to_clipboard ok");
    }
    result
}

fn read_clipboard_text() -> Option<String> {
    arboard::Clipboard::new()
        .ok()
        .and_then(|mut clipboard| clipboard.get_text().ok())
}

fn insert_text(text: &str) -> Result<(), String> {
    debug_log(&format!("insert_text chars={}", text.chars().count()));
    let previous_clipboard = read_clipboard_text();
    copy_to_clipboard(text)?;
    if !accessibility_trusted() {
        debug_log("accessibility missing; copied fallback only");
        return Err("Accessibility permission is required. Enable LocalFlow in System Settings, then try again. Transcript copied.".to_string());
    }

    #[cfg(target_os = "macos")]
    {
        use core_graphics::event::{CGEvent, CGEventFlags};
        use core_graphics::event_source::{CGEventSource, CGEventSourceStateID};

        let source = CGEventSource::new(CGEventSourceStateID::HIDSystemState)
            .map_err(|_| "Could not create macOS input event source.".to_string())?;
        let key_down = CGEvent::new_keyboard_event(source.clone(), 9, true)
            .map_err(|_| "Could not create paste key event.".to_string())?;
        key_down.set_flags(CGEventFlags::CGEventFlagCommand);
        let key_up = CGEvent::new_keyboard_event(source, 9, false)
            .map_err(|_| "Could not create paste key event.".to_string())?;
        key_up.set_flags(CGEventFlags::CGEventFlagCommand);
        key_down.post(core_graphics::event::CGEventTapLocation::HID);
        key_up.post(core_graphics::event::CGEventTapLocation::HID);
        if let Some(previous) = previous_clipboard {
            thread::spawn(move || {
                thread::sleep(Duration::from_millis(650));
                let _ = copy_to_clipboard(&previous);
                debug_log("clipboard restored after paste");
            });
        }
        Ok(())
    }

    #[cfg(not(target_os = "macos"))]
    {
        Err("Text insertion is currently implemented for macOS only.".to_string())
    }
}

fn setup_tray(app: &mut tauri::App) -> Result<(), String> {
    let status = MenuItem::with_id(app, "status", "LocalFlow ready", false, None::<&str>)
        .map_err(|err| format!("Could not create tray status item: {err}"))?;
    let onboarding = MenuItem::with_id(app, "onboarding", "Open Onboarding", true, None::<&str>)
        .map_err(|err| format!("Could not create onboarding menu item: {err}"))?;
    let show_bubble_item =
        MenuItem::with_id(app, "show_bubble", "Show LocalFlow", true, None::<&str>)
            .map_err(|err| format!("Could not create show-bubble menu item: {err}"))?;
    let new_note = MenuItem::with_id(app, "new_note", "New Note…", true, None::<&str>)
        .map_err(|err| format!("Could not create new-note menu item: {err}"))?;
    let diagnostics = MenuItem::with_id(app, "diagnostics", "Open Settings", true, None::<&str>)
        .map_err(|err| format!("Could not create diagnostics menu item: {err}"))?;
    let permissions = MenuItem::with_id(
        app,
        "permissions",
        "Open Accessibility Settings",
        true,
        None::<&str>,
    )
    .map_err(|err| format!("Could not create permissions menu item: {err}"))?;
    let launch = CheckMenuItem::with_id(
        app,
        "launch_at_login",
        "Launch at Login",
        true,
        load_settings(app.handle()).launch_at_login,
        None::<&str>,
    )
    .map_err(|err| format!("Could not create launch-at-login menu item: {err}"))?;
    let quit = MenuItem::with_id(app, "quit", "Quit LocalFlow", true, None::<&str>)
        .map_err(|err| format!("Could not create quit menu item: {err}"))?;
    let sep1 = PredefinedMenuItem::separator(app)
        .map_err(|err| format!("Could not create tray separator: {err}"))?;
    let sep2 = PredefinedMenuItem::separator(app)
        .map_err(|err| format!("Could not create tray separator: {err}"))?;

    let menu = Menu::with_items(
        app,
        &[
            &status,
            &sep1,
            &show_bubble_item,
            &new_note,
            &onboarding,
            &diagnostics,
            &permissions,
            &launch,
            &sep2,
            &quit,
        ],
    )
    .map_err(|err| format!("Could not create tray menu: {err}"))?;

    let mut builder = TrayIconBuilder::with_id("localflow")
        .tooltip("LocalFlow")
        .menu(&menu)
        .show_menu_on_left_click(true)
        .on_menu_event(|app, event| match event.id().0.as_str() {
            "show_bubble" => show_bubble(app),
            "new_note" => show_new_note(app),
            "onboarding" => show_panel(app, "onboarding"),
            "diagnostics" => show_panel(app, "diagnostics"),
            "permissions" => {
                let _ = open_accessibility_settings();
            }
            "launch_at_login" => {
                let mut settings = load_settings(app);
                let next = !settings.launch_at_login;
                settings.launch_at_login = next;
                if save_settings(app, &settings).is_ok() && set_launch_agent(app, next).is_ok() {
                    update_tray_launch_item(app, next);
                    let _ = app.emit_to("settings", "localflow://settings", settings);
                }
            }
            "quit" => app.exit(0),
            _ => {}
        });

    let tray_icon = tauri::image::Image::from_bytes(include_bytes!("../icons/tray-icon.png"))
        .map_err(|err| format!("Could not decode tray icon: {err}"))?;
    builder = builder.icon(tray_icon).icon_as_template(true);

    let tray = builder
        .build(app)
        .map_err(|err| format!("Could not create tray icon: {err}"))?;
    app.manage(TrayState {
        _tray: tray,
        launch_at_login_item: launch,
    });
    Ok(())
}

pub fn run() {
    debug_log("app run");
    tauri::Builder::default()
        .on_window_event(|window, event| {
            if window.label() == "settings"
                && matches!(
                    event,
                    tauri::WindowEvent::Focused(false) | tauri::WindowEvent::Destroyed
                )
            {
                // DOM blur does not reliably fire when macOS moves focus to another app. Never
                // let a stale Notes/test-field target suppress the external dictation HUD.
                clear_dictation_target(window.app_handle());
            }
        })
        .setup(|app| {
            #[cfg(target_os = "macos")]
            app.set_activation_policy(tauri::ActivationPolicy::Accessory);

            let app_handle = app.handle().clone();
            let notes_store = Arc::new(
                notes::NotesStore::load(app_support_dir().join("notes"))
                    .map_err(|err| setup_error(err.to_string()))?,
            );
            app.manage(notes_store);
            let flow = Arc::new(LocalFlow::new(&app_handle).map_err(setup_error)?);
            setup_tray(app).map_err(setup_error)?;
            let mut settings = load_settings(&app_handle);
            let requested_hotkey = fallback_hotkey(&settings);
            let registered_hotkey = shortcuts::setup(
                app,
                flow.clone(),
                requested_hotkey,
                settings.fn_hold_to_talk,
            )
            .map_err(setup_error)?;
            let registered_value = shortcuts::fallback_value(registered_hotkey);
            if settings.dictation_hotkey != registered_value {
                settings.dictation_hotkey = registered_value;
                save_settings(&app_handle, &settings).map_err(setup_error)?;
            }
            app.manage(flow);
            install_overlay_hover_tracking(&app_handle);
            show_bubble(&app_handle);
            if !load_settings(&app_handle).onboarding_completed {
                show_panel(&app_handle, "onboarding");
            }
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            check_permissions,
            begin_overlay_dictation,
            close_panel,
            collapse_bubble,
            complete_onboarding,
            copy_text,
            create_note,
            delete_note,
            end_overlay_dictation,
            expand_bubble,
            get_app_snapshot,
            list_notes,
            open_diagnostics,
            open_general_settings,
            open_keyboard_settings,
            open_new_note,
            open_onboarding,
            open_permission_settings,
            read_adaptive_vocabulary,
            read_diagnostics,
            read_note,
            read_transcript_history,
            remove_learned_term,
            set_adaptive_learning,
            set_dictation_hotkey,
            set_dictation_hotwords,
            set_fn_hold_to_talk,
            set_launch_at_login,
            set_live_preview,
            set_log_retention_days,
            set_note_field_active,
            save_note,
            set_test_field_active,
            set_transcript_logging,
        ])
        .run(tauri::generate_context!())
        .expect("error while running LocalFlow");
}

fn setup_error(message: String) -> Box<dyn std::error::Error> {
    debug_log(&format!("setup error {message}"));
    Box::new(std::io::Error::new(std::io::ErrorKind::Other, message))
}

fn debug_log(message: &str) {
    use std::fs::OpenOptions;
    use std::io::Write as _;

    let timestamp = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis())
        .unwrap_or_default();
    for path in [app_log_path(), PathBuf::from("/tmp/localflow-debug.log")] {
        if let Some(parent) = path.parent() {
            let _ = fs::create_dir_all(parent);
        }
        if let Ok(mut file) = OpenOptions::new().create(true).append(true).open(path) {
            let _ = writeln!(file, "{timestamp} {message}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{
        merge_hotword_sources, normalize_hotwords, note_context_prompt, parse_transcript_history,
        recent_sample_window, shortcuts, AppSettings, DictationTarget, WorkerResponseState,
        MAX_CONTEXT_CHARS, MAX_HOTWORDS_CHARS,
    };

    #[test]
    fn worker_response_freshness_rejects_stale_missing_and_duplicate_results() {
        let mut state = WorkerResponseState::default();
        assert!(!state.accepts_partial(Some(7), Some(1)));
        assert_eq!(state.take_final(Some(7)), None);

        state.begin_recording(7, DictationTarget::External);
        state.note_partial_sent(7, 1);
        assert!(state.accepts_partial(Some(7), Some(1)));
        assert!(!state.accepts_partial(None, Some(1)));
        assert!(!state.accepts_partial(Some(7), None));

        state.note_partial_sent(7, 2);
        assert!(!state.accepts_partial(Some(7), Some(1)));
        assert!(state.accepts_partial(Some(7), Some(2)));
        assert!(!state.accepts_partial(Some(6), Some(2)));

        state.mark_partials_stale(7);
        assert!(!state.accepts_partial(Some(7), Some(2)));
        assert!(!state.accepts_error(Some(7), Some(2)));
        assert!(state.accepts_error(None, None));

        assert_eq!(state.take_final(None), None);
        assert_eq!(state.take_final(Some(6)), None);
        assert_eq!(state.take_final(Some(7)), Some(DictationTarget::External));
        assert_eq!(state.take_final(Some(7)), None);

        state.begin_recording(8, DictationTarget::TestField);
        assert_eq!(state.take_final(Some(7)), None);
        assert!(state.accepts_error(Some(8), None));
        assert!(!state.accepts_error(Some(7), None));
        assert_eq!(state.take_final(Some(8)), Some(DictationTarget::TestField));
    }

    #[test]
    fn worker_response_state_keeps_rapid_consecutive_finals_routable() {
        let mut state = WorkerResponseState::default();
        state.begin_recording(12, DictationTarget::External);
        state.mark_partials_stale(12);
        state.begin_recording(13, DictationTarget::NoteEditor("note-13".to_string()));

        assert_eq!(state.take_final(Some(12)), Some(DictationTarget::External));
        assert_eq!(
            state.take_final(Some(13)),
            Some(DictationTarget::NoteEditor("note-13".to_string()))
        );
    }

    #[test]
    fn recent_sample_window_keeps_only_requested_tail() {
        let samples: Vec<f32> = (0..10).map(|sample| sample as f32).collect();

        assert_eq!(
            recent_sample_window(&samples, 2, 3),
            &[4.0, 5.0, 6.0, 7.0, 8.0, 9.0]
        );
        assert_eq!(recent_sample_window(&samples, 2, 10), samples.as_slice());
        assert!(recent_sample_window(&samples, 2, 0).is_empty());
    }

    #[test]
    fn note_context_keeps_the_subject_and_recent_body_tail() {
        let body = format!("discard this early section {} ending", "x".repeat(400));
        let prompt = note_context_prompt("Project Atlas", &body);

        assert!(prompt.starts_with("Project Atlas. "));
        assert!(prompt.ends_with("ending"));
        assert!(prompt.chars().count() <= MAX_CONTEXT_CHARS);
    }

    #[test]
    fn hotwords_are_normalized_and_bounded() {
        assert_eq!(
            normalize_hotwords("  LocalFlow,\n UI/UX,   GitHub  "),
            "LocalFlow, UI/UX, GitHub"
        );
        assert_eq!(
            merge_hotword_sources("LocalFlow, UI/UX", "ui/ux, GitHub", 30),
            "LocalFlow, UI/UX, GitHub"
        );
        assert!(
            normalize_hotwords(&"x".repeat(MAX_HOTWORDS_CHARS + 40))
                .chars()
                .count()
                <= MAX_HOTWORDS_CHARS
        );
    }

    #[test]
    fn older_settings_gain_an_empty_vocabulary_without_resetting() {
        let settings: AppSettings = serde_json::from_str(
            r#"{
                "onboarding_completed": true,
                "launch_at_login": true,
                "transcript_logging": false,
                "log_retention_days": 14
            }"#,
        )
        .expect("legacy settings should deserialize");

        assert!(settings.onboarding_completed);
        assert!(settings.launch_at_login);
        assert_eq!(settings.log_retention_days, 14);
        assert!(settings.dictation_hotwords.is_empty());
        assert!(settings.adaptive_learning_enabled);
        assert!(!settings.live_preview_enabled);
        assert_eq!(settings.dictation_hotkey, shortcuts::DEFAULT_FALLBACK);
        assert!(!settings.fn_hold_to_talk);
    }

    #[test]
    fn transcript_history_is_structured_newest_first() {
        let entries = parse_transcript_history(
            "100\tFirst dictation\ninvalid\n200\tSecond dictation\n300\t\n",
            2,
        );
        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].timestamp, 200);
        assert_eq!(entries[0].text, "Second dictation");
        assert_eq!(entries[0].raw_text, None);
        assert_eq!(entries[1].timestamp, 100);
    }

    #[test]
    fn transcript_history_reads_structured_raw_text_and_legacy_rows() {
        let entries = parse_transcript_history(
            concat!(
                "100\tLegacy dictation\n",
                "{\"timestamp\":200,\"text\":\"I am ready.\",\"raw_text\":\"i am ready.\"}\n"
            ),
            10,
        );

        assert_eq!(entries.len(), 2);
        assert_eq!(entries[0].timestamp, 200);
        assert_eq!(entries[0].raw_text.as_deref(), Some("i am ready."));
        assert_eq!(entries[1].text, "Legacy dictation");
        assert_eq!(entries[1].raw_text, None);
    }
}
