use std::{
    fs,
    io::{Read, Write},
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, Ordering},
        Arc,
    },
    thread,
    time::{Duration, Instant, SystemTime, UNIX_EPOCH},
};

use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tauri::{AppHandle, Emitter};

const STORE_VERSION: u32 = 1;
const PROMOTION_THRESHOLD: u32 = 2;
const CANDIDATE_TTL_SECONDS: u64 = 30 * 24 * 60 * 60;
const MAX_CANDIDATES: usize = 256;
const MAX_TERMS: usize = 100;
const PROBE_LIFETIME: Duration = Duration::from_secs(20);
const PROBE_POLL_INTERVAL: Duration = Duration::from_millis(350);
const PROBE_STABILITY_DELAY: Duration = Duration::from_millis(900);
const MAX_CORRECTION_DELTA_CHARS: usize = 64;
const MAX_CONTEXT_UTF16: usize = 32;

#[derive(Debug, Clone, Serialize)]
pub struct LearnedTerm {
    pub term: String,
    pub confirmations: u32,
    pub learned_at: u64,
    pub last_seen: u64,
}

#[derive(Debug, Clone, Default, Serialize)]
pub struct AdaptiveVocabularySnapshot {
    pub learned_terms: Vec<LearnedTerm>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoredCandidate {
    fingerprint: String,
    term: String,
    count: u32,
    first_seen: u64,
    last_seen: u64,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
struct StoredTerm {
    term: String,
    confirmations: u32,
    learned_at: u64,
    last_seen: u64,
    #[serde(default)]
    fingerprints: Vec<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
#[serde(default)]
struct AdaptiveStore {
    version: u32,
    salt: String,
    candidates: Vec<StoredCandidate>,
    terms: Vec<StoredTerm>,
}

impl Default for AdaptiveStore {
    fn default() -> Self {
        Self {
            version: STORE_VERSION,
            salt: new_salt(),
            candidates: Vec::new(),
            terms: Vec::new(),
        }
    }
}

pub fn read_snapshot(path: &Path) -> AdaptiveVocabularySnapshot {
    snapshot_from_store(&load_store(path))
}

pub fn learned_hotwords(path: &Path, max_chars: usize) -> String {
    let mut terms = load_store(path).terms;
    terms.sort_by(|left, right| {
        right
            .confirmations
            .cmp(&left.confirmations)
            .then_with(|| right.last_seen.cmp(&left.last_seen))
    });

    let mut output = String::new();
    for stored in terms {
        let term = stored.term.trim();
        if term.is_empty() {
            continue;
        }
        let separator = if output.is_empty() { "" } else { ", " };
        if output.chars().count() + separator.chars().count() + term.chars().count() > max_chars {
            continue;
        }
        output.push_str(separator);
        output.push_str(term);
    }
    output
}

pub fn remove_learned_term(path: &Path, term: &str) -> Result<AdaptiveVocabularySnapshot, String> {
    let mut store = load_store(path);
    store
        .terms
        .retain(|stored| !stored.term.eq_ignore_ascii_case(term.trim()));
    store
        .candidates
        .retain(|candidate| !candidate.term.eq_ignore_ascii_case(term.trim()));
    save_store(path, &store)?;
    Ok(snapshot_from_store(&store))
}

pub fn schedule_correction_probe(
    app: AppHandle,
    store_path: PathBuf,
    transcript: String,
    generation: Arc<AtomicU64>,
    expected_generation: u64,
) {
    #[cfg(target_os = "macos")]
    thread::spawn(move || {
        thread::sleep(Duration::from_millis(450));
        if generation.load(Ordering::SeqCst) != expected_generation {
            return;
        }

        let Some(mut probe) = macos::CorrectionProbe::capture(&transcript) else {
            return;
        };
        let started_at = Instant::now();
        let mut pending: Option<(String, Instant)> = None;

        while started_at.elapsed() < PROBE_LIFETIME
            && generation.load(Ordering::SeqCst) == expected_generation
        {
            thread::sleep(PROBE_POLL_INTERVAL);
            let Some(current) = probe.current_inserted_text() else {
                return;
            };

            if current == transcript {
                pending = None;
                continue;
            }

            match pending.as_mut() {
                Some((value, changed_at)) if *value == current => {
                    if changed_at.elapsed() < PROBE_STABILITY_DELAY {
                        continue;
                    }
                    if let Some((wrong, corrected)) = extract_correction(&transcript, value) {
                        if record_correction(&store_path, &wrong, &corrected).unwrap_or(false) {
                            let _ = app.emit(
                                "localflow://adaptive-vocabulary",
                                read_snapshot(&store_path),
                            );
                        }
                    }
                    return;
                }
                Some((value, changed_at)) => {
                    *value = current;
                    *changed_at = Instant::now();
                }
                None => pending = Some((current, Instant::now())),
            }
        }
    });

    #[cfg(not(target_os = "macos"))]
    {
        let _ = (app, store_path, transcript, generation, expected_generation);
    }
}

fn record_correction(path: &Path, wrong: &str, corrected: &str) -> Result<bool, String> {
    if !valid_correction(wrong, corrected) {
        return Ok(false);
    }

    let now = now_seconds();
    let mut store = load_store(path);
    store
        .candidates
        .retain(|candidate| now.saturating_sub(candidate.last_seen) <= CANDIDATE_TTL_SECONDS);
    let fingerprint = correction_fingerprint(&store.salt, wrong, corrected);

    if let Some(term) = store.terms.iter_mut().find(|term| {
        term.term.eq_ignore_ascii_case(corrected)
            && term.fingerprints.iter().any(|known| known == &fingerprint)
    }) {
        term.confirmations = term.confirmations.saturating_add(1);
        term.last_seen = now;
        save_store(path, &store)?;
        return Ok(true);
    }

    let candidate_index = store
        .candidates
        .iter()
        .position(|candidate| candidate.fingerprint == fingerprint);
    let count = if let Some(index) = candidate_index {
        let candidate = &mut store.candidates[index];
        candidate.count = candidate.count.saturating_add(1);
        candidate.last_seen = now;
        candidate.term = corrected.to_string();
        candidate.count
    } else {
        store.candidates.push(StoredCandidate {
            fingerprint: fingerprint.clone(),
            term: corrected.to_string(),
            count: 1,
            first_seen: now,
            last_seen: now,
        });
        1
    };

    let mut promoted = false;
    if count >= PROMOTION_THRESHOLD {
        store
            .candidates
            .retain(|candidate| candidate.fingerprint != fingerprint);
        if let Some(term) = store
            .terms
            .iter_mut()
            .find(|term| term.term.eq_ignore_ascii_case(corrected))
        {
            term.term = corrected.to_string();
            term.confirmations = term.confirmations.saturating_add(count);
            term.last_seen = now;
            if !term.fingerprints.iter().any(|known| known == &fingerprint) {
                term.fingerprints.push(fingerprint);
            }
        } else {
            store.terms.push(StoredTerm {
                term: corrected.to_string(),
                confirmations: count,
                learned_at: now,
                last_seen: now,
                fingerprints: vec![fingerprint],
            });
        }
        promoted = true;
    }

    store
        .candidates
        .sort_by(|left, right| right.last_seen.cmp(&left.last_seen));
    store.candidates.truncate(MAX_CANDIDATES);
    store.terms.sort_by(|left, right| {
        right
            .confirmations
            .cmp(&left.confirmations)
            .then_with(|| right.last_seen.cmp(&left.last_seen))
    });
    store.terms.truncate(MAX_TERMS);
    save_store(path, &store)?;
    Ok(promoted)
}

fn extract_correction(original: &str, edited: &str) -> Option<(String, String)> {
    if original == edited {
        return None;
    }
    let old = original.chars().collect::<Vec<_>>();
    let new = edited.chars().collect::<Vec<_>>();
    let mut prefix = 0;
    while prefix < old.len() && prefix < new.len() && old[prefix] == new[prefix] {
        prefix += 1;
    }
    let mut suffix = 0;
    while suffix < old.len().saturating_sub(prefix)
        && suffix < new.len().saturating_sub(prefix)
        && old[old.len() - 1 - suffix] == new[new.len() - 1 - suffix]
    {
        suffix += 1;
    }

    let raw_old_end = old.len() - suffix;
    let raw_new_end = new.len() - suffix;
    // Pure insertion/deletion is commonly continued typing, not a correction.
    if prefix == raw_old_end || prefix == raw_new_end {
        return None;
    }

    let mut start = prefix;
    while start > 0
        && old
            .get(start - 1)
            .is_some_and(|character| is_term_character(*character))
        && new
            .get(start - 1)
            .is_some_and(|character| is_term_character(*character))
    {
        start -= 1;
    }
    let mut old_end = raw_old_end;
    while old_end < old.len() && is_term_character(old[old_end]) {
        old_end += 1;
    }
    let mut new_end = raw_new_end;
    while new_end < new.len() && is_term_character(new[new_end]) {
        new_end += 1;
    }

    let wrong = old[start..old_end].iter().collect::<String>();
    let corrected = new[start..new_end].iter().collect::<String>();
    valid_correction(&wrong, &corrected).then_some((wrong, corrected))
}

fn valid_correction(wrong: &str, corrected: &str) -> bool {
    let wrong = wrong.trim();
    let corrected = corrected.trim();
    if wrong.is_empty()
        || corrected.is_empty()
        || wrong == corrected
        || wrong.contains(['\n', '\r'])
        || corrected.contains(['\n', '\r'])
        || wrong.contains('@')
        || corrected.contains('@')
        || wrong.contains("://")
        || corrected.contains("://")
    {
        return false;
    }
    let old_length = wrong.chars().count();
    let new_length = corrected.chars().count();
    if old_length > 64
        || !(2..=48).contains(&new_length)
        || old_length.abs_diff(new_length) > MAX_CORRECTION_DELTA_CHARS
    {
        return false;
    }
    if corrected.split_whitespace().count() > 4 || wrong.split_whitespace().count() > 4 {
        return false;
    }
    corrected.chars().any(char::is_alphabetic) && wrong.chars().any(char::is_alphanumeric)
}

fn is_term_character(character: char) -> bool {
    character.is_alphanumeric() || matches!(character, '_' | '/' | '-' | '+' | '.' | '&')
}

fn correction_fingerprint(salt: &str, wrong: &str, corrected: &str) -> String {
    let mut hasher = Sha256::new();
    hasher.update(salt.as_bytes());
    hasher.update([0]);
    hasher.update(normalize_phrase(wrong).as_bytes());
    hasher.update([0]);
    hasher.update(normalize_phrase(corrected).as_bytes());
    hex::encode(hasher.finalize())
}

fn normalize_phrase(value: &str) -> String {
    value
        .split_whitespace()
        .collect::<Vec<_>>()
        .join(" ")
        .to_lowercase()
}

fn snapshot_from_store(store: &AdaptiveStore) -> AdaptiveVocabularySnapshot {
    let mut learned_terms = store
        .terms
        .iter()
        .map(|stored| LearnedTerm {
            term: stored.term.clone(),
            confirmations: stored.confirmations,
            learned_at: stored.learned_at,
            last_seen: stored.last_seen,
        })
        .collect::<Vec<_>>();
    learned_terms.sort_by(|left, right| {
        right
            .confirmations
            .cmp(&left.confirmations)
            .then_with(|| right.last_seen.cmp(&left.last_seen))
    });
    AdaptiveVocabularySnapshot { learned_terms }
}

fn load_store(path: &Path) -> AdaptiveStore {
    let mut store = fs::read_to_string(path)
        .ok()
        .and_then(|raw| serde_json::from_str::<AdaptiveStore>(&raw).ok())
        .unwrap_or_default();
    if store.salt.is_empty() {
        store.salt = new_salt();
    }
    store.version = STORE_VERSION;
    store
}

fn save_store(path: &Path, store: &AdaptiveStore) -> Result<(), String> {
    if let Some(parent) = path.parent() {
        fs::create_dir_all(parent)
            .map_err(|error| format!("Could not create adaptive vocabulary directory: {error}"))?;
    }
    let temporary = path.with_extension(format!("tmp-{}", std::process::id()));
    let bytes = serde_json::to_vec_pretty(store)
        .map_err(|error| format!("Could not serialize adaptive vocabulary: {error}"))?;
    let mut options = fs::OpenOptions::new();
    options.create(true).truncate(true).write(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600);
    }
    let mut file = options
        .open(&temporary)
        .map_err(|error| format!("Could not write adaptive vocabulary: {error}"))?;
    file.write_all(&bytes)
        .and_then(|_| file.sync_all())
        .map_err(|error| format!("Could not finish adaptive vocabulary: {error}"))?;
    fs::rename(&temporary, path)
        .map_err(|error| format!("Could not save adaptive vocabulary: {error}"))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let _ = fs::set_permissions(path, fs::Permissions::from_mode(0o600));
    }
    Ok(())
}

fn new_salt() -> String {
    let mut bytes = [0_u8; 32];
    if fs::File::open("/dev/urandom")
        .and_then(|mut file| file.read_exact(&mut bytes))
        .is_ok()
    {
        return hex::encode(bytes);
    }
    let fallback = format!(
        "{}-{}",
        std::process::id(),
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_nanos())
            .unwrap_or_default()
    );
    hex::encode(Sha256::digest(fallback.as_bytes()))
}

