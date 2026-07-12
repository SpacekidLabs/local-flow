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
  Sparkles,
  TriangleAlert,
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
  return <Mic size={18} />;
}

function Pill({ ok, children }: { ok: boolean; children: React.ReactNode }) {
  return <span className={`pill ${ok ? "ok" : "warn"}`}>{children}</span>;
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
  const [partial, setPartial] = useState("");
  const [settings, setSettings] = useState<AppSettings>(defaultSettings);
  const [permissions, setPermissions] = useState<PermissionStatus>(defaultPermissions);
  const [launchAtLogin, setLaunchAtLogin] = useState(false);
  const [diagnostics, setDiagnostics] = useState<DiagnosticsPayload | null>(null);
  const [transcriptHistory, setTranscriptHistory] = useState<TranscriptHistoryEntry[]>([]);
  const [historyLoading, setHistoryLoading] = useState(false);
  const [learnedTerms, setLearnedTerms] = useState<LearnedTerm[]>([]);
  const [testText, setTestText] = useState("");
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
      invoke<PermissionStatus>("check_permissions").then(setPermissions).catch(() => undefined);
    };
    refreshPermissions();
    const timer = window.setInterval(refreshPermissions, 2000);
    return () => window.clearInterval(timer);
  }, []);

  useEffect(() => {
    if (view === "diagnostics") {
      window.requestAnimationFrame(() => {
        document.querySelector<HTMLElement>(".settingsScroll")?.scrollTo({ top: 0 });
      });
    }
  }, [view]);

  const primaryText = useMemo(() => {
    if (partial.trim()) return partial;
    if (status.state === "recording") return "Listening…";
    if (status.state === "transcribing") return "Turning speech into text…";
    if (status.state === "inserting") return "Pasting into your active app…";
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

  if (view === "onboarding") {
    return (
      <main
        className={`panelShell ${panelClosing ? "closing" : ""}`}
        key={`onboarding-${panelRevision}`}
      >
        <section className="panel setupPanel">
          <header className="productHeader" onMouseDown={startDragging}>
            <div className="brandLockup">
              <div className="brandMark" aria-hidden="true">
                <Sparkles size={18} />
              </div>
              <div>
                <strong>LocalFlow</strong>
                <span>Private voice typing</span>
              </div>
            </div>
            <button className="ghostButton" onClick={closePanel}>
              Set up later
            </button>
          </header>

          <div className="welcomeHero">
            <span className="eyebrow">ON-DEVICE DICTATION</span>
            <h1>Speak. LocalFlow types.</h1>
            <p>Fast voice input in every app, with audio and transcripts staying on your Mac.</p>
            <div className="shortcutDemo" aria-label="Hold Option and Space to dictate">
              <div>
                <kbd>⌥</kbd>
                <span>+</span>
                <kbd className="spaceKey">Space</kbd>
              </div>
              <span>Hold to talk · release to insert</span>
            </div>
          </div>

          <div className="setupCards">
            <div className="setupCard">
              <div className="setupIcon micIcon"><Mic size={19} /></div>
              <div>
                <h2>Microphone</h2>
                <p>Needed only while you hold the shortcut.</p>
              </div>
              <Pill ok={permissions.microphone !== "denied"}>Ready</Pill>
            </div>

            <div className="setupCard">
              <div className="setupIcon accessIcon"><ShieldCheck size={19} /></div>
              <div>
                <h2>Accessibility</h2>
                <p>Lets LocalFlow insert text into the active app.</p>
              </div>
              <Pill ok={permissions.accessibility}>
                {permissions.accessibility ? "Enabled" : "Needed"}
              </Pill>
              {!permissions.accessibility && (
                <button className="smallButton" onClick={() => invoke("open_permission_settings")}>
                  Enable
                </button>
              )}
            </div>

            <label className="setupCard toggleCard">
              <div className="setupIcon launchIcon"><Power size={19} /></div>
              <div>
                <h2>Start automatically</h2>
                <p>Keep LocalFlow ready after you sign in.</p>
              </div>
              <input
                className="switch"
                type="checkbox"
                checked={launchAtLogin}
                onChange={(event) => setLaunchAtLogin(event.target.checked)}
              />
            </label>
          </div>

          <div className="testStation">
            <div className="testHeader">
              <ClipboardCheck size={19} />
              <div>
                <h2>Try it here</h2>
                <p>Click the field, hold the shortcut, and speak.</p>
              </div>
            </div>
            <textarea
              value={testText}
              onChange={(event) => setTestText(event.target.value)}
              onFocus={() => setTestFieldActive(true)}
              onBlur={() => setTestFieldActive(false)}
              onKeyDown={handleTestFieldKeyDown}
              placeholder="Your words will appear here…"
            />
          </div>

          <footer className="panelFooter">
            <div className="privacyNote">
              <LockKeyhole size={16} />
              <span>No cloud, accounts, or telemetry</span>
            </div>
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
              Start using LocalFlow
            </button>
          </footer>
        </section>
      </main>
    );
  }

  if (view === "diagnostics") {
    const data = diagnostics;
    return (
      <main
        className={`panelShell ${panelClosing ? "closing" : ""}`}
        key={`diagnostics-${panelRevision}`}
      >
        <section className="panel settingsPanel">
          <header className="productHeader" onMouseDown={startDragging}>
            <div className="brandLockup">
              <div className="brandMark" aria-hidden="true">
                <Sparkles size={18} />
              </div>
              <div>
                <strong>LocalFlow</strong>
                <span>Settings</span>
              </div>
            </div>
            <button className="ghostButton" onClick={closePanel}>
              Close
            </button>
          </header>

          <div className="settingsScroll">
            <section className="readyCard">
              <div className="readyCopy">
                <span className="readyStatus"><i /> {permissions.accessibility ? "READY" : "ONE STEP LEFT"}</span>
                <h1>{permissions.accessibility ? "Ready when you are." : "Enable instant insertion."}</h1>
                <p>
                  {permissions.accessibility
                    ? "Hold the shortcut in any text field, speak naturally, then release."
                    : "LocalFlow can already transcribe. Accessibility lets it paste the result for you."}
                </p>
              </div>
              <div className="shortcutTile">
                <Keyboard size={18} />
                <div><kbd>⌥</kbd><span>+</span><kbd>Space</kbd></div>
                <small>Hold to dictate</small>
              </div>
            </section>

            {!permissions.accessibility && (
              <button className="permissionBanner" onClick={() => invoke("open_permission_settings")}>
                <ShieldCheck size={19} />
                <span><strong>Enable Accessibility</strong>Insert text directly into every app.</span>
                <span className="bannerAction">Open Settings</span>
              </button>
            )}

            <section className="settingsSection historySection">
              <div className="sectionHeading historyHeading">
                <div>
                  <h2>Recent dictations</h2>
                  <p>Your 30 most recent saved transcripts, stored only on this Mac.</p>
                </div>
                <span className="historyPrivacy"><LockKeyhole size={13} /> On-device</span>
              </div>
              <div className="historyCard">
                {!settings.transcript_logging ? (
                  <div className="historyEmpty">
                    <div className="historyEmptyIcon"><FileText size={19} /></div>
                    <span>
                      <strong>History is off</strong>
                      <small>Turn it on to keep future dictations available here.</small>
                    </span>
                    <button
                      className="secondaryButton"
                      onClick={() =>
                        invoke<AppSnapshot>("set_transcript_logging", { enabled: true })
                          .then((snapshot) => {
                            setSettings(snapshot.settings);
                            setPermissions(snapshot.permissions);
                          })
                          .then(() => refreshHistory())
                          .catch(() => undefined)
                      }
                    >
                      Turn on history
                    </button>
                  </div>
                ) : historyLoading ? (
                  <div className="historyEmpty compactEmpty">Loading recent dictations…</div>
                ) : transcriptHistory.length === 0 ? (
                  <div className="historyEmpty">
                    <div className="historyEmptyIcon"><Mic size={19} /></div>
                    <span>
                      <strong>No dictations yet</strong>
                      <small>Your next saved dictation will appear here automatically.</small>
                    </span>
                  </div>
                ) : (
                  <div className="historyList">
                    {transcriptHistory.map((entry, index) => (
                      <button
                        className="historyRow"
                        key={`${entry.timestamp}-${index}`}
                        title="Copy dictation"
                        onClick={() => invoke("copy_text", { text: entry.text })}
                      >
                        <span className="historyText">{entry.text}</span>
                        <time className="historyTime">{formatHistoryTime(entry.timestamp)}</time>
                        <Copy size={14} aria-hidden="true" />
                      </button>
                    ))}
                  </div>
                )}
              </div>
            </section>

            <section className="settingsSection">
              <div className="sectionHeading">
                <h2>Preferences</h2>
                <p>Keep the everyday experience quiet and automatic.</p>
              </div>
              <div className="preferenceList">
                <label className="preferenceRow">
                  <div className="preferenceIcon"><Power size={18} /></div>
                  <span><strong>Launch at login</strong><small>Always have the shortcut ready.</small></span>
                  <input
                    className="switch"
                    type="checkbox"
                    checked={settings.launch_at_login}
                    onChange={(event) =>
                      invoke<AppSnapshot>("set_launch_at_login", { enabled: event.target.checked })
                        .then((snapshot) => {
                          setSettings(snapshot.settings);
                          setPermissions(snapshot.permissions);
                        })
                        .then(refreshDiagnostics)
                    }
                  />
                </label>

                <label className="preferenceRow">
                  <div className="preferenceIcon"><FileText size={18} /></div>
                  <span><strong>Save transcript history</strong><small>Off by default. Stored only on this Mac.</small></span>
                  <input
                    className="switch"
                    type="checkbox"
                    checked={settings.transcript_logging}
                    onChange={(event) =>
                      invoke<AppSnapshot>("set_transcript_logging", { enabled: event.target.checked })
                        .then((snapshot) => {
                          setSettings(snapshot.settings);
                          setPermissions(snapshot.permissions);
                        })
                        .then(refreshDiagnostics)
                    }
                  />
                </label>

                <label className="preferenceRow vocabularyRow">
                  <div className="preferenceIcon"><BookOpenText size={18} /></div>
                  <span>
                    <strong>Personal vocabulary</strong>
                    <small>Names, acronyms, and product terms to recognize more reliably.</small>
                  </span>
                  <input
                    className="vocabularyInput"
                    type="text"
                    value={settings.dictation_hotwords}
                    placeholder="LocalFlow, UI/UX, company names…"
                    onChange={(event) =>
                      setSettings((current) => ({
                        ...current,
                        dictation_hotwords: event.target.value,
                      }))
                    }
                    onBlur={(event) =>
                      invoke<AppSnapshot>("set_dictation_hotwords", {
                        hotwords: event.target.value,
                      })
                        .then((snapshot) => {
                          setSettings(snapshot.settings);
                          setPermissions(snapshot.permissions);
                        })
                        .then(refreshDiagnostics)
                    }
                    onKeyDown={(event) => {
                      if (event.key === "Enter") event.currentTarget.blur();
                    }}
                  />
                </label>

                <div className="preferenceRow adaptiveRow">
                  <div className="preferenceIcon"><Sparkles size={18} /></div>
                  <span>
                    <strong>Learn from corrections</strong>
                    <small>Watches only text LocalFlow just pasted for 20 seconds. Repeated fixes stay on this Mac.</small>
                  </span>
                  <input
                    className="switch"
                    type="checkbox"
                    aria-label="Learn from corrections"
                    checked={settings.adaptive_learning_enabled}
                    onChange={(event) =>
                      invoke<AppSnapshot>("set_adaptive_learning", { enabled: event.target.checked })
                        .then((snapshot) => {
                          setSettings(snapshot.settings);
                          setPermissions(snapshot.permissions);
                        })
                        .then(() => refreshAdaptiveVocabulary())
                        .catch(() => undefined)
                    }
                  />
                  <div className="learnedTerms" aria-label="Automatically learned vocabulary">
                    {learnedTerms.length === 0 ? (
                      <span className="learnedTermsEmpty">Repeated corrections will appear here.</span>
                    ) : (
                      learnedTerms.map((learned) => (
                        <button
                          className="learnedTerm"
                          key={learned.term}
                          title={`Remove ${learned.term}`}
                          onClick={() =>
                            invoke("remove_learned_term", { term: learned.term })
                              .then(() => refreshAdaptiveVocabulary())
                              .catch(() => undefined)
                          }
                        >
                          <span>{learned.term}</span>
                          <small>
                            {learned.confirmations} {learned.confirmations === 1 ? "fix" : "fixes"}
                          </small>
                          <i aria-hidden="true">×</i>
                        </button>
                      ))
                    )}
                  </div>
                </div>

                {settings.transcript_logging && (
                  <label className="preferenceRow retentionRow">
                    <span><strong>Delete history after</strong><small>Choose how long local transcripts are kept.</small></span>
                    <div className="numberControl">
                      <input
                        type="number"
                        min={1}
                        max={3650}
                        value={settings.log_retention_days}
                        onChange={(event) =>
                          invoke<AppSnapshot>("set_log_retention_days", {
                            days: Number(event.target.value),
                          })
                            .then((snapshot) => {
                              setSettings(snapshot.settings);
                              setPermissions(snapshot.permissions);
                            })
                            .then(refreshDiagnostics)
                        }
                      />
                      <span>days</span>
                    </div>
                  </label>
                )}
              </div>
            </section>

            <section className="tryCard">
              <div className="testHeader">
                <Mic size={18} />
                <div><h2>Try LocalFlow</h2><p>Focus the field and hold Option + Space.</p></div>
              </div>
              <textarea
                value={testText}
                onChange={(event) => setTestText(event.target.value)}
                onFocus={() => setTestFieldActive(true)}
                onBlur={() => setTestFieldActive(false)}
                onKeyDown={handleTestFieldKeyDown}
                placeholder="Start speaking…"
              />
            </section>

            <details className="advancedPanel">
              <summary><Settings size={17} /><span><strong>Diagnostics</strong><small>Model status, paths, and logs</small></span></summary>
              <div className="statusGrid">
                <Pill ok={permissions.accessibility}>Accessibility</Pill>
                <Pill ok={Boolean(data?.worker_exists)}>Worker</Pill>
                <Pill ok={Boolean(data?.model_exists)}>Model</Pill>
              </div>
              <div className="paths">
                <code>{data?.python_path || "Loading Python path..."}</code>
                <code>{data?.model_path || "Loading model path..."}</code>
                <code>{data?.log_path || "Loading log path..."}</code>
              </div>
              <div className="logColumns">
                <div><h2>App Log</h2><pre>{data?.logs || "No log lines yet."}</pre></div>
              </div>
              <button className="secondaryButton" onClick={refreshDiagnostics}>Refresh diagnostics</button>
            </details>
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
      <section className="flowPill" aria-live="polite" onMouseDown={startDragging}>
        <div
          className="flowOrb"
          aria-hidden="true"
          style={status.state === "recording" ? { transform: `scale(${1 + audioLevel * 0.16})` } : undefined}
        >
          {status.state === "recording" && <span className="orbPulse" />}
          {statusIcon(status.state)}
        </div>
        <div className="flowContent">
          <div className="flowHeadline">
            <span>{status.state === "idle" ? "LocalFlow" : labelForState(status.state)}</span>
            {status.state === "recording" && <i className="liveDot" />}
          </div>
          {status.state === "recording" ? (
            <div className="recordingBody">
              <div className="waveform" aria-label="Microphone level">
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
              <span className="liveWords">{partial.trim() || "Speak naturally…"}</span>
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
        {status.state === "recording" && <span className="releaseHint">Release</span>}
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
