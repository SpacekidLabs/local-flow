import React, { useEffect, useMemo, useRef, useState } from "react";
import ReactDOM from "react-dom/client";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { getCurrentWindow } from "@tauri-apps/api/window";
import {
  BookOpenText,
  Check,
  ClipboardCheck,
  Copy,
  FileText,
  Keyboard,
  LockKeyhole,
  Mic,
  Power,
  Settings,
  ShieldCheck,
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
type SettingsPage = "dictation" | "history" | "vocabulary" | "diagnostics";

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
};

type TranscriptHistoryEntry = {
  timestamp: number;
  text: string;
};

type LearnedTerm = {
  term: string;
  confirmations: number;
};

type AdaptiveVocabularyPayload = {
  learned_terms: LearnedTerm[];
};

const idlePayload: StatusPayload = {
  state: "idle",
  message: "Hold Option + Space",
};

const defaultSettings: AppSettings = {
  onboarding_completed: false,
  launch_at_login: false,
  transcript_logging: false,
  log_retention_days: 30,
  dictation_hotwords: "",
  adaptive_learning_enabled: true,
};

const defaultPermissions: PermissionStatus = {
  microphone: "unknown",
  accessibility: false,
  input_monitoring: "not_required",
};

const analyzerShape = [0.34, 0.54, 0.78, 0.96, 0.62, 1, 0.74, 0.9, 0.58, 0.82, 0.68, 0.46, 0.76];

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

function formatHistoryTime(timestamp: number) {
  const milliseconds = timestamp < 10_000_000_000 ? timestamp * 1000 : timestamp;
  return new Intl.DateTimeFormat(undefined, {
    month: "short",
    day: "numeric",
    hour: "numeric",
    minute: "2-digit",
  }).format(new Date(milliseconds));
}

