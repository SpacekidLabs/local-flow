use std::{
    sync::{
        atomic::{AtomicBool, AtomicU32, Ordering},
        mpsc::{self, Sender},
        Arc, Mutex,
    },
    thread,
    time::Duration,
};

use global_hotkey::{
    hotkey::{HotKey, Modifiers},
    GlobalHotKeyEvent, GlobalHotKeyManager, HotKeyState,
};
use tauri::Manager;

use super::{debug_log, emit_status, show_activity_window, LocalFlow};

const FN_HOLD_DELAY: Duration = Duration::from_millis(120);
pub(crate) const DEFAULT_FALLBACK: &str = "alt+Space";

#[derive(Default)]
struct FnGesture {
    held: bool,
    chorded: bool,
    active: bool,
    generation: u64,
}

impl FnGesture {
    fn begin(&mut self, enabled: bool) -> Option<u64> {
        if !enabled || self.held {
            return None;
        }
        self.held = true;
        self.chorded = false;
        self.active = false;
        self.generation = self.generation.wrapping_add(1);
        Some(self.generation)
    }

    fn promote(&mut self, generation: u64, enabled: bool) -> bool {
        if self.held && !self.chorded && !self.active && self.generation == generation && enabled {
            self.active = true;
            return true;
        }
        false
    }

    fn chord(&mut self) -> bool {
        if !self.held {
            return false;
        }
        self.chorded = true;
        self.generation = self.generation.wrapping_add(1);
        std::mem::take(&mut self.active)
    }

