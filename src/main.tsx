import React, { useEffect, useMemo, useRef, useState } from "react";
import ReactDOM from "react-dom/client";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { getCurrentWindow } from "@tauri-apps/api/window";
import {
  BookOpenText,
  ArrowLeft,
  Check,
  ClipboardCheck,
  Copy,
  FileText,
  Eye,
  Keyboard,
  LockKeyhole,
  Mic,
  NotebookPen,
  Plus,
  Power,
  Search,
  Settings,
  ShieldCheck,
  Trash2,
  TriangleAlert,
  X,
} from "lucide-react";
import "./styles.css";

type FlowState =
  | "idle"
  | "recording"
  | "transcribing"
  | "inserting"
  | "inserted"
  | "copied"
  | "permission_needed"
  | "error";

type ViewMode = "bubble" | "onboarding" | "diagnostics";
type SettingsPage = "dictation" | "notes" | "history" | "vocabulary" | "diagnostics";

type StatusPayload = {
  state: FlowState;
  message?: string;
  transcript?: string;
};

type PermissionStatus = {
  microphone: "unknown" | "granted" | "denied";
  accessibility: boolean;
  input_monitoring: "unknown" | "not_required" | "required";
};

type AppSettings = {
  onboarding_completed: boolean;
  launch_at_login: boolean;
  transcript_logging: boolean;
  log_retention_days: number;
  dictation_hotwords: string;
  adaptive_learning_enabled: boolean;
  live_preview_enabled: boolean;
  dictation_hotkey: string;
  fn_hold_to_talk: boolean;
};

type AppSnapshot = {
  settings: AppSettings;
  permissions: PermissionStatus;
};

type DiagnosticsPayload = AppSnapshot & {
  worker_path: string;
  worker_exists: boolean;
  model_path: string;
  model_exists: boolean;
  python_path: string;
  log_path: string;
  transcript_log_path: string;
  logs: string;
  transcript_logs: string;
  fn_listener_available: boolean;
};

type TranscriptHistoryEntry = {
  timestamp: number;
  text: string;
  raw_text?: string;
};

type FinalTranscriptPayload = {
  text: string;
  raw_text: string;
};

type LearnedTerm = {
  term: string;
  confirmations: number;
};

type AdaptiveVocabularyPayload = {
  learned_terms: LearnedTerm[];
};

type NoteSummary = {
  id: string;
  title: string;
  preview: string;
  created_at: number;
  updated_at: number;
  revision: number;
};

type Note = NoteSummary & {
  body: string;
};

type NoteEventPayload = {
  note_id: string;
  text: string;
};

type NoteSaveState = "saved" | "unsaved" | "saving" | "error";
type NoteDictationState = "idle" | "listening" | "transcribing";

type NoteDictationStatePayload = {
  note_id: string;
  state: NoteDictationState;
};

const idlePayload: StatusPayload = {
  state: "idle",
  message: "Hold your shortcut",
};

const defaultSettings: AppSettings = {
  onboarding_completed: false,
  launch_at_login: false,
  transcript_logging: false,
  log_retention_days: 30,
  dictation_hotwords: "",
  adaptive_learning_enabled: true,
  live_preview_enabled: false,
  dictation_hotkey: "alt+Space",
  fn_hold_to_talk: false,
};

const defaultPermissions: PermissionStatus = {
  microphone: "unknown",
  accessibility: false,
  input_monitoring: "not_required",
};

const analyzerShape = [0.34, 0.54, 0.78, 0.96, 0.62, 1, 0.74, 0.9, 0.58, 0.82, 0.68, 0.46, 0.76];

const fallbackShortcuts = [
  { value: "alt+Space", label: "Option + Space", keys: ["⌥", "Space"] },
  { value: "control+Space", label: "Control + Space", keys: ["⌃", "Space"] },
  { value: "shift+super+Space", label: "Command + Shift + Space", keys: ["⌘", "⇧", "Space"] },
  { value: "alt+KeyD", label: "Option + D", keys: ["⌥", "D"] },
  { value: "control+KeyD", label: "Control + D", keys: ["⌃", "D"] },
] as const;

function fallbackShortcut(value: string) {
  return fallbackShortcuts.find((shortcut) => shortcut.value === value) ?? fallbackShortcuts[0];
}

function dictationShortcutLabel(settings: AppSettings) {
  const fallback = fallbackShortcut(settings.dictation_hotkey).label;
  return settings.fn_hold_to_talk ? `Fn or ${fallback}` : fallback;
}

function ShortcutKeys({ settings }: { settings: AppSettings }) {
  const fallback = fallbackShortcut(settings.dictation_hotkey);
  return (
    <div className="shortcutKeys" aria-label={dictationShortcutLabel(settings)}>
      {settings.fn_hold_to_talk && <><kbd>fn</kbd><span>or</span></>}
      {fallback.keys.map((key, index) => (
        <React.Fragment key={key}>
          {index > 0 && <span>+</span>}
          <kbd>{key}</kbd>
        </React.Fragment>
      ))}
    </div>
  );
}

function matchesFallbackShortcut(
  event: Pick<KeyboardEvent, "altKey" | "ctrlKey" | "metaKey" | "shiftKey" | "code">,
  shortcut: string,
) {
  const parts = shortcut.split("+");
  const code = parts[parts.length - 1];
  return event.code === code
    && event.altKey === parts.includes("alt")
    && event.ctrlKey === parts.includes("control")
    && event.metaKey === parts.includes("super")
    && event.shiftKey === parts.includes("shift");
}

function labelForState(state: FlowState) {
  switch (state) {
    case "recording":
      return "Listening";
    case "transcribing":
      return "Transcribing";
    case "inserting":
      return "Inserting";
    case "inserted":
      return "Inserted";
    case "copied":
      return "Copied";
    case "permission_needed":
      return "Permission needed";
    case "error":
      return "Error";
    default:
      return "LocalFlow";
  }
}

function statusIcon(state: FlowState) {
  if (state === "error" || state === "permission_needed") return <TriangleAlert size={18} />;
  if (state === "copied" || state === "inserted") return <Check size={18} />;
  if (state === "inserting") return <Copy size={18} />;
  return <LocalFlowMark size={19} />;
}

function Pill({ ok, children }: { ok: boolean; children: React.ReactNode }) {
  return <span className={`pill ${ok ? "ok" : "warn"}`}>{children}</span>;
}

function LocalFlowMark({ size = 28 }: { size?: number }) {
  return (
    <svg
      className="localFlowMark"
      width={size}
      height={size}
      viewBox="0 0 24 24"
      aria-hidden="true"
    >
      <rect x="4" y="3" width="3" height="18" rx="1.5" />
      <rect x="4" y="18" width="16" height="3" rx="1.5" />
      <rect x="10" y="3" width="10" height="3" rx="1.5" />
      <rect x="10" y="9.5" width="7.5" height="3" rx="1.5" />
    </svg>
  );
}

const dateTimeFormatter = new Intl.DateTimeFormat(undefined, {
  month: "short",
  day: "numeric",
  hour: "numeric",
  minute: "2-digit",
});

function formatHistoryTime(timestamp: number) {
  const milliseconds = timestamp < 10_000_000_000 ? timestamp * 1000 : timestamp;
  return dateTimeFormatter.format(new Date(milliseconds));
}

function displayNoteTitle(note: Pick<NoteSummary, "title">) {
  return note.title.trim() || "Untitled note";
}

function notePreview(body: string) {
  return body.replace(/\s+/g, " ").trim().slice(0, 160);
}

function noteSummary(note: Note): NoteSummary {
  return {
    id: note.id,
    title: note.title,
    preview: notePreview(note.body),
    created_at: note.created_at,
    updated_at: note.updated_at,
    revision: note.revision,
  };
}

function sortNotes(notes: NoteSummary[]) {
  return [...notes].sort((left, right) => right.updated_at - left.updated_at);
}

function insertNoteDictation(body: string, dictatedText: string, start: number, end: number) {
  const text = dictatedText.trim();
  if (!text) return { body, cursor: start };

  const left = body.slice(0, start);
  const right = body.slice(end);
  const prefix = left && !/\s$/.test(left) && !/^[,.;:!?)]/.test(text) ? " " : "";
  const endsWithOpeningPunctuation = ["(", "[", "{", "/", "-"].some((mark) => text.endsWith(mark));
  const suffix = right && !/^\s/.test(right) && !endsWithOpeningPunctuation ? " " : "";
  const insertion = `${prefix}${text}${suffix}`;
  return {
    body: `${left}${insertion}${right}`,
    cursor: left.length + insertion.length,
  };
}