fn now_seconds() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs())
        .unwrap_or_default()
}

#[cfg(target_os = "macos")]
mod macos {
    use std::{ffi::c_void, ptr};

    use core_foundation::{
        base::{CFEqual, CFRange, CFType, CFTypeRef, TCFType},
        number::CFNumber,
        string::{CFString, CFStringRef},
    };

    use super::{MAX_CONTEXT_UTF16, MAX_CORRECTION_DELTA_CHARS};

    type AXUIElementRef = *const c_void;
    type AXValueRef = *const c_void;
    type AXError = i32;

    const AX_ERROR_SUCCESS: AXError = 0;
    const AX_VALUE_CF_RANGE_TYPE: u32 = 4;

    #[link(name = "ApplicationServices", kind = "framework")]
    extern "C" {
        fn AXUIElementCreateSystemWide() -> AXUIElementRef;
        fn AXUIElementCopyAttributeValue(
            element: AXUIElementRef,
            attribute: CFStringRef,
            value: *mut CFTypeRef,
        ) -> AXError;
        fn AXUIElementCopyParameterizedAttributeValue(
            element: AXUIElementRef,
            attribute: CFStringRef,
            parameter: CFTypeRef,
            value: *mut CFTypeRef,
        ) -> AXError;
        fn AXValueCreate(value_type: u32, value: *const c_void) -> AXValueRef;
        fn AXValueGetValue(value: AXValueRef, value_type: u32, output: *mut c_void) -> bool;
    }