    fn release(&mut self) -> bool {
        if !self.held {
            return false;
        }
        self.held = false;
        self.chorded = false;
        self.generation = self.generation.wrapping_add(1);
        std::mem::take(&mut self.active)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ShortcutSource {
    Fallback,
    Function,
    Overlay,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ShortcutSignal {
    Pressed(ShortcutSource),
    Released(ShortcutSource),
    Cancelled(ShortcutSource),
    FunctionHeld(bool),
}

#[derive(Clone)]
pub(crate) struct ShortcutDispatcher {
    sender: Sender<ShortcutSignal>,
}

impl ShortcutDispatcher {
    pub(crate) fn press(&self, source: ShortcutSource) {
        let _ = self.sender.send(ShortcutSignal::Pressed(source));
    }

    pub(crate) fn release(&self, source: ShortcutSource) {
        let _ = self.sender.send(ShortcutSignal::Released(source));
    }

    pub(crate) fn cancel(&self, source: ShortcutSource) {
        let _ = self.sender.send(ShortcutSignal::Cancelled(source));
    }

    fn function_held(&self, held: bool) {
        let _ = self.sender.send(ShortcutSignal::FunctionHeld(held));
    }
}

pub(crate) struct ShortcutState {
    manager: Mutex<GlobalHotKeyManager>,
    fallback: Mutex<HotKey>,
    fallback_id: Arc<AtomicU32>,
    fn_enabled: Arc<AtomicBool>,
    fn_listener_available: Arc<AtomicBool>,
    dispatcher: ShortcutDispatcher,
}

pub(crate) fn parse_fallback(value: &str) -> Result<HotKey, String> {
    let hotkey = value
        .parse::<HotKey>()
        .map_err(|error| format!("That shortcut is not supported: {error}"))?;
    if hotkey.mods.is_empty() {
        return Err("Choose at least one modifier for the fallback shortcut.".to_string());
    }
    Ok(hotkey)
}

pub(crate) fn fallback_value(hotkey: HotKey) -> String {
    hotkey.to_string()
}

pub(crate) fn label(hotkey: HotKey) -> String {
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

pub(crate) fn setup(
    app: &mut tauri::App,
    flow: Arc<LocalFlow>,
    requested: HotKey,
    fn_enabled: bool,
) -> Result<HotKey, String> {
    let manager = GlobalHotKeyManager::new()
        .map_err(|error| format!("Could not initialize global hotkey manager: {error}"))?;
    let fallback = match manager.register(requested) {
        Ok(()) => requested,
        Err(requested_error) => {
            let default = parse_fallback(DEFAULT_FALLBACK)?;
            if requested == default {
                return Err(format!(
                    "Could not register {}: {requested_error}",
                    label(requested)
                ));
            }
            manager.register(default).map_err(|default_error| {
                format!(
                    "Could not register {} ({requested_error}) or {} ({default_error})",
                    label(requested),
                    label(default)
                )
            })?;
            debug_log(&format!(
                "shortcut {} unavailable; restored {}",
                label(requested),
                label(default)
            ));
            default
        }
    };

    debug_log(&format!("registered fallback shortcut {}", label(fallback)));
    let fallback_id = Arc::new(AtomicU32::new(fallback.id()));
    let fn_enabled = Arc::new(AtomicBool::new(fn_enabled));
    let fn_listener_available = Arc::new(AtomicBool::new(false));
    let dispatcher = spawn_dispatcher(app.handle().clone(), flow);

    spawn_fallback_listener(fallback_id.clone(), dispatcher.clone());
    spawn_fn_listener(
        fn_enabled.clone(),
        fn_listener_available.clone(),
        dispatcher.clone(),
    );

    app.manage(ShortcutState {
        manager: Mutex::new(manager),
        fallback: Mutex::new(fallback),
        fallback_id,
        fn_enabled,
        fn_listener_available,
        dispatcher,
    });
    Ok(fallback)
}

fn spawn_dispatcher(app: tauri::AppHandle, flow: Arc<LocalFlow>) -> ShortcutDispatcher {
    let (sender, receiver) = mpsc::channel();
    thread::spawn(move || {
        let mut active_source: Option<ShortcutSource> = None;
        let mut function_held = false;
        while let Ok(signal) = receiver.recv() {
            match signal {
                ShortcutSignal::Pressed(ShortcutSource::Fallback) if function_held => {}
                ShortcutSignal::Pressed(source) if active_source.is_none() => {
                    debug_log(&format!("shortcut {source:?} pressed"));
                    match flow.start_recording(app.clone()) {
                        Ok(()) => active_source = Some(source),
                        Err(error) => {
                            show_activity_window(&app);
                            emit_status(&app, "error", Some(&error), None);
                        }
                    }
                }
                ShortcutSignal::Released(source) if active_source == Some(source) => {
                    debug_log(&format!("shortcut {source:?} released"));
                    active_source = None;
                    if let Err(error) = flow.stop_recording(app.clone()) {
                        show_activity_window(&app);
                        emit_status(&app, "error", Some(&error), None);
                    }
                }
                ShortcutSignal::Cancelled(source) if active_source == Some(source) => {
                    debug_log(&format!("shortcut {source:?} cancelled"));
                    active_source = None;
                    if let Err(error) = flow.cancel_recording(app.clone()) {
                        show_activity_window(&app);
                        emit_status(&app, "error", Some(&error), None);
                    }
                }
                ShortcutSignal::FunctionHeld(held) => {
                    function_held = held;
                    if held && active_source == Some(ShortcutSource::Fallback) {
                        active_source = None;
                        if let Err(error) = flow.cancel_recording(app.clone()) {
                            show_activity_window(&app);
                            emit_status(&app, "error", Some(&error), None);
                        }
                    }
                }
                _ => {}
            }
        }
    });
    ShortcutDispatcher { sender }
}

fn spawn_fallback_listener(active_id: Arc<AtomicU32>, dispatcher: ShortcutDispatcher) {
    thread::spawn(move || {
        let receiver = GlobalHotKeyEvent::receiver();
        while let Ok(event) = receiver.recv() {
            if event.id != active_id.load(Ordering::SeqCst) {
                continue;
            }
            match event.state {
                HotKeyState::Pressed => dispatcher.press(ShortcutSource::Fallback),
                HotKeyState::Released => dispatcher.release(ShortcutSource::Fallback),
            }
        }
    });
}

pub(crate) fn update_fallback(app: &tauri::AppHandle, next: HotKey) -> Result<(), String> {
    let state = app
        .try_state::<ShortcutState>()
        .ok_or_else(|| "Shortcut manager is unavailable.".to_string())?;
    let manager = state
        .manager
        .lock()
        .map_err(|_| "Shortcut manager is unavailable.".to_string())?;
    let mut current = state
        .fallback
        .lock()
        .map_err(|_| "Shortcut configuration is unavailable.".to_string())?;
    if *current == next {
        return Ok(());
    }

    manager
        .register(next)
        .map_err(|error| format!("Could not register {}: {error}", label(next)))?;
    let previous = *current;
    state.fallback_id.store(next.id(), Ordering::SeqCst);
    *current = next;
    if let Err(error) = manager.unregister(previous) {
        debug_log(&format!(
            "could not unregister previous shortcut {}: {error}",
            label(previous)
        ));
    }
    debug_log(&format!("changed fallback shortcut to {}", label(next)));
    Ok(())
}

pub(crate) fn set_fn_enabled(app: &tauri::AppHandle, enabled: bool) -> Result<(), String> {
    let state = app
        .try_state::<ShortcutState>()
        .ok_or_else(|| "Shortcut manager is unavailable.".to_string())?;
    state.fn_enabled.store(enabled, Ordering::SeqCst);
    if !enabled {
        state.dispatcher.cancel(ShortcutSource::Function);
    }
    Ok(())
}

pub(crate) fn fn_listener_available(app: &tauri::AppHandle) -> bool {
    app.try_state::<ShortcutState>()
        .map(|state| state.fn_listener_available.load(Ordering::SeqCst))
        .unwrap_or(false)
}

pub(crate) fn dispatch(app: &tauri::AppHandle) -> Result<ShortcutDispatcher, String> {
    app.try_state::<ShortcutState>()
        .map(|state| state.dispatcher.clone())
        .ok_or_else(|| "Shortcut manager is unavailable.".to_string())
}

#[cfg(target_os = "macos")]
fn spawn_fn_listener(
    enabled: Arc<AtomicBool>,
    available: Arc<AtomicBool>,
    dispatcher: ShortcutDispatcher,
) {
    use core_foundation_09::runloop::{kCFRunLoopCommonModes, CFRunLoop};
    use core_graphics::event::{
        CGEventFlags, CGEventTap, CGEventTapLocation, CGEventTapOptions, CGEventTapPlacement,
        CGEventType, EventField, KeyCode,
    };

    thread::spawn(move || loop {
        let gesture = Arc::new(Mutex::new(FnGesture::default()));
        let gesture_for_callback = gesture.clone();
        let enabled_for_callback = enabled.clone();
        let dispatcher_for_callback = dispatcher.clone();
        let tap = CGEventTap::new(
            CGEventTapLocation::Session,
            CGEventTapPlacement::HeadInsertEventTap,
            CGEventTapOptions::ListenOnly,
            vec![
                CGEventType::FlagsChanged,
                CGEventType::KeyDown,
                CGEventType::KeyUp,
            ],
            move |_proxy, event_type, event| {
                let key_code =
                    event.get_integer_value_field(EventField::KEYBOARD_EVENT_KEYCODE) as u16;
                let flags = event.get_flags();
                let fn_down = flags.contains(CGEventFlags::CGEventFlagSecondaryFn);
                let has_other_modifiers = flags.intersects(
                    CGEventFlags::CGEventFlagShift
                        | CGEventFlags::CGEventFlagControl
                        | CGEventFlags::CGEventFlagAlternate
                        | CGEventFlags::CGEventFlagCommand,
                );
                let mut state = gesture_for_callback
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());

                if matches!(event_type, CGEventType::FlagsChanged) && key_code == KeyCode::FUNCTION
                {
                    if fn_down {
                        let Some(generation) =
                            state.begin(enabled_for_callback.load(Ordering::SeqCst))
                        else {
                            return None;
                        };
                        dispatcher_for_callback.function_held(true);
                        if has_other_modifiers {
                            state.chord();
                            return None;
                        }
                        let gesture_for_timer = gesture_for_callback.clone();
                        let enabled_for_timer = enabled_for_callback.clone();
                        let dispatcher_for_timer = dispatcher_for_callback.clone();
                        thread::spawn(move || {
                            thread::sleep(FN_HOLD_DELAY);
                            let mut state = gesture_for_timer
                                .lock()
                                .unwrap_or_else(|poisoned| poisoned.into_inner());
                            if state.promote(generation, enabled_for_timer.load(Ordering::SeqCst)) {
                                dispatcher_for_timer.press(ShortcutSource::Function);
                            }
                        });
                    } else if state.held {
                        if state.release() {
                            dispatcher_for_callback.release(ShortcutSource::Function);
                        }
                        dispatcher_for_callback.function_held(false);
                    }
                } else if state.held
                    && (matches!(event_type, CGEventType::KeyDown)
                        || matches!(event_type, CGEventType::FlagsChanged))
                {
                    if state.chord() {
                        dispatcher_for_callback.cancel(ShortcutSource::Function);
                    }
                }
                None
            },
        );

        match tap {
            Ok(tap) => unsafe {
                let current = CFRunLoop::get_current();
                let Ok(source) = tap.mach_port.create_runloop_source(0) else {
                    thread::sleep(Duration::from_secs(3));
                    continue;
                };
                current.add_source(&source, kCFRunLoopCommonModes);
                tap.enable();
                available.store(true, Ordering::SeqCst);
                debug_log("Fn shortcut listener ready");
                CFRunLoop::run_current();
                available.store(false, Ordering::SeqCst);
                dispatcher.cancel(ShortcutSource::Function);
                dispatcher.function_held(false);
            },
            Err(()) => {
                available.store(false, Ordering::SeqCst);
                thread::sleep(Duration::from_secs(3));
            }
        }
    });
}

#[cfg(not(target_os = "macos"))]
fn spawn_fn_listener(
    _enabled: Arc<AtomicBool>,
    available: Arc<AtomicBool>,
    _dispatcher: ShortcutDispatcher,
) {
    available.store(false, Ordering::SeqCst);
}

#[cfg(test)]
mod tests {
    use super::{fallback_value, label, parse_fallback, FnGesture};

    #[test]
    fn fallback_requires_a_modifier_and_round_trips() {
        let hotkey = parse_fallback("control+shift+Space").expect("valid shortcut");
        assert_eq!(fallback_value(hotkey), "shift+control+Space");
        assert_eq!(label(hotkey), "Control + Shift + Space");
        assert!(parse_fallback("Space").is_err());
        assert!(parse_fallback("not-a-key").is_err());
    }

    #[test]
    fn fn_gesture_promotes_only_a_clean_hold() {
        let mut gesture = FnGesture::default();
        let generation = gesture.begin(true).expect("enabled Fn should arm");
        assert!(gesture.promote(generation, true));
        assert!(gesture.release());

        let generation = gesture.begin(true).expect("next hold should arm");
        assert!(!gesture.chord());
        assert!(!gesture.promote(generation, true));
        assert!(!gesture.release());
    }

    #[test]
    fn fn_gesture_cancels_an_active_hold_and_ignores_short_taps() {
        let mut gesture = FnGesture::default();
        let generation = gesture.begin(true).expect("enabled Fn should arm");
        assert!(gesture.promote(generation, true));
        assert!(gesture.chord());
        assert!(!gesture.release());

        gesture.begin(true).expect("short tap should arm");
        assert!(!gesture.release());
        assert!(gesture.begin(false).is_none());
    }
}