function NotesPage({
  active,
  createRequested,
  onCreateHandled,
  settings,
}: {
  active: boolean;
  createRequested: boolean;
  onCreateHandled: () => void;
  settings: AppSettings;
}) {
  const [notes, setNotes] = useState<NoteSummary[]>([]);
  const [activeNote, setActiveNoteState] = useState<Note | null>(null);
  const [selectedId, setSelectedId] = useState<string | null>(null);
  const [searchQuery, setSearchQuery] = useState("");
  const [listLoading, setListLoading] = useState(true);
  const [noteLoading, setNoteLoading] = useState(false);
  const [creating, setCreating] = useState(false);
  const [deleting, setDeleting] = useState(false);
  const [confirmDelete, setConfirmDelete] = useState(false);
  const [detailOpen, setDetailOpen] = useState(false);
  const [saveState, setSaveState] = useState<NoteSaveState>("saved");
  const [dictationState, setDictationState] = useState<NoteDictationState>("idle");
  const [noteError, setNoteError] = useState("");
  const activeNoteRef = useRef<Note | null>(null);
  const bodyRef = useRef<HTMLTextAreaElement | null>(null);
  const searchRef = useRef<HTMLInputElement | null>(null);
  const newButtonRef = useRef<HTMLButtonElement | null>(null);
  const saveTimerRef = useRef<number | null>(null);
  const savePromiseRef = useRef<Promise<boolean> | null>(null);
  const dirtyRef = useRef(false);
  const mountedRef = useRef(true);
  const selectionRequestRef = useRef(0);
  const pendingCursorRef = useRef<{ noteId: string; cursor: number } | null>(null);
  const creatingRef = useRef(false);
  const deletingRef = useRef(false);
  const persistRef = useRef<() => Promise<boolean>>(async () => true);
  const createRef = useRef<() => Promise<void>>(async () => undefined);
  const dictationRef = useRef<(payload: NoteEventPayload) => void>(() => undefined);

  const setActiveNote = (note: Note | null) => {
    activeNoteRef.current = note;
    setActiveNoteState(note);
  };

  const scheduleSave = () => {
    if (saveTimerRef.current !== null) window.clearTimeout(saveTimerRef.current);
    saveTimerRef.current = window.setTimeout(() => {
      saveTimerRef.current = null;
      void persistRef.current();
    }, 300);
  };

  const updateDraft = (patch: Partial<Pick<Note, "title" | "body">>) => {
    const current = activeNoteRef.current;
    if (!current) return;
    const next = { ...current, ...patch };
    activeNoteRef.current = next;
    setActiveNoteState(next);
    dirtyRef.current = true;
    setSaveState("unsaved");
    setNoteError("");
    setNotes((existing) =>
      existing.map((summary) =>
        summary.id === next.id
          ? { ...summary, title: next.title, preview: notePreview(next.body) }
          : summary,
      ),
    );
    scheduleSave();
  };

  persistRef.current = async () => {
    if (saveTimerRef.current !== null) {
      window.clearTimeout(saveTimerRef.current);
      saveTimerRef.current = null;
    }

    if (savePromiseRef.current) {
      const previousSucceeded = await savePromiseRef.current;
      if (!previousSucceeded) return false;
      return dirtyRef.current ? persistRef.current() : true;
    }

    const draft = activeNoteRef.current;
    if (!draft || !dirtyRef.current) return true;

    const snapshot = { ...draft };
    dirtyRef.current = false;
    if (mountedRef.current) setSaveState("saving");

    const request = invoke<Note>("save_note", {
      id: snapshot.id,
      title: snapshot.title,
      body: snapshot.body,
      baseRevision: snapshot.revision,
    })
      .then((saved) => {
        const current = activeNoteRef.current;
        if (current?.id === snapshot.id) {
          const merged: Note = {
            ...current,
            created_at: saved.created_at,
            updated_at: saved.updated_at,
            revision: saved.revision,
          };
          activeNoteRef.current = merged;
          if (mountedRef.current) setActiveNoteState(merged);
          if (mountedRef.current) {
            setNotes((existing) =>
              sortNotes([
                noteSummary(merged),
                ...existing.filter((summary) => summary.id !== merged.id),
              ]),
            );
          }
        }
        if (mountedRef.current) setSaveState(dirtyRef.current ? "unsaved" : "saved");
        return true;
      })
      .catch((error) => {
        if (activeNoteRef.current?.id === snapshot.id) dirtyRef.current = true;
        if (mountedRef.current) {
          setSaveState("error");
          setNoteError(String(error));
        }
        return false;
      })
      .finally(() => {
        savePromiseRef.current = null;
      });

    savePromiseRef.current = request;
    const succeeded = await request;
    if (succeeded && dirtyRef.current && activeNoteRef.current?.id === snapshot.id) {
      return persistRef.current();
    }
    return succeeded;
  };

  const openNote = async (id: string) => {
    if (id === activeNoteRef.current?.id) {
      setSelectedId(id);
      setDetailOpen(true);
      window.requestAnimationFrame(() => bodyRef.current?.focus());
      return;
    }

    if (!(await persistRef.current())) return;
    const previousId = activeNoteRef.current?.id ?? null;
    const requestId = ++selectionRequestRef.current;
    setSelectedId(id);
    setNoteLoading(true);
    setNoteError("");
    setConfirmDelete(false);
    try {
      const note = await invoke<Note>("read_note", { id });
      if (!mountedRef.current || requestId !== selectionRequestRef.current) return;
      dirtyRef.current = false;
      setActiveNote(note);
      setDictationState("idle");
      setSaveState("saved");
      setDetailOpen(true);
      window.requestAnimationFrame(() => bodyRef.current?.focus());
    } catch (error) {
      if (!mountedRef.current || requestId !== selectionRequestRef.current) return;
      setSelectedId(previousId);
      setNoteError(String(error));
    } finally {
      if (mountedRef.current && requestId === selectionRequestRef.current) setNoteLoading(false);
    }
  };

  createRef.current = async () => {
    if (listLoading || creatingRef.current || !(await persistRef.current())) return;
    creatingRef.current = true;
    setCreating(true);
    setNoteError("");
    setConfirmDelete(false);
    try {
      const note = await invoke<Note>("create_note", { title: "", body: "" });
      if (!mountedRef.current) return;
      dirtyRef.current = false;
      setActiveNote(note);
      setDictationState("idle");
      setSelectedId(note.id);
      setNotes((existing) =>
        sortNotes([noteSummary(note), ...existing.filter((item) => item.id !== note.id)]),
      );
      setSaveState("saved");
      setDetailOpen(true);
      window.requestAnimationFrame(() => bodyRef.current?.focus());
    } catch (error) {
      if (mountedRef.current) setNoteError(String(error));
    } finally {
      creatingRef.current = false;
      if (mountedRef.current) setCreating(false);
    }
  };

  const deleteActiveNote = async () => {
    const note = activeNoteRef.current;
    if (!note || deletingRef.current) return;
    if (saveTimerRef.current !== null) {
      window.clearTimeout(saveTimerRef.current);
      saveTimerRef.current = null;
    }
    dirtyRef.current = false;
    if (savePromiseRef.current) await savePromiseRef.current;
    deletingRef.current = true;
    setDeleting(true);
    setNoteError("");
    try {
      await invoke("delete_note", { id: note.id });
      if (!mountedRef.current) return;
      const remaining = notes.filter((item) => item.id !== note.id);
      setNotes(remaining);
      setActiveNote(null);
      setDictationState("idle");
      dirtyRef.current = false;
      setSelectedId(null);
      setConfirmDelete(false);
      setDetailOpen(false);
      if (remaining[0]) {
        void openNote(remaining[0].id);
      } else {
        window.requestAnimationFrame(() => newButtonRef.current?.focus());
      }
    } catch (error) {
      if (mountedRef.current) setNoteError(String(error));
    } finally {
      deletingRef.current = false;
      if (mountedRef.current) setDeleting(false);
    }
  };

  dictationRef.current = (payload) => {
    const note = activeNoteRef.current;
    if (!note || payload.note_id !== note.id) return;
    setDictationState("idle");
    const textarea = bodyRef.current;
    const start = textarea?.selectionStart ?? note.body.length;
    const end = textarea?.selectionEnd ?? start;
    const inserted = insertNoteDictation(note.body, payload.text, start, end);
    if (inserted.body === note.body) return;
    pendingCursorRef.current = { noteId: note.id, cursor: inserted.cursor };
    updateDraft({ body: inserted.body });
  };

  useEffect(() => {
    mountedRef.current = true;
    let cancelled = false;
    invoke<NoteSummary[]>("list_notes")
      .then(async (items) => {
        if (cancelled) return;
        const ordered = sortNotes(items);
        setNotes(ordered);
        if (!ordered[0]) return;
        setSelectedId(ordered[0].id);
        setNoteLoading(true);
        const note = await invoke<Note>("read_note", { id: ordered[0].id });
        if (cancelled) return;
        setActiveNote(note);
        setDictationState("idle");
        setSaveState("saved");
      })
      .catch((error) => {
        if (!cancelled) setNoteError(String(error));
      })
      .finally(() => {
        if (!cancelled) {
          setListLoading(false);
          setNoteLoading(false);
        }
      });

    const unlisteners = [
      listen<NoteEventPayload>("localflow://note-dictation", (event) => {
        dictationRef.current(event.payload);
      }),
      listen<NoteEventPayload>("localflow://note-error", (event) => {
        if (event.payload.note_id !== activeNoteRef.current?.id) return;
        setDictationState("idle");
        setNoteError(event.payload.text);
      }),
      listen<NoteDictationStatePayload>("localflow://note-dictation-state", (event) => {
        if (event.payload.note_id !== activeNoteRef.current?.id) return;
        setDictationState(event.payload.state);
        if (event.payload.state !== "idle") setNoteError("");
      }),
    ];

    const flushOnBlur = () => void persistRef.current();
    const flushWhenHidden = () => {
      if (document.visibilityState === "hidden") void persistRef.current();
    };
    window.addEventListener("blur", flushOnBlur);
    document.addEventListener("visibilitychange", flushWhenHidden);

    return () => {
      cancelled = true;
      mountedRef.current = false;
      if (saveTimerRef.current !== null) window.clearTimeout(saveTimerRef.current);
      const noteId = activeNoteRef.current?.id;
      if (noteId) invoke("set_note_field_active", { noteId, active: false }).catch(() => undefined);
      void persistRef.current();
      window.removeEventListener("blur", flushOnBlur);
      document.removeEventListener("visibilitychange", flushWhenHidden);
      unlisteners.forEach((promise) => promise.then((unlisten) => unlisten()));
    };
  }, []);

  useEffect(() => {
    const pending = pendingCursorRef.current;
    if (!pending || pending.noteId !== activeNote?.id) return;
    pendingCursorRef.current = null;
    bodyRef.current?.focus();
    bodyRef.current?.setSelectionRange(pending.cursor, pending.cursor);
  }, [activeNote?.body, activeNote?.id]);

  useEffect(() => {
    if (!active) return;
    const handleKeyboard = (event: KeyboardEvent) => {
      if (!event.metaKey || event.ctrlKey || event.altKey) return;
      if (event.key.toLowerCase() === "n") {
        event.preventDefault();
        void createRef.current();
      } else if (event.key.toLowerCase() === "f") {
        event.preventDefault();
        searchRef.current?.focus();
        searchRef.current?.select();
      }
    };
    window.addEventListener("keydown", handleKeyboard);
    return () => window.removeEventListener("keydown", handleKeyboard);
  }, [active]);

  useEffect(() => {
    if (active) return;
    setConfirmDelete(false);
    setDictationState("idle");
    const noteId = activeNoteRef.current?.id;
    if (noteId) invoke("set_note_field_active", { noteId, active: false }).catch(() => undefined);
    void persistRef.current();
  }, [active]);

  useEffect(() => {
    if (!active || !createRequested || listLoading) return;
    onCreateHandled();
    void createRef.current();
  }, [active, createRequested, listLoading, onCreateHandled]);

  const filteredNotes = useMemo(() => {
    const query = searchQuery.trim().toLocaleLowerCase();
    if (!query) return notes;
    return notes.filter((note) =>
      `${note.title} ${note.preview}`.toLocaleLowerCase().includes(query),
    );
  }, [notes, searchQuery]);

  const wordCount = activeNote?.body.trim()
    ? activeNote.body.trim().split(/\s+/).length
    : 0;
  const saveLabel =
    saveState === "saving"
      ? "Saving…"
      : saveState === "unsaved"
        ? "Unsaved changes"
        : saveState === "error"
          ? "Not saved"
          : "Saved locally";
  const footerStatus =
    dictationState === "listening"
      ? "Listening…"
      : dictationState === "transcribing"
        ? "Transcribing…"
        : saveLabel;

  return (
    <section
      className={`settingsPage notesPage ${detailOpen ? "detailOpen" : ""}`}
      aria-labelledby="notes-heading"
      hidden={!active}
    >
      <header className="notesToolbar">
        <div className="notesHeading">
          <h1 id="notes-heading">Notes</h1>
          <p>Private notes stored on this Mac.</p>
        </div>
        <div className="noteSearch">
          <Search size={15} aria-hidden="true" />
          <label className="srOnly" htmlFor="note-search">Search notes</label>
          <input
            id="note-search"
            ref={searchRef}
            type="search"
            aria-keyshortcuts="Meta+F"
            value={searchQuery}
            onChange={(event) => setSearchQuery(event.target.value)}
            placeholder="Search notes"
          />
          {searchQuery && (
            <button type="button" aria-label="Clear note search" onClick={() => setSearchQuery("")}>
              <X size={13} />
            </button>
          )}
        </div>
        <button
          ref={newButtonRef}
          className="primaryButton notesNewButton"
          type="button"
          aria-keyshortcuts="Meta+N"
          title="New note (Command-N)"
          disabled={creating}
          onClick={() => void createRef.current()}
        >
          <Plus size={15} aria-hidden="true" />
          {creating ? "Creating…" : "New note"}
        </button>
      </header>

      <div className="notesWorkspace">
        <aside className="noteListPane" aria-label="Notes list">
          <div className="noteListMeta">
            <span>{searchQuery ? `${filteredNotes.length} found` : `${notes.length} ${notes.length === 1 ? "note" : "notes"}`}</span>
            <kbd>⌘F</kbd>
          </div>
          {listLoading ? (
            <div className="notesPaneMessage" role="status">Loading notes…</div>
          ) : filteredNotes.length ? (
            <ul className="noteList">
              {filteredNotes.map((note) => (
                <li key={note.id}>
                  <button
                    type="button"
                    className="noteListRow"
                    aria-current={selectedId === note.id ? "true" : undefined}
                    aria-label={`${displayNoteTitle(note)}, updated ${formatHistoryTime(note.updated_at)}`}
                    onClick={() => void openNote(note.id)}
                  >
                    <strong>{displayNoteTitle(note)}</strong>
                    <span>{note.preview || "Empty note"}</span>
                    <time>{formatHistoryTime(note.updated_at)}</time>
                  </button>
                </li>
              ))}
            </ul>
          ) : (
            <div className="notesPaneMessage">
              <NotebookPen size={18} aria-hidden="true" />
              <strong>{searchQuery ? "No matching notes" : "No notes yet"}</strong>
              <span>{searchQuery ? "Try a different search." : "Create a note and dictate directly into it."}</span>
            </div>
          )}
        </aside>

        <section className="noteEditorPane" aria-label="Note editor">
          {noteLoading ? (
            <div className="noteEditorMessage" role="status">Opening note…</div>
          ) : activeNote ? (
            <>
              <header className="noteEditorHeader">
                <button
                  className="noteBackButton"
                  type="button"
                  aria-label="Back to notes list"
                  onClick={() => setDetailOpen(false)}
                >
                  <ArrowLeft size={16} />
                </button>
                <input
                  className="noteTitleInput"
                  type="text"
                  aria-label="Note title"
                  value={activeNote.title}
                  placeholder="Untitled note"
                  onChange={(event) => updateDraft({ title: event.target.value })}
                  onBlur={() => void persistRef.current()}
                />
                {confirmDelete ? (
                  <div className="noteDeleteConfirm" role="group" aria-label="Confirm note deletion">
                    <button className="textButton" type="button" onClick={() => setConfirmDelete(false)}>Cancel</button>
                    <button className="dangerButton" type="button" disabled={deleting} onClick={() => void deleteActiveNote()}>{deleting ? "Deleting…" : "Delete"}</button>
                  </div>
                ) : (
                  <button
                    className="noteDeleteButton"
                    type="button"
                    aria-label={`Delete ${displayNoteTitle(activeNote)}`}
                    title="Delete note"
                    onClick={() => setConfirmDelete(true)}
                  >
                    <Trash2 size={15} />
                  </button>
                )}
              </header>
              <textarea
                ref={bodyRef}
                className="noteBody"
                aria-label="Note text"
                value={activeNote.body}
                onChange={(event) => updateDraft({ body: event.target.value })}
                onFocus={() => invoke("set_note_field_active", { noteId: activeNote.id, active: true }).catch(() => undefined)}
                onBlur={() => {
                  invoke("set_note_field_active", { noteId: activeNote.id, active: false }).catch(() => undefined);
                  void persistRef.current();
                }}
                onKeyDown={(event) => {
                  if (matchesFallbackShortcut(event, settings.dictation_hotkey)) {
                    event.preventDefault();
                    void persistRef.current();
                  }
                }}
                placeholder={`Start writing, or hold ${dictationShortcutLabel(settings)} to dictate…`}
                spellCheck
              />
              <footer className="noteEditorFooter">
                <span>{wordCount} {wordCount === 1 ? "word" : "words"}</span>
                {noteError ? <span className="noteSaveError" role="alert">{noteError}</span> : <span />}
                <span
                  className={`noteSaveStatus ${dictationState !== "idle" ? "dictating" : saveState}`}
                  role="status"
                  aria-live="polite"
                >
                  {footerStatus}
                </span>
              </footer>
            </>
          ) : (
            <div className="noteEditorMessage">
              <NotebookPen size={22} aria-hidden="true" />
              <strong>Select a note</strong>
              <span>Choose a note from the list or create a new one.</span>
              {noteError && <span className="noteSaveError" role="alert">{noteError}</span>}
            </div>
          )}
        </section>
      </div>
    </section>
  );
}