    pub(super) struct CorrectionProbe {
        element: CFType,
        start_utf16: usize,
        original_utf16: usize,
        suffix: String,
        suffix_utf16: usize,
    }

    impl CorrectionProbe {
        pub(super) fn capture(transcript: &str) -> Option<Self> {
            let element = focused_element()?;
            let role = copy_string_attribute(&element, "AXRole").unwrap_or_default();
            let subrole = copy_string_attribute(&element, "AXSubrole").unwrap_or_default();
            if role.contains("Secure") || subrole.contains("Secure") {
                return None;
            }
            if !matches!(role.as_str(), "AXTextArea" | "AXTextField" | "AXComboBox") {
                return None;
            }

            let selection = selected_range(&element)?;
            let transcript_utf16 = transcript.encode_utf16().count();
            let caret = (selection.location.max(0) as usize)
                .saturating_add(selection.length.max(0) as usize);
            let start_utf16 = caret.checked_sub(transcript_utf16)?;
            let total = character_count(&element)?;
            if caret > total {
                return None;
            }
            let context_utf16 = (total - caret).min(MAX_CONTEXT_UTF16);
            let initial = string_for_range(
                &element,
                CFRange {
                    location: start_utf16 as isize,
                    length: (transcript_utf16 + context_utf16) as isize,
                },
            )?;
            if !initial.starts_with(transcript) {
                return None;
            }
            let suffix = initial.get(transcript.len()..)?.to_string();
            let suffix_utf16 = suffix.encode_utf16().count();

            Some(Self {
                element,
                start_utf16,
                original_utf16: transcript_utf16,
                suffix,
                suffix_utf16,
            })
        }

