use std::{
    io::{BufRead, BufReader, Write},
    path::{Path, PathBuf},
    process::{Child, ChildStdin, Command, Stdio},
    sync::{
        atomic::{AtomicU64, Ordering},
        mpsc::{self, Receiver, RecvTimeoutError, Sender},
        Arc, Mutex,
    },
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use cpal::traits::{DeviceTrait, HostTrait, StreamTrait};
use global_hotkey::{
    hotkey::{Code, HotKey, Modifiers},
    GlobalHotKeyEvent, GlobalHotKeyManager, HotKeyState,
};
use serde::{Deserialize, Serialize};
use tauri::{Emitter, Manager, PhysicalPosition, Position};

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

#[derive(Debug, Serialize)]
struct PermissionStatus {
    microphone: String,
    accessibility: bool,
    input_monitoring: String,
}

#[derive(Debug, Deserialize)]
struct WorkerMessage {
    #[serde(rename = "type")]
    message_type: String,
    text: Option<String>,
    message: Option<String>,
}

struct RecordingSession {
    id: u64,
    sample_rate: u32,
    samples: Arc<Mutex<Vec<f32>>>,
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
}

enum AudioCommand {
    Start { app: tauri::AppHandle, id: u64 },
    Stop { app: tauri::AppHandle },
}

impl LocalFlow {
    fn new(app: &tauri::AppHandle) -> Result<Self, String> {
        debug_log("initializing LocalFlow");
        let worker = Worker::spawn(app)?;
        let (audio_tx, audio_rx) = mpsc::channel();
        spawn_audio_thread(worker.client(), audio_rx);

        Ok(Self {
            _worker: worker,
            audio_tx,
            current_recording_id: AtomicU64::new(1),
        })
    }

    fn start_recording(self: &Arc<Self>, app: tauri::AppHandle) -> Result<(), String> {
        let id = self.current_recording_id.fetch_add(1, Ordering::SeqCst);
        debug_log(&format!("start_recording id={id}"));
        self.audio_tx
            .send(AudioCommand::Start { app, id })
            .map_err(|_| "Audio recorder thread is unavailable.".to_string())
    }

    fn stop_recording(self: &Arc<Self>, app: tauri::AppHandle) -> Result<(), String> {
        debug_log("stop_recording requested");
        self.audio_tx
            .send(AudioCommand::Stop { app })
            .map_err(|_| "Audio recorder thread is unavailable.".to_string())
    }
}

impl Worker {
    fn spawn(app: &tauri::AppHandle) -> Result<Self, String> {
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
                debug_log(&format!("worker stdout {line}"));
                match serde_json::from_str::<WorkerMessage>(&line) {
                    Ok(message) => handle_worker_message(&app_for_stdout, message),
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
        path: &Path,
        delete_after: bool,
    ) -> Result<(), String> {
        let payload = serde_json::json!({
            "type": command,
            "recording_id": recording_id,
            "path": path,
            "delete_after": delete_after
        });
        debug_log(&format!(
            "worker send command={command} id={recording_id} path={} exists={}",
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

fn spawn_audio_thread(worker: WorkerClient, rx: Receiver<AudioCommand>) {
    thread::spawn(move || {
        let mut session: Option<RecordingSession> = None;
        let mut last_partial = Instant::now();
        let mut partial_seq = 0_u64;

        loop {
            match rx.recv_timeout(Duration::from_millis(120)) {
                Ok(AudioCommand::Start { app, id }) => {
                    debug_log(&format!("audio thread start id={id}"));
                    if session.is_some() {
                        debug_log("audio thread ignored start because a session is active");
                        continue;
                    }
                    match create_recording_session(id) {
                        Ok(new_session) => {
                            debug_log(&format!(
                                "recording session started id={} sample_rate={}",
                                new_session.id, new_session.sample_rate
                            ));
                            show_bubble(&app);
                            emit_status(&app, "recording", Some("Listening locally..."), None);
                            last_partial = Instant::now();
                            partial_seq = 0;
                            session = Some(new_session);
                        }
                        Err(err) => {
                            debug_log(&format!("recording start error {err}"));
                            show_bubble(&app);
                            emit_status(&app, "error", Some(&err), None);
                        }
                    }
                }
                Ok(AudioCommand::Stop { app }) => {
                    debug_log("audio thread stop");
                    if let Some(done) = session.take() {
                        finalize_recording(done, &worker, &app);
                    } else {
                        debug_log("audio thread stop ignored because no session is active");
                    }
                }
                Err(RecvTimeoutError::Timeout) => {
                    if let Some(active) = session.as_ref() {
                        if last_partial.elapsed() >= Duration::from_millis(1400) {
                            partial_seq += 1;
                            send_partial(active, &worker, partial_seq);
                            last_partial = Instant::now();
                        }
                    }
                }
                Err(RecvTimeoutError::Disconnected) => break,
            }
        }
    });
}

fn create_recording_session(id: u64) -> Result<RecordingSession, String> {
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
    let samples = Arc::new(Mutex::new(Vec::<f32>::new()));
    let samples_for_stream = samples.clone();
    let err_fn = |err| eprintln!("LocalFlow microphone stream error: {err}");

    let stream = match supported.sample_format() {
        cpal::SampleFormat::F32 => device.build_input_stream(
            &config,
            move |data: &[f32], _| collect_f32(data, channels, &samples_for_stream),
            err_fn,
            None,
        ),
        cpal::SampleFormat::I16 => device.build_input_stream(
            &config,
            move |data: &[i16], _| collect_i16(data, channels, &samples_for_stream),
            err_fn,
            None,
        ),
        cpal::SampleFormat::U16 => device.build_input_stream(
            &config,
            move |data: &[u16], _| collect_u16(data, channels, &samples_for_stream),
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
        sample_rate,
        samples,
        _stream: stream,
    })
}

fn send_partial(session: &RecordingSession, worker: &WorkerClient, seq: u64) {
    let samples = snapshot_samples(&session.samples);
    if samples.len() < session.sample_rate as usize {
        return;
    }
    debug_log(&format!(
        "partial seq={seq} samples={} seconds={:.2}",
        samples.len(),
        samples.len() as f32 / session.sample_rate as f32
    ));

    let path = temp_wav_path(session.id, &format!("partial-{seq}"));
    if write_wav(&path, session.sample_rate, &samples).is_ok() {
        let _ = worker.send("partial", session.id, &path, true);
    }
}

fn finalize_recording(session: RecordingSession, worker: &WorkerClient, app: &tauri::AppHandle) {
    let samples = snapshot_samples(&session.samples);
    debug_log(&format!(
        "finalize id={} samples={} seconds={:.2}",
        session.id,
        samples.len(),
        samples.len() as f32 / session.sample_rate as f32
    ));
    if samples.len() < (session.sample_rate as usize / 8) {
        show_bubble(app);
        emit_status(
            app,
            "error",
            Some("Recording was too short to transcribe."),
            None,
        );
        return;
    }

    let path = temp_wav_path(session.id, "final");
    if let Err(err) = write_wav(&path, session.sample_rate, &samples) {
        debug_log(&format!("final wav write failed {err}"));
        show_bubble(app);
        emit_status(
            app,
            "error",
            Some(&format!("Could not write recording: {err}")),
            None,
        );
        return;
    }

    show_bubble(app);
    debug_log(&format!("final wav written {}", path.display()));
    emit_status(app, "transcribing", Some("Finishing locally..."), None);
    if let Err(err) = worker.send("final", session.id, &path, true) {
        debug_log(&format!("worker final send failed {err}"));
        emit_status(app, "error", Some(&err), None);
    }
}

fn handle_worker_message(app: &tauri::AppHandle, message: WorkerMessage) {
    debug_log(&format!("handle worker message type={}", message.message_type));
    match message.message_type.as_str() {
        "ready" => emit_status(app, "idle", Some("Hold Option + Space"), None),
        "partial" => {
            if let Some(text) = message.text.filter(|text| !text.trim().is_empty()) {
                let _ = app.emit("localflow://partial", TranscriptPayload { text });
            }
        }
        "final" => {
            let text = message.text.unwrap_or_default();
            debug_log(&format!("final text chars={}", text.chars().count()));
            if text.trim().is_empty() {
                emit_status(app, "error", Some("No speech detected."), None);
                return;
            }

            let _ = app.emit(
                "localflow://final",
                TranscriptPayload { text: text.clone() },
            );
            emit_status(app, "inserting", Some("Pasting transcript..."), Some(&text));
            match insert_text(&text) {
                Ok(()) => {
                    debug_log("insert_text ok");
                    emit_status(app, "inserted", Some("Inserted."), Some(&text))
                }
                Err(err) => {
                    debug_log(&format!("insert_text failed {err}"));
                    let _ = copy_to_clipboard(&text);
                    if err.contains("Accessibility") {
                        show_bubble(app);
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
        "error" => emit_status(
            app,
            "error",
            Some(
                message
                    .message
                    .as_deref()
                    .unwrap_or("Transcription failed."),
            ),
            None,
        ),
        _ => {}
    }
}

fn collect_f32(input: &[f32], channels: usize, samples: &Arc<Mutex<Vec<f32>>>) {
    if let Ok(mut out) = samples.lock() {
        for frame in input.chunks(channels) {
            let sum: f32 = frame.iter().copied().sum();
            out.push((sum / channels as f32).clamp(-1.0, 1.0));
        }
    }
}

fn collect_i16(input: &[i16], channels: usize, samples: &Arc<Mutex<Vec<f32>>>) {
    if let Ok(mut out) = samples.lock() {
        for frame in input.chunks(channels) {
            let sum: f32 = frame
                .iter()
                .map(|sample| *sample as f32 / i16::MAX as f32)
                .sum();
            out.push((sum / channels as f32).clamp(-1.0, 1.0));
        }
    }
}

fn collect_u16(input: &[u16], channels: usize, samples: &Arc<Mutex<Vec<f32>>>) {
    if let Ok(mut out) = samples.lock() {
        for frame in input.chunks(channels) {
            let sum: f32 = frame
                .iter()
                .map(|sample| (*sample as f32 / u16::MAX as f32) * 2.0 - 1.0)
                .sum();
            out.push((sum / channels as f32).clamp(-1.0, 1.0));
        }
    }
}

fn snapshot_samples(samples: &Arc<Mutex<Vec<f32>>>) -> Vec<f32> {
    samples
        .lock()
        .map(|samples| samples.clone())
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

fn hotkey_label(hotkey: HotKey) -> String {
    let mut parts = Vec::new();
    if hotkey.mods.contains(Modifiers::CONTROL) {
        parts.push("Control".to_string());
    }
    if hotkey.mods.contains(Modifiers::ALT) {
        parts.push("Option".to_string());
    }
    if hotkey.mods.contains(Modifiers::SHIFT) {
        parts.push("Shift".to_string());
    }
    if hotkey.mods.contains(Modifiers::SUPER) {
        parts.push("Command".to_string());
    }
    parts.push(
        format!("{:?}", hotkey.key)
            .trim_start_matches("Key")
            .to_string(),
    );
    parts.join(" + ")
}

fn emit_status(
    app: &tauri::AppHandle,
    state: &str,
    message: Option<&str>,
    transcript: Option<&str>,
) {
    let _ = app.emit(
        "localflow://status",
        StatusPayload {
            state: state.to_string(),
            message: message.map(ToString::to_string),
            transcript: transcript.map(ToString::to_string),
        },
    );
}

fn show_bubble(app: &tauri::AppHandle) {
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.unminimize();
        let _ = window.show();
        let _ = window.set_always_on_top(true);
        if let Ok(Some(monitor)) = window.current_monitor() {
            let size = monitor.size();
            let pos = monitor.position();
            let x = pos.x + ((size.width as i32 - 520) / 2).max(12);
            let y = pos.y + 80;
            let _ = window.set_position(Position::Physical(PhysicalPosition { x, y }));
        }
    }
}

#[tauri::command]
fn hide_bubble(app: tauri::AppHandle) {
    if let Some(window) = app.get_webview_window("main") {
        let _ = window.hide();
    }
}

#[tauri::command]
fn copy_text(text: String) -> Result<(), String> {
    copy_to_clipboard(&text)
}

#[tauri::command]
fn check_permissions() -> PermissionStatus {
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

fn insert_text(text: &str) -> Result<(), String> {
    debug_log(&format!("insert_text chars={}", text.chars().count()));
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
        Ok(())
    }

    #[cfg(not(target_os = "macos"))]
    {
        Err("Text insertion is currently implemented for macOS only.".to_string())
    }
}

fn register_hotkey(app: &mut tauri::App, flow: Arc<LocalFlow>) -> Result<(), String> {
    let manager = GlobalHotKeyManager::new()
        .map_err(|err| format!("Could not initialize global hotkey manager: {err}"))?;
    let hotkey = HotKey::new(Some(Modifiers::ALT), Code::Space);
    manager
        .register(hotkey)
        .map_err(|err| format!("Could not register {}: {err}", hotkey_label(hotkey)))?;
    debug_log(&format!("registered hotkey {}", hotkey_label(hotkey)));

    let app_handle = app.handle().clone();
    thread::spawn(move || {
        let receiver = GlobalHotKeyEvent::receiver();
        while let Ok(event) = receiver.recv() {
            match event.state {
                HotKeyState::Pressed => {
                    debug_log("hotkey pressed");
                    if let Err(err) = flow.start_recording(app_handle.clone()) {
                        show_bubble(&app_handle);
                        emit_status(&app_handle, "error", Some(&err), None);
                    }
                }
                HotKeyState::Released => {
                    debug_log("hotkey released");
                    if let Err(err) = flow.stop_recording(app_handle.clone()) {
                        show_bubble(&app_handle);
                        emit_status(&app_handle, "error", Some(&err), None);
                    }
                }
            }
        }
    });

    app.manage(Mutex::new(manager));
    Ok(())
}

pub fn run() {
    debug_log("app run");
    tauri::Builder::default()
        .setup(|app| {
            let app_handle = app.handle().clone();
            let flow = Arc::new(LocalFlow::new(&app_handle).map_err(setup_error)?);
            register_hotkey(app, flow.clone()).map_err(setup_error)?;
            app.manage(flow);
            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            check_permissions,
            copy_text,
            hide_bubble,
            open_permission_settings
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
    if let Ok(mut file) = OpenOptions::new()
        .create(true)
        .append(true)
        .open("/tmp/localflow-debug.log")
    {
        let _ = writeln!(file, "{timestamp} {message}");
    }
}