function IdleQuickActions({
  idle,
  needsPermission,
}: {
  idle: boolean;
  needsPermission: boolean;
}) {
  const [expanded, setExpanded] = useState(false);
  const [holding, setHolding] = useState(false);
  const collapseTimer = useRef<number | null>(null);
  const activePointer = useRef<number | null>(null);
  const keyboardHolding = useRef(false);
  const holdingRef = useRef(false);
  const expandedRef = useRef(false);
  const openingUntil = useRef(0);
  const rootRef = useRef<HTMLDivElement>(null);

  const clearCollapseTimer = () => {
    if (collapseTimer.current !== null) window.clearTimeout(collapseTimer.current);
    collapseTimer.current = null;
  };

  const openActions = () => {
    if (!idle) return;
    clearCollapseTimer();
    if (expandedRef.current) return;
    expandedRef.current = true;
    openingUntil.current = window.performance.now() + 450;
    setExpanded(true);
    invoke("expand_bubble").catch((error) => {
      console.error("Could not expand LocalFlow quick actions", error);
      expandedRef.current = false;
      openingUntil.current = 0;
      setExpanded(false);
    });
  };

  const collapseActions = (resize = true) => {
    clearCollapseTimer();
    expandedRef.current = false;
    openingUntil.current = 0;
    setExpanded(false);
    if (resize) invoke("collapse_bubble").catch(() => undefined);
  };

  const scheduleCollapse = () => {
    clearCollapseTimer();
    if (!idle || holdingRef.current) return;
    const transitionGrace = openingUntil.current - window.performance.now() + 350;
    const delay = Math.max(700, transitionGrace);
    collapseTimer.current = window.setTimeout(() => {
      collapseTimer.current = null;
      if (holdingRef.current) return;
      const root = rootRef.current;
      if (root?.matches(":hover") || root?.contains(document.activeElement)) return;
      collapseActions();
    }, delay);
  };

  const beginHolding = () => {
    if (holdingRef.current) return;
    clearCollapseTimer();
    holdingRef.current = true;
    setHolding(true);
    invoke("begin_overlay_dictation").catch(() => {
      holdingRef.current = false;
      setHolding(false);
      scheduleCollapse();
    });
  };

  const endHolding = () => {
    if (!holdingRef.current) return;
    holdingRef.current = false;
    setHolding(false);
    invoke("end_overlay_dictation").catch(() => undefined);
  };

  const finishPointerHold = (event: React.PointerEvent<HTMLButtonElement>) => {
    if (activePointer.current !== event.pointerId) return;
    activePointer.current = null;
    if (event.currentTarget.hasPointerCapture(event.pointerId)) {
      event.currentTarget.releasePointerCapture(event.pointerId);
    }
    endHolding();
  };

  useEffect(() => {
    if (idle) return;
    clearCollapseTimer();
    expandedRef.current = false;
    openingUntil.current = 0;
    setExpanded(false);
  }, [idle]);

  useEffect(() => () => clearCollapseTimer(), []);

  const openDestination = (command: "open_new_note" | "open_general_settings") => {
    collapseActions(false);
    invoke(command).catch(() => undefined);
  };

  return (
    <div
      ref={rootRef}
      className={`idleQuickActions ${idle ? "isIdle" : "isBusy"} ${expanded ? "isExpanded" : ""}`}
      onPointerEnter={openActions}
      onPointerMove={openActions}
      onPointerLeave={scheduleCollapse}
      onFocusCapture={openActions}
      onBlurCapture={(event) => {
        if (!event.currentTarget.contains(event.relatedTarget as Node | null)) scheduleCollapse();
      }}
    >
      <div className="idleActionPanel" role="group" aria-label="LocalFlow quick actions">
        <button
          className="quickActionButton dictateAction"
          type="button"
          aria-label="Hold to dictate"
          aria-pressed={holding}
          onPointerDown={(event) => {
            if (event.button !== 0 || activePointer.current !== null) return;
            event.preventDefault();
            activePointer.current = event.pointerId;
            event.currentTarget.setPointerCapture(event.pointerId);
            beginHolding();
          }}
          onPointerUp={finishPointerHold}
          onPointerCancel={finishPointerHold}
          onLostPointerCapture={finishPointerHold}
          onKeyDown={(event) => {
            if (!event.repeat && !keyboardHolding.current && (event.key === " " || event.key === "Enter")) {
              event.preventDefault();
              keyboardHolding.current = true;
              beginHolding();
            }
          }}
          onKeyUp={(event) => {
            if (keyboardHolding.current && (event.key === " " || event.key === "Enter")) {
              event.preventDefault();
              keyboardHolding.current = false;
              endHolding();
            }
          }}
          onBlur={() => {
            if (keyboardHolding.current) {
              keyboardHolding.current = false;
              endHolding();
            }
          }}
          onClick={(event) => event.preventDefault()}
        >
          <Mic size={15} aria-hidden="true" />
          <span>{holding ? "Listening…" : "Hold to dictate"}</span>
        </button>

        <div className="quickActionRight">
          <button
            className="quickActionButton"
            type="button"
            onClick={() => openDestination("open_new_note")}
          >
            <NotebookPen size={15} aria-hidden="true" />
            <span>New note</span>
          </button>
          <button
            className="quickIconButton"
            type="button"
            title="Open LocalFlow settings"
            aria-label="Open LocalFlow settings"
            onClick={() => openDestination("open_general_settings")}
          >
            <Settings size={16} aria-hidden="true" />
          </button>
        </div>
      </div>

      <button
        className={`idleActionAnchor ${needsPermission ? "needsPermission" : ""}`}
        type="button"
        title="Open LocalFlow settings"
        aria-label="Open LocalFlow settings"
        onClick={() => openDestination("open_general_settings")}
      >
        <span className="idleAnchorBar" aria-hidden="true" />
        <span className="idleAnchorMark" aria-hidden="true"><LocalFlowMark size={15} /></span>
      </button>
    </div>
  );
}