        pub(super) fn current_inserted_text(&mut self) -> Option<String> {
            let focused = focused_element()?;
            let same_element =
                unsafe { CFEqual(self.element.as_CFTypeRef(), focused.as_CFTypeRef()) != 0 };
            if !same_element {
                return None;
            }

            let selection = selected_range(&self.element)?;
            let caret = (selection.location.max(0) as usize)
                .saturating_add(selection.length.max(0) as usize);
            let max_inserted = self.original_utf16 + MAX_CORRECTION_DELTA_CHARS;
            if caret + 2 < self.start_utf16 || caret > self.start_utf16 + max_inserted + 2 {
                return None;
            }

            let total = character_count(&self.element)?;
            if self.start_utf16 > total {
                return None;
            }
            let requested = max_inserted + self.suffix_utf16;
            let available = total - self.start_utf16;
            let current = string_for_range(
                &self.element,
                CFRange {
                    location: self.start_utf16 as isize,
                    length: requested.min(available) as isize,
                },
            )?;

            if self.suffix.is_empty() {
                return Some(current);
            }
            let suffix_start = current.rfind(&self.suffix)?;
            Some(current[..suffix_start].to_string())
        }
    }

    fn focused_element() -> Option<CFType> {
        let system_ref = unsafe { AXUIElementCreateSystemWide() } as CFTypeRef;
        if system_ref.is_null() {
            return None;
        }
        let system = unsafe { CFType::wrap_under_create_rule(system_ref) };
        copy_attribute(&system, "AXFocusedUIElement")
    }