function App() {
  const surface = new URLSearchParams(window.location.search).get("surface");
  const isOverlayWindow = surface ? surface === "overlay" : getCurrentWindow().label === "main";
  const [view, setView] = useState<ViewMode>(isOverlayWindow ? "bubble" : "diagnostics");
  const [status, setStatus] = useState<StatusPayload>(idlePayload);
  const [settingsPage, setSettingsPage] = useState<SettingsPage>("dictation");
  const [partial, setPartial] = useState("");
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
  const [panelRevision, setPanelRevision] = useState(0);
  const [panelClosing, setPanelClosing] = useState(false);
  const audioTarget = useRef(0);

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
    setHistoryLoading(true);
    return invoke<TranscriptHistoryEntry[]>("read_transcript_history", { limit: 30 })
      .then((entries) => {
        setTranscriptHistory(
          [...entries].sort((left, right) => right.timestamp - left.timestamp).slice(0, 30),
        );
      })
      .finally(() => setHistoryLoading(false));
  };

  const refreshAdaptiveVocabulary = () => {
    if (isOverlayWindow) return Promise.resolve();
    return invoke<AdaptiveVocabularyPayload>("read_adaptive_vocabulary").then((payload) => {
      setLearnedTerms(payload.learned_terms);
    });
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
    if (event.altKey && event.code === "Space") {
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
        }
        if (event.payload.transcript) {
          setPartial(event.payload.transcript);
        }
      }),
      listen<{ text: string }>("localflow://partial", (event) => {
        if (!isOverlayWindow) return;
        setPartial(event.payload.text);
      }),
      listen<{ text: string }>("localflow://final", (event) => {
        if (isOverlayWindow) {
          setPartial(event.payload.text);
        } else {
          refreshHistory().catch(() => undefined);
        }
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
          setPanelRevision((revision) => revision + 1);
          setView(event.payload);
          if (event.payload === "diagnostics") {
            refreshDiagnostics().catch(() => undefined);
            refreshHistory().catch(() => undefined);
            refreshAdaptiveVocabulary().catch(() => undefined);
          }
        }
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
    if (!isOverlayWindow) {
      refreshHistory().catch(() => undefined);
      refreshAdaptiveVocabulary().catch(() => undefined);
    }

    return () => {
      if (!isOverlayWindow) setTestFieldActive(false);
      unlisteners.forEach((promise) => {
        promise.then((unlisten) => unlisten());
      });
    };
  }, []);

  useEffect(() => {
    const isTransient = ["inserted", "copied", "error"].includes(status.state);
    if (isTransient && isOverlayWindow) {
      const delay = status.state === "inserted" ? 1100 : status.state === "copied" ? 3200 : 4200;
      const timer = window.setTimeout(() => {
        setStatus(idlePayload);
        setPartial("");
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
    refreshPermissions();
    const timer = window.setInterval(refreshPermissions, 2000);
    return () => window.clearInterval(timer);
  }, []);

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
    window.setTimeout(() => {
      invoke("close_panel").catch(() => setPanelClosing(false));
    }, 140);
  };

  const openSettingsPage = (page: SettingsPage) => {
    setSettingsPage(page);
    if (page === "history") refreshHistory().catch(() => undefined);
    if (page === "vocabulary") refreshAdaptiveVocabulary().catch(() => undefined);
    if (page === "diagnostics") refreshDiagnostics().catch(() => undefined);
  };

  const historyRows = (entries: TranscriptHistoryEntry[], compact = false) => (
    <div className={`historyList ${compact ? "historyPreviewList" : ""}`}>
      {entries.map((entry, index) => (
        <button
          className="historyRow"
          key={`${entry.timestamp}-${index}`}
          aria-label={`Copy dictation from ${formatHistoryTime(entry.timestamp)}`}
          onClick={() => invoke("copy_text", { text: entry.text })}
        >
          <span className="historyText">{entry.text}</span>
          <time className="historyTime">{formatHistoryTime(entry.timestamp)}</time>
          <Copy size={15} aria-hidden="true" />
        </button>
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
        key={`onboarding-${panelRevision}`}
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
              <div className="shortcutStrip" aria-label="Hold Option and Space to dictate">
                <Keyboard size={18} />
                <div className="shortcutKeys"><kbd>⌥</kbd><span>+</span><kbd>Space</kbd></div>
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
                <div><h2 id="test-heading">Test dictation</h2><p>Focus the field, hold Option + Space, then speak.</p></div>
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
      history: "History",
      vocabulary: "Vocabulary",
      diagnostics: "Diagnostics",
    };

    return (
      <main
        className={`panelShell ${panelClosing ? "closing" : ""}`}
        key={`diagnostics-${panelRevision}`}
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
                <span className="navLabel">Settings</span>
                <button className="navItem" aria-current={settingsPage === "dictation" ? "page" : undefined} onClick={() => openSettingsPage("dictation")}><Keyboard size={16} /><span>General</span></button>
                <button className="navItem" aria-current={settingsPage === "history" ? "page" : undefined} onClick={() => openSettingsPage("history")}><FileText size={16} /><span>History</span></button>
                <button className="navItem" aria-current={settingsPage === "vocabulary" ? "page" : undefined} onClick={() => openSettingsPage("vocabulary")}><BookOpenText size={16} /><span>Vocabulary</span></button>
                <button className="navItem" aria-current={settingsPage === "diagnostics" ? "page" : undefined} onClick={() => openSettingsPage("diagnostics")}><Settings size={16} /><span>Diagnostics</span></button>
              </nav>
              <div className="sidebarStatus">
                <i className={permissions.accessibility ? "" : "attention"} />
                <span><strong>{permissions.accessibility ? "Ready" : "Setup required"}</strong><small>Option + Space</small></span>
              </div>
            </aside>

            <div className="settingsContent">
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
                    <div className="shortcutKeys"><kbd>⌥</kbd><span>+</span><kbd>Space</kbd></div>
                  </div>

                  <section className="contentSection">
                    <div className="sectionHeader"><div><h2>Preferences</h2></div></div>
                    <div className="groupedList">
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
                              .then(refreshDiagnostics)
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
                    </div>
                  </section>

                  <section className="contentSection testSection">
                    <div className="sectionHeader"><div><h2>Test dictation</h2><p>Focus the field and hold Option + Space.</p></div></div>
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

  if (isCompact) {
    return (
      <main className="shell compact idle">
        <button
          className={`idlePill ${permissions.accessibility ? "" : "needsPermission"}`}
          title="Open LocalFlow settings"
          aria-label="Open LocalFlow settings"
          onClick={() => invoke("open_diagnostics")}
        />
      </main>
    );
  }

  return (
    <main className={`shell ${status.state} expanded`}>
      <section className="flowPill" onMouseDown={startDragging}>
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
              <span className="liveWords">{partial.trim() || "Waiting for speech…"}</span>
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
            onClick={() => invoke("open_diagnostics")}
          >
            <Settings size={17} />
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
      </section>
    </main>
  );
}

ReactDOM.createRoot(document.getElementById("root")!).render(
  <React.StrictMode>
    <App />
  </React.StrictMode>,
);