function App() {
  const surface = new URLSearchParams(window.location.search).get("surface");
  const isOverlayWindow = surface ? surface === "overlay" : getCurrentWindow().label === "main";
  const [view, setView] = useState<ViewMode>(isOverlayWindow ? "bubble" : "diagnostics");
  const [status, setStatus] = useState<StatusPayload>(idlePayload);
  const [settingsPage, setSettingsPage] = useState<SettingsPage>("dictation");
  const [partial, setPartial] = useState("");
  const [rawFinal, setRawFinal] = useState("");
  const [settings, setSettings] = useState<AppSettings>(defaultSettings);
  const [permissions, setPermissions] = useState<PermissionStatus>(defaultPermissions);
  const [launchAtLogin, setLaunchAtLogin] = useState(false);
  const [diagnostics, setDiagnostics] = useState<DiagnosticsPayload | null>(null);
  const [transcriptHistory, setTranscriptHistory] = useState<TranscriptHistoryEntry[]>([]);
  const [historyLoading, setHistoryLoading] = useState(false);
  const [learnedTerms, setLearnedTerms] = useState<LearnedTerm[]>([]);
  const [testText, setTestText] = useState("");
  const [testError, setTestError] = useState("");
  const [audioLevel, setAudioLevel] = useState(0);
  const [panelClosing, setPanelClosing] = useState(false);
  const [shortcutError, setShortcutError] = useState("");
  const [noteCreateRequested, setNoteCreateRequested] = useState(false);
  const [notesVisited, setNotesVisited] = useState(false);
  const audioTarget = useRef(0);
  const settingsPageRef = useRef<SettingsPage>("dictation");
  const historyLoadedRef = useRef(false);
  const historyRequestRef = useRef<Promise<void> | null>(null);

  const refreshSnapshot = () =>
    invoke<AppSnapshot>("get_app_snapshot").then((snapshot) => {
      setSettings(snapshot.settings);
      setPermissions(snapshot.permissions);
      setLaunchAtLogin(snapshot.settings.launch_at_login);
      if (!isOverlayWindow && !snapshot.settings.onboarding_completed) setView("onboarding");
    });

  const refreshDiagnostics = () =>
    invoke<DiagnosticsPayload>("read_diagnostics").then((payload) => {
      setDiagnostics(payload);
      setSettings(payload.settings);
      setPermissions(payload.permissions);
    });

  const refreshHistory = () => {
    if (isOverlayWindow) return Promise.resolve();
    if (historyRequestRef.current) return historyRequestRef.current;
    setHistoryLoading(true);
    const request = invoke<TranscriptHistoryEntry[]>("read_transcript_history", { limit: 30 })
      .then((entries) => {
        historyLoadedRef.current = true;
        setTranscriptHistory(entries.slice(0, 30));
      })
      .finally(() => {
        historyRequestRef.current = null;
        setHistoryLoading(false);
      });
    historyRequestRef.current = request;
    return request;
  };

  const refreshAdaptiveVocabulary = () => {
    if (isOverlayWindow) return Promise.resolve();
    return invoke<AdaptiveVocabularyPayload>("read_adaptive_vocabulary").then((payload) => {
      setLearnedTerms(payload.learned_terms);
    });
  };

  const openSettingsPage = (page: SettingsPage) => {
    settingsPageRef.current = page;
    setSettingsPage(page);
    if (page === "notes") setNotesVisited(true);
    if ((page === "dictation" || page === "history") && !historyLoadedRef.current) {
      refreshHistory().catch(() => undefined);
    }
    if (page === "vocabulary") refreshAdaptiveVocabulary().catch(() => undefined);
    if (page === "diagnostics") refreshDiagnostics().catch(() => undefined);
  };

  const appendTestDictation = (text: string) => {
    const nextText = text.trim();
    if (!nextText) return;
    setTestError("");
    setTestText((current) => {
      if (!current || /\s$/.test(current)) return `${current}${nextText}`;
      return `${current} ${nextText}`;
    });
  };

  const setTestFieldActive = (active: boolean) => {
    invoke("set_test_field_active", { active }).catch(() => undefined);
  };

  const handleTestFieldKeyDown = (event: React.KeyboardEvent<HTMLTextAreaElement>) => {
    if (matchesFallbackShortcut(event, settings.dictation_hotkey)) {
      event.preventDefault();
    }
  };

  useEffect(() => {
    const unlisteners = [
      listen<StatusPayload>("localflow://status", (event) => {
        if (!isOverlayWindow) return;
        setStatus(event.payload);
        if (event.payload.state === "recording" && !event.payload.transcript) {
          setPartial("");
          setRawFinal("");
        }
        if (event.payload.transcript) {
          setPartial(event.payload.transcript);
        }
      }),
      listen<{ text: string }>("localflow://partial", (event) => {
        if (!isOverlayWindow) return;
        setPartial(event.payload.text);
      }),
      listen<FinalTranscriptPayload>("localflow://final", (event) => {
        if (isOverlayWindow) {
          setPartial(event.payload.text);
          setRawFinal(event.payload.raw_text);
        }
      }),
      listen<TranscriptHistoryEntry>("localflow://history-appended", (event) => {
        if (isOverlayWindow) return;
        setTranscriptHistory((current) =>
          [
            event.payload,
            ...current.filter(
              (entry) =>
                entry.timestamp !== event.payload.timestamp || entry.text !== event.payload.text,
            ),
          ].slice(0, 30),
        );
      }),
      listen<{ text: string }>("localflow://test-dictation", (event) => {
        if (!isOverlayWindow) appendTestDictation(event.payload.text);
      }),
      listen<{ text: string }>("localflow://test-error", (event) => {
        if (!isOverlayWindow) setTestError(event.payload.text);
      }),
      listen<{ level: number }>("localflow://audio-level", (event) => {
        if (!isOverlayWindow) return;
        audioTarget.current = Math.max(0, Math.min(1, event.payload.level));
      }),
      listen<ViewMode>("localflow://view", (event) => {
        if (isOverlayWindow) {
          setView("bubble");
        } else if (event.payload !== "bubble") {
          setPanelClosing(false);
          setView(event.payload);
          if (event.payload === "diagnostics") {
            const page = settingsPageRef.current;
            if (page === "dictation" || page === "history") {
              if (!historyLoadedRef.current) refreshHistory().catch(() => undefined);
            } else if (page === "vocabulary") {
              refreshAdaptiveVocabulary().catch(() => undefined);
            } else if (page === "diagnostics") {
              refreshDiagnostics().catch(() => undefined);
            }
          }
        }
      }),
      listen<SettingsPage>("localflow://open-settings-page", (event) => {
        if (isOverlayWindow) return;
        const page = event.payload;
        if (!["dictation", "notes", "history", "vocabulary", "diagnostics"].includes(page)) return;
        openSettingsPage(page);
        if (page === "notes") setNoteCreateRequested(true);
      }),
      listen<AppSettings>("localflow://settings", (event) => {
        setSettings(event.payload);
        setLaunchAtLogin(event.payload.launch_at_login);
      }),
      listen<AdaptiveVocabularyPayload>("localflow://adaptive-vocabulary", (event) => {
        if (!isOverlayWindow) setLearnedTerms(event.payload.learned_terms);
      }),
    ];

    refreshSnapshot().catch(() => {
      setStatus({
        state: "error",
        message: "Could not load LocalFlow settings.",
      });
    });
    return () => {
      if (!isOverlayWindow) setTestFieldActive(false);
      unlisteners.forEach((promise) => {
        promise.then((unlisten) => unlisten());
      });
    };
  }, []);

  useEffect(() => {
    const isTransient = ["copied", "error"].includes(status.state);
    if (isTransient && isOverlayWindow) {
      const delay = status.state === "copied" ? 3200 : 4200;
      const timer = window.setTimeout(() => {
        setStatus(idlePayload);
        setPartial("");
        setRawFinal("");
        invoke("collapse_bubble").catch(() => undefined);
      }, delay);
      return () => window.clearTimeout(timer);
    }
  }, [isOverlayWindow, status.state]);

  useEffect(() => {
    if (status.state !== "recording") {
      audioTarget.current = 0;
      setAudioLevel(0);
      return;
    }

    let frame = 0;
    const animateAudio = () => {
      setAudioLevel((current) => {
        const next = current + (audioTarget.current - current) * 0.34;
        return Math.abs(next - audioTarget.current) < 0.008 ? audioTarget.current : next;
      });
      frame = window.requestAnimationFrame(animateAudio);
    };
    frame = window.requestAnimationFrame(animateAudio);
    return () => window.cancelAnimationFrame(frame);
  }, [status.state]);

  useEffect(() => {
    if (isOverlayWindow) return;

    let timer: number | null = null;
    const refreshPermissions = () => {
      invoke<PermissionStatus>("check_permissions")
        .then((next) => {
          setPermissions((current) =>
            current.microphone === next.microphone &&
            current.accessibility === next.accessibility &&
            current.input_monitoring === next.input_monitoring
              ? current
              : next,
          );
        })
        .catch(() => undefined);
    };

    const stopPolling = () => {
      if (timer !== null) window.clearInterval(timer);
      timer = null;
    };
    const startPolling = () => {
      stopPolling();
      refreshPermissions();
      if (view === "onboarding" || !permissions.accessibility) {
        timer = window.setInterval(refreshPermissions, 2000);
      }
    };
    const handleBlur = () => stopPolling();

    if (document.hasFocus()) startPolling();
    window.addEventListener("focus", startPolling);
    window.addEventListener("blur", handleBlur);
    return () => {
      stopPolling();
      window.removeEventListener("focus", startPolling);
      window.removeEventListener("blur", handleBlur);
    };
  }, [isOverlayWindow, permissions.accessibility, view]);

  useEffect(() => {
    if (view === "diagnostics") {
      window.requestAnimationFrame(() => {
        document.querySelector<HTMLElement>(".settingsContent")?.scrollTo({ top: 0 });
      });
    }
  }, [settingsPage, view]);

  const primaryText = useMemo(() => {
    if (partial.trim()) return partial;
    if (status.state === "recording") return "Listening…";
    if (status.state === "transcribing") return "Transcribing…";
    if (status.state === "inserting") return "Inserting text…";
    return status.message || idlePayload.message || "";
  }, [partial, status.message, status.state]);

  const startDragging = (event: React.MouseEvent<HTMLElement>) => {
    if (event.button !== 0 || (event.target as HTMLElement).closest("button")) return;
    getCurrentWindow().startDragging().catch(() => undefined);
  };

  const closePanel = () => {
    if (panelClosing) return;
    setPanelClosing(true);
    invoke("close_panel").catch(() => setPanelClosing(false));
  };

  const historyRows = (entries: TranscriptHistoryEntry[], compact = false) => (
    <div className={`historyList ${compact ? "historyPreviewList" : ""}`}>
      {entries.map((entry, index) => (
        <div className="historyEntry" key={`${entry.timestamp}-${index}`}>
          <button
            className="historyRow"
            aria-label={`Copy dictation from ${formatHistoryTime(entry.timestamp)}`}
            onClick={() => invoke("copy_text", { text: entry.text })}
          >
            <span className="historyText">{entry.text}</span>
            <time className="historyTime">{formatHistoryTime(entry.timestamp)}</time>
            <Copy size={15} aria-hidden="true" />
          </button>
          {entry.raw_text && entry.raw_text !== entry.text && (
            <button
              className="rawTranscriptButton"
              title="Copy the unpolished transcript"
              aria-label={`Copy unpolished dictation from ${formatHistoryTime(entry.timestamp)}`}
              onClick={() => invoke("copy_text", { text: entry.raw_text })}
            >
              Raw
            </button>
          )}
        </div>
      ))}
    </div>
  );

  if (view === "onboarding") {
    const microphoneLabel =
      permissions.microphone === "granted"
        ? "Allowed"
        : permissions.microphone === "denied"
          ? "Blocked"
          : "Not requested";

    return (
      <main
        className={`panelShell ${panelClosing ? "closing" : ""}`}
      >
        <section className="panel onboardingPanel">
          <header className="productHeader" onMouseDown={startDragging}>
            <div className="brandLockup">
              <div className="brandMark"><LocalFlowMark size={26} /></div>
              <div><strong>LocalFlow</strong><span>Setup</span></div>
            </div>
            <button className="textButton" onClick={closePanel}>Not now</button>
          </header>

          <div className="onboardingContent">
            <section className="onboardingIntro">
              <span className="stepLabel">Setup · about one minute</span>
              <h1>Dictate anywhere on your Mac.</h1>
              <p>Hold the shortcut in any text field. Release when you finish and LocalFlow inserts the text.</p>
              <div className="shortcutStrip" aria-label={`Hold ${dictationShortcutLabel(settings)} to dictate`}>
                <Keyboard size={18} />
                <ShortcutKeys settings={settings} />
                <span>Hold to dictate</span>
              </div>
            </section>

            <section className="onboardingSection" aria-labelledby="access-heading">
              <div className="sectionHeader">
                <div><h2 id="access-heading">System access</h2><p>Required for recording and direct insertion.</p></div>
              </div>
              <div className="groupedList setupList">
                <div className="settingRow">
                  <Mic size={17} />
                  <span><strong>Microphone</strong><small>Used only while the shortcut is held.</small></span>
                  <Pill ok={permissions.microphone === "granted"}>{microphoneLabel}</Pill>
                </div>
                <div className="settingRow">
                  <ShieldCheck size={17} />
                  <span><strong>Accessibility</strong><small>Inserts the finished text into the active app.</small></span>
                  {permissions.accessibility ? (
                    <Pill ok>Allowed</Pill>
                  ) : (
                    <button className="secondaryButton" onClick={() => invoke("open_permission_settings")}>Open Settings</button>
                  )}
                </div>
                <label className="settingRow">
                  <Power size={17} />
                  <span><strong>Launch at login</strong><small>Keep the shortcut available after sign-in.</small></span>
                  <input
                    className="switch"
                    type="checkbox"
                    checked={launchAtLogin}
                    onChange={(event) => setLaunchAtLogin(event.target.checked)}
                  />
                </label>
              </div>
            </section>

            <section className="onboardingSection testSection" aria-labelledby="test-heading">
              <div className="sectionHeader">
                <div><h2 id="test-heading">Test dictation</h2><p>Focus the field, hold {dictationShortcutLabel(settings)}, then speak.</p></div>
              </div>
              <textarea
                value={testText}
                onChange={(event) => { setTestText(event.target.value); setTestError(""); }}
                onFocus={() => setTestFieldActive(true)}
                onBlur={() => setTestFieldActive(false)}
                onKeyDown={handleTestFieldKeyDown}
                placeholder="Your dictation will appear here."
              />
              {testError && <p className="inlineError" role="alert">{testError}</p>}
            </section>
          </div>

          <footer className="panelFooter">
            <div className="privacyNote"><LockKeyhole size={15} /><span>Speech processing runs locally on this Mac.</span></div>
            <button
              className="primaryButton"
              onClick={() =>
                invoke<AppSnapshot>("complete_onboarding", { launchAtLogin }).then((snapshot) => {
                  setSettings(snapshot.settings);
                  setPermissions(snapshot.permissions);
                  setView("bubble");
                })
              }
            >
              Finish setup
            </button>
          </footer>
        </section>
      </main>
    );
  }

  if (view === "diagnostics") {
    const data = diagnostics;
    const pageLabels: Record<SettingsPage, string> = {
      dictation: "General",
      notes: "Notes",
      history: "History",
      vocabulary: "Vocabulary",
      diagnostics: "Diagnostics",
    };

    return (
      <main
        className={`panelShell ${panelClosing ? "closing" : ""}`}
      >
        <section className="panel settingsPanel">
          <header className="productHeader" onMouseDown={startDragging}>
            <div className="brandLockup">
              <div className="brandMark"><LocalFlowMark size={26} /></div>
              <div><strong>LocalFlow</strong><span>{pageLabels[settingsPage]}</span></div>
            </div>
            <button className="iconButton" aria-label="Close settings" onClick={closePanel}><X size={16} /></button>
          </header>

          <div className="settingsFrame">
            <aside className="settingsSidebar" aria-label="Settings navigation">
              <nav>
                <span className="navLabel">Workspace</span>
                <button className="navItem" aria-current={settingsPage === "dictation" ? "page" : undefined} onClick={() => openSettingsPage("dictation")}><Keyboard size={16} /><span>General</span></button>
                <button className="navItem" aria-current={settingsPage === "notes" ? "page" : undefined} onClick={() => openSettingsPage("notes")}><NotebookPen size={16} /><span>Notes</span></button>
                <button className="navItem" aria-current={settingsPage === "history" ? "page" : undefined} onClick={() => openSettingsPage("history")}><FileText size={16} /><span>History</span></button>
                <button className="navItem" aria-current={settingsPage === "vocabulary" ? "page" : undefined} onClick={() => openSettingsPage("vocabulary")}><BookOpenText size={16} /><span>Vocabulary</span></button>
                <button className="navItem" aria-current={settingsPage === "diagnostics" ? "page" : undefined} onClick={() => openSettingsPage("diagnostics")}><Settings size={16} /><span>Diagnostics</span></button>
              </nav>
              <div className="sidebarStatus">
                <i className={permissions.accessibility ? "" : "attention"} />
                <span><strong>{permissions.accessibility ? "Ready" : "Setup required"}</strong><small>{dictationShortcutLabel(settings)}</small></span>
              </div>
            </aside>

            <div className={`settingsContent ${settingsPage === "notes" ? "notesContent" : ""}`}>
              {settingsPage === "dictation" && (
                <section className="settingsPage">
                  <header className="pageHeader"><h1>General</h1><p>Shortcut, startup, and local dictation behavior.</p></header>

                  <div className={`systemStatus ${permissions.accessibility ? "" : "needsAttention"}`}>
                    <div className="systemStatusMark">{permissions.accessibility ? <LocalFlowMark size={25} /> : <TriangleAlert size={20} />}</div>
                    <span>
                      <strong>{permissions.accessibility ? "LocalFlow is ready" : "Accessibility permission required"}</strong>
                      <small>{permissions.accessibility ? "Hold the shortcut in any text field and release to insert." : "Transcription works, but direct insertion is unavailable."}</small>
                    </span>
                    {!permissions.accessibility && <button className="secondaryButton" onClick={() => invoke("open_permission_settings")}>Open Settings</button>}
                    <ShortcutKeys settings={settings} />
                  </div>

                  <section className="contentSection">
                    <div className="sectionHeader"><div><h2>Preferences</h2></div></div>
                    <div className="groupedList">
                      <label className="settingRow">
                        <Keyboard size={17} />
                        <span><strong>Fallback shortcut</strong><small>Always available, including when Fn is unsupported.</small></span>
                        <select
                          className="shortcutSelect"
                          aria-label="Fallback dictation shortcut"
                          value={settings.dictation_hotkey}
                          onChange={(event) => {
                            setShortcutError("");
                            invoke<AppSnapshot>("set_dictation_hotkey", { hotkey: event.target.value })
                              .then((snapshot) => { setSettings(snapshot.settings); setPermissions(snapshot.permissions); })
                              .catch((error) => setShortcutError(String(error)));
                          }}
                        >
                          {fallbackShortcuts.map((shortcut) => (
                            <option value={shortcut.value} key={shortcut.value}>{shortcut.label}</option>
                          ))}
                        </select>
                      </label>
                      <label className="settingRow">
                        <Keyboard size={17} />
                        <span><strong>Hold Fn to dictate</strong><small>Fn combinations keep their normal macOS behavior.</small></span>
                        <input
                          className="switch"
                          type="checkbox"
                          checked={settings.fn_hold_to_talk}
                          onChange={(event) => {
                            setShortcutError("");
                            invoke<AppSnapshot>("set_fn_hold_to_talk", { enabled: event.target.checked })
                              .then((snapshot) => { setSettings(snapshot.settings); setPermissions(snapshot.permissions); })
                              .catch((error) => setShortcutError(String(error)));
                          }}
                        />
                      </label>
                      {settings.fn_hold_to_talk && (
                        <div className="shortcutHelp">
                          <span>For a clean Fn-only hold, set “Press fn key to” to “Do Nothing” in macOS Keyboard Settings.</span>
                          <button className="textButton" type="button" onClick={() => invoke("open_keyboard_settings")}>Open Keyboard Settings</button>
                        </div>
                      )}
                      {shortcutError && <div className="settingError" role="alert">{shortcutError}</div>}
                      <label className="settingRow">
                        <Power size={17} />
                        <span><strong>Launch at login</strong><small>Keep LocalFlow available after sign-in.</small></span>
                        <input
                          className="switch"
                          type="checkbox"
                          checked={settings.launch_at_login}
                          onChange={(event) =>
                            invoke<AppSnapshot>("set_launch_at_login", { enabled: event.target.checked })
                              .then((snapshot) => { setSettings(snapshot.settings); setPermissions(snapshot.permissions); })
                          }
                        />
                      </label>
                      <label className="settingRow">
                        <FileText size={17} />
                        <span><strong>Save dictation history</strong><small>Store finished transcripts on this Mac.</small></span>
                        <input
                          className="switch"
                          type="checkbox"
                          checked={settings.transcript_logging}
                          onChange={(event) =>
                            invoke<AppSnapshot>("set_transcript_logging", { enabled: event.target.checked })
                              .then((snapshot) => { setSettings(snapshot.settings); setPermissions(snapshot.permissions); })
                              .then(() => refreshHistory())
                          }
                        />
                      </label>
                      <label className="settingRow">
                        <Eye size={17} />
                        <span><strong>Live transcript preview</strong><small>Show changing words while you speak. Off keeps the final pass faster and calmer.</small></span>
                        <input
                          className="switch"
                          type="checkbox"
                          checked={settings.live_preview_enabled}
                          onChange={(event) =>
                            invoke<AppSnapshot>("set_live_preview", { enabled: event.target.checked })
                              .then((snapshot) => { setSettings(snapshot.settings); setPermissions(snapshot.permissions); })
                          }
                        />
                      </label>
                    </div>
                  </section>

                  <section className="contentSection testSection">
                    <div className="sectionHeader"><div><h2>Test dictation</h2><p>Focus the field and hold {dictationShortcutLabel(settings)}.</p></div></div>
                    <textarea
                      value={testText}
                      onChange={(event) => { setTestText(event.target.value); setTestError(""); }}
                      onFocus={() => setTestFieldActive(true)}
                      onBlur={() => setTestFieldActive(false)}
                      onKeyDown={handleTestFieldKeyDown}
                      placeholder="Your dictation will appear here."
                    />
                    {testError && <p className="inlineError" role="alert">{testError}</p>}
                  </section>

                  <section className="contentSection">
                    <div className="sectionHeader splitHeader">
                      <div><h2>Recent dictations</h2><p>{settings.transcript_logging ? "Saved locally on this Mac." : "History is currently off."}</p></div>
                      <button className="textButton" onClick={() => openSettingsPage("history")}>View history</button>
                    </div>
                    <div className="groupedList historyPreview">
                      {!settings.transcript_logging ? (
                        <div className="emptyRow">Enable history to keep future dictations.</div>
                      ) : historyLoading ? (
                        <div className="emptyRow" role="status">Loading dictations…</div>
                      ) : transcriptHistory.length ? (
                        historyRows(transcriptHistory.slice(0, 3), true)
                      ) : (
                        <div className="emptyRow">No dictations saved yet.</div>
                      )}
                    </div>
                  </section>

                  <div className="generalFooter">
                    <p className="localNote"><LockKeyhole size={14} />Audio and correction data stay on this Mac.</p>
                    <button className="textButton" onClick={() => invoke("open_onboarding")}>Run setup again</button>
                  </div>
                </section>
              )}

              {notesVisited && (
                <NotesPage
                  active={settingsPage === "notes"}
                  createRequested={noteCreateRequested}
                  onCreateHandled={() => setNoteCreateRequested(false)}
                  settings={settings}
                />
              )}

              {settingsPage === "history" && (
                <section className="settingsPage historyPage">
                  <header className="pageHeader"><h1>History</h1><p>Review and copy locally saved dictations.</p></header>
                  <div className="groupedList">
                    <label className="settingRow">
                      <FileText size={17} />
                      <span><strong>Save dictation history</strong><small>New transcripts are stored only on this Mac.</small></span>
                      <input
                        className="switch"
                        type="checkbox"
                        checked={settings.transcript_logging}
                        onChange={(event) =>
                          invoke<AppSnapshot>("set_transcript_logging", { enabled: event.target.checked })
                            .then((snapshot) => { setSettings(snapshot.settings); setPermissions(snapshot.permissions); })
                            .then(() => refreshHistory())
                        }
                      />
                    </label>
                    {settings.transcript_logging && (
                      <label className="settingRow retentionRow">
                        <span><strong>Delete history after</strong><small>Older transcripts are removed automatically.</small></span>
                        <div className="numberControl">
                          <input
                            type="number"
                            min={1}
                            max={3650}
                            value={settings.log_retention_days}
                            onChange={(event) =>
                              invoke<AppSnapshot>("set_log_retention_days", { days: Number(event.target.value) })
                                .then((snapshot) => { setSettings(snapshot.settings); setPermissions(snapshot.permissions); })
                            }
                          />
                          <span>days</span>
                        </div>
                      </label>
                    )}
                  </div>

                  <section className="contentSection historyResults">
                    <div className="sectionHeader"><div><h2>Recent dictations</h2><p>Click a row to copy its text.</p></div></div>
                    <div className="groupedList historyFullList">
                      {!settings.transcript_logging ? (
                        <div className="emptyState"><FileText size={20} /><span><strong>History is off</strong><small>Dictations are not being saved.</small></span><button className="secondaryButton" onClick={() => invoke<AppSnapshot>("set_transcript_logging", { enabled: true }).then((snapshot) => { setSettings(snapshot.settings); setPermissions(snapshot.permissions); }).then(() => refreshHistory())}>Enable history</button></div>
                      ) : historyLoading ? (
                        <div className="emptyState" role="status">Loading dictations…</div>
                      ) : transcriptHistory.length ? (
                        historyRows(transcriptHistory)
                      ) : (
                        <div className="emptyState"><FileText size={20} /><span><strong>No dictations saved yet</strong><small>New dictations will appear here.</small></span></div>
                      )}
                    </div>
                  </section>
                </section>
              )}

              {settingsPage === "vocabulary" && (
                <section className="settingsPage vocabularyPage">
                  <header className="pageHeader"><h1>Vocabulary</h1><p>Improve recognition for names, acronyms, and specialist terms.</p></header>

                  <section className="contentSection">
                    <div className="sectionHeader"><div><h2>Personal terms</h2><p>Separate terms with commas.</p></div></div>
                    <div className="fieldGroup">
                      <BookOpenText size={17} />
                      <input
                        className="vocabularyInput"
                        type="text"
                        aria-label="Personal vocabulary"
                        value={settings.dictation_hotwords}
                        placeholder="Product names, people, acronyms"
                        onChange={(event) => setSettings((current) => ({ ...current, dictation_hotwords: event.target.value }))}
                        onBlur={(event) =>
                          invoke<AppSnapshot>("set_dictation_hotwords", { hotwords: event.target.value })
                            .then((snapshot) => { setSettings(snapshot.settings); setPermissions(snapshot.permissions); })
                        }
                        onKeyDown={(event) => { if (event.key === "Enter") event.currentTarget.blur(); }}
                      />
                    </div>
                  </section>

                  <section className="contentSection">
                    <div className="sectionHeader"><div><h2>Learned terms</h2><p>Terms are added after you correct the same word twice.</p></div></div>
                    <div className="groupedList">
                      <label className="settingRow">
                        <ClipboardCheck size={17} />
                        <span><strong>Learn from corrections</strong><small>Repeated corrections improve future recognition. Everything stays on this Mac.</small></span>
                        <input
                          className="switch"
                          type="checkbox"
                          checked={settings.adaptive_learning_enabled}
                          onChange={(event) =>
                            invoke<AppSnapshot>("set_adaptive_learning", { enabled: event.target.checked })
                              .then((snapshot) => { setSettings(snapshot.settings); setPermissions(snapshot.permissions); })
                              .then(() => refreshAdaptiveVocabulary())
                          }
                        />
                      </label>
                      <div className="learnedTermList" aria-label="Automatically learned vocabulary">
                        {learnedTerms.length === 0 ? (
                          <div className="emptyRow">Terms appear here after the same correction is made twice.</div>
                        ) : learnedTerms.map((learned) => (
                          <div className="learnedTermRow" key={learned.term}>
                            <span><strong>{learned.term}</strong><small>{learned.confirmations} {learned.confirmations === 1 ? "correction" : "corrections"}</small></span>
                            <button className="removeButton" aria-label={`Remove ${learned.term}`} onClick={() => invoke("remove_learned_term", { term: learned.term }).then(() => refreshAdaptiveVocabulary())}><X size={14} />Remove</button>
                          </div>
                        ))}
                      </div>
                    </div>
                  </section>
                </section>
              )}

              {settingsPage === "diagnostics" && (
                <section className="settingsPage diagnosticsPage">
                  <header className="pageHeader splitHeader"><div><h1>Diagnostics</h1><p>Runtime status and local troubleshooting information.</p></div><button className="secondaryButton" onClick={refreshDiagnostics}>Refresh</button></header>

                  <section className="contentSection">
                    <div className="sectionHeader"><div><h2>System status</h2></div></div>
                    <div className="statusTable">
                      <div><span>Accessibility</span><Pill ok={permissions.accessibility}>{permissions.accessibility ? "Available" : "Required"}</Pill></div>
                      <div><span>Fn key listener</span><Pill ok={Boolean(data?.fn_listener_available)}>{data?.fn_listener_available ? "Available" : "Waiting for permission"}</Pill></div>
                      <div><span>Transcription worker</span><Pill ok={Boolean(data?.worker_exists)}>{data?.worker_exists ? "Available" : "Missing"}</Pill></div>
                      <div><span>Language model</span><Pill ok={Boolean(data?.model_exists)}>{data?.model_exists ? "Available" : "Missing"}</Pill></div>
                    </div>
                  </section>

                  <details className="technicalDetails">
                    <summary>Technical details</summary>
                    <div className="paths">
                      <code>{data?.python_path || "Loading Python path…"}</code>
                      <code>{data?.model_path || "Loading model path…"}</code>
                      <code>{data?.log_path || "Loading log path…"}</code>
                    </div>
                  </details>

                  <section className="contentSection">
                    <div className="sectionHeader"><div><h2>Application log</h2><p>Recent local diagnostic messages.</p></div></div>
                    <pre>{data?.logs || "No log entries."}</pre>
                  </section>
                </section>
              )}
            </div>
          </div>
        </section>
      </main>
    );
  }

  const isCompact = status.state === "idle";
  const showSettingsAction = ["copied", "error", "permission_needed"].includes(status.state);

  return (
    <main className={`shell ${isCompact ? "compact idle" : `${status.state} expanded`}`}>
      <IdleQuickActions idle={isCompact} needsPermission={!permissions.accessibility} />
      {!isCompact && <section className="flowPill" onMouseDown={startDragging}>
        <div className="statusSymbol" aria-hidden="true">{statusIcon(status.state)}</div>
        <div className="flowContent">
          <div className="flowHeadline">
            <span role="status" aria-live="polite">{status.state === "idle" ? "LocalFlow" : labelForState(status.state)}</span>
          </div>
          {status.state === "recording" ? (
            <div className="recordingBody">
              <div className="waveform" aria-hidden="true">
                {analyzerShape.map((shape, index) => {
                  const level = Math.max(0.18, Math.min(1, 0.18 + audioLevel * 2.4 * shape));
                  return (
                    <span
                      className="waveBar"
                      key={index}
                      style={{ transform: `scaleY(${level})`, opacity: 0.45 + level * 0.55 }}
                    />
                  );
                })}
              </div>
              <span className="liveWords">
                {settings.live_preview_enabled
                  ? partial.trim() || "Waiting for speech…"
                  : "Final text appears when you release"}
              </span>
            </div>
          ) : status.state === "transcribing" || status.state === "inserting" ? (
            <div className="processingLine">
              <span />
              <span />
              <span />
              <em>{primaryText}</em>
            </div>
          ) : (
            <div className="flowMessage">
              {primaryText}
            </div>
          )}
        </div>
        {status.state === "recording" && <span className="releaseHint">Release to insert</span>}
        {showSettingsAction && (
          <button
            className="pillIconButton"
            title="Open LocalFlow settings"
            aria-label="Open LocalFlow settings"
            onClick={() => invoke("open_general_settings")}
          >
            <Settings size={17} />
          </button>
        )}
        {rawFinal && partial && rawFinal !== partial && (
          <button
            className="pillRawButton"
            title="Copy unpolished transcript"
            aria-label="Copy unpolished transcript"
            onClick={() => invoke("copy_text", { text: rawFinal })}
          >
            Raw
          </button>
        )}
        {(status.state === "copied" || status.state === "error" || status.state === "permission_needed") &&
          partial && (
            <button
              className="pillCopyButton"
              title="Copy transcript"
              aria-label="Copy transcript"
              onClick={() => invoke("copy_text", { text: partial })}
            >
              <Copy size={17} />
            </button>
          )}
      </section>}
    </main>
  );
}

ReactDOM.createRoot(document.getElementById("root")!).render(
  <React.StrictMode>
    <App />
  </React.StrictMode>,
);