    fn copy_attribute(element: &CFType, attribute: &str) -> Option<CFType> {
        let attribute = CFString::new(attribute);
        let mut value: CFTypeRef = ptr::null();
        let result = unsafe {
            AXUIElementCopyAttributeValue(
                element.as_CFTypeRef() as AXUIElementRef,
                attribute.as_concrete_TypeRef(),
                &mut value,
            )
        };
        if result != AX_ERROR_SUCCESS || value.is_null() {
            return None;
        }
        Some(unsafe { CFType::wrap_under_create_rule(value) })
    }

    fn copy_string_attribute(element: &CFType, attribute: &str) -> Option<String> {
        copy_attribute(element, attribute)
            .and_then(|value| value.downcast::<CFString>())
            .map(|value| value.to_string())
    }

    fn character_count(element: &CFType) -> Option<usize> {
        copy_attribute(element, "AXNumberOfCharacters")
            .and_then(|value| value.downcast::<CFNumber>())
            .and_then(|value| value.to_i64())
            .and_then(|value| usize::try_from(value).ok())
    }

    fn selected_range(element: &CFType) -> Option<CFRange> {
        let value = copy_attribute(element, "AXSelectedTextRange")?;
        let mut range = CFRange {
            location: 0,
            length: 0,
        };
        let success = unsafe {
            AXValueGetValue(
                value.as_CFTypeRef() as AXValueRef,
                AX_VALUE_CF_RANGE_TYPE,
                &mut range as *mut CFRange as *mut c_void,
            )
        };
        success.then_some(range)
    }

    fn string_for_range(element: &CFType, range: CFRange) -> Option<String> {
        let value_ref = unsafe {
            AXValueCreate(
                AX_VALUE_CF_RANGE_TYPE,
                &range as *const CFRange as *const c_void,
            )
        } as CFTypeRef;
        if value_ref.is_null() {
            return None;
        }
        let value = unsafe { CFType::wrap_under_create_rule(value_ref) };
        let attribute = CFString::new("AXStringForRange");
        let mut output: CFTypeRef = ptr::null();
        let result = unsafe {
            AXUIElementCopyParameterizedAttributeValue(
                element.as_CFTypeRef() as AXUIElementRef,
                attribute.as_concrete_TypeRef(),
                value.as_CFTypeRef(),
                &mut output,
            )
        };
        if result != AX_ERROR_SUCCESS || output.is_null() {
            return None;
        }
        let output = unsafe { CFType::wrap_under_create_rule(output) };
        output.downcast::<CFString>().map(|value| value.to_string())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn temporary_store(name: &str) -> PathBuf {
        std::env::temp_dir().join(format!(
            "localflow-adaptive-{name}-{}-{}.json",
            std::process::id(),
            now_seconds()
        ))
    }

    #[test]
    fn extracts_a_whole_term_from_a_small_internal_edit() {
        assert_eq!(
            extract_correction("Use Local flow today.", "Use LocalFlow today."),
            Some(("Local flow".to_string(), "LocalFlow".to_string()))
        );
        assert_eq!(
            extract_correction("Open old GY now.", "Open UI/UX now."),
            Some(("old GY".to_string(), "UI/UX".to_string()))
        );
    }

    #[test]
    fn rejects_continued_typing_deletions_and_sensitive_shapes() {
        assert_eq!(extract_correction("Hello", "Hello world"), None);
        assert_eq!(extract_correction("Hello filler", "Hello"), None);
        assert!(!valid_correction("email", "person@example.com"));
        assert!(!valid_correction("site", "https://example.com"));
        assert!(!valid_correction("word", "!"));
    }

    #[test]
    fn promotes_only_after_the_same_pair_is_seen_twice() {
        let path = temporary_store("promote");
        let _ = fs::remove_file(&path);

        assert!(!record_correction(&path, "local flow", "LocalFlow").unwrap());
        assert!(read_snapshot(&path).learned_terms.is_empty());
        assert!(record_correction(&path, "local flow", "LocalFlow").unwrap());
        let snapshot = read_snapshot(&path);
        assert_eq!(snapshot.learned_terms.len(), 1);
        assert_eq!(snapshot.learned_terms[0].term, "LocalFlow");
        assert_eq!(snapshot.learned_terms[0].confirmations, 2);

        let raw = fs::read_to_string(&path).unwrap();
        assert!(!raw.contains("local flow"));
        assert!(raw.contains("LocalFlow"));
        let _ = fs::remove_file(path);
    }

    #[test]
    fn learned_hotwords_are_ranked_bounded_and_removable() {
        let path = temporary_store("hotwords");
        let _ = fs::remove_file(&path);
        for term in ["LocalFlow", "UI/UX"] {
            assert!(!record_correction(&path, "mistake", term).unwrap());
            assert!(record_correction(&path, "mistake", term).unwrap());
        }
        let hotwords = learned_hotwords(&path, 18);
        assert!(hotwords == "LocalFlow, UI/UX" || hotwords == "UI/UX, LocalFlow");
        let snapshot = remove_learned_term(&path, "LocalFlow").unwrap();
        assert_eq!(snapshot.learned_terms.len(), 1);
        assert_eq!(snapshot.learned_terms[0].term, "UI/UX");
        let _ = fs::remove_file(path);
    }
}
