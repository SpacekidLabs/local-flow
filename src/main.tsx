import React, { useEffect, useMemo, useState } from "react";
import ReactDOM from "react-dom/client";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import {
  Check,
  ClipboardCheck,
  Copy,
  FileText,
  Loader2,
  Mic,
  Power,
  Settings,
  ShieldCheck,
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

const idlePayload: StatusPayload = {
  state: "idle",
  message: "Hold Option + Space",
};

const defaultSettings: AppSettings = {
  onboarding_completed: false,
  launch_at_login: false,
  transcript_logging: false,
  log_retention_days: 30,
};

const defaultPermissions: PermissionStatus = {
  microphone: "unknown",
  accessibility: false,
  input_monitoring: "not_required",
};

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

function App() {
  const [view, setView] = useState<ViewMode>("bubble");
  const [status, setStatus] = useState<StatusPayload>(idlePayload);
  const [partial, setPartial] = useState("");
  const [settings, setSettings] = useState<AppSettings>(defaultSettings);
  const [permissions, setPermissions] = useState<PermissionStatus>(defaultPermissions);
  const [launchAtLogin, setLaunchAtLogin] = useState(false);
  const [diagnostics, setDiagnostics] = useState<DiagnosticsPayload | null>(null);
  const [testText, setTestText] = useState("");

  const refreshSnapshot = () =>
    invoke<AppSnapshot>("get_app_snapshot").then((snapshot) => {
      setSettings(snapshot.settings);
      setPermissions(snapshot.permissions);
      setLaunchAtLogin(snapshot.settings.launch_at_login);
      if (!snapshot.settings.onboarding_completed) setView("onboarding");
    });

  const refreshDiagnostics = () =>
    invoke<DiagnosticsPayload>("read_diagnostics").then((payload) => {
      setDiagnostics(payload);
      setSettings(payload.settings);
      setPermissions(payload.permissions);
    });

  useEffect(() => {
    const unlisteners = [
      listen<StatusPayload>("localflow://status", (event) => {
        setStatus(event.payload);
        if (event.payload.state === "recording" && !event.payload.transcript) {
          setPartial("");
        }
        if (event.payload.transcript) {
          setPartial(event.payload.transcript);
        }
      }),
      listen<{ text: string }>("localflow://partial", (event) => {
        setPartial(event.payload.text);
      }),
      listen<{ text: string }>("localflow://final", (event) => {
        setPartial(event.payload.text);
      }),
      listen<ViewMode>("localflow://view", (event) => {
        setView(event.payload);
        if (event.payload === "diagnostics") refreshDiagnostics().catch(() => undefined);
      }),
      listen<AppSettings>("localflow://settings", (event) => {
        setSettings(event.payload);
        setLaunchAtLogin(event.payload.launch_at_login);
      }),
    ];

    refreshSnapshot().catch(() => {
      setStatus({
        state: "error",
        message: "Could not load LocalFlow settings.",
      });
    });

    return () => {
      unlisteners.forEach((promise) => {
        promise.then((unlisten) => unlisten());
      });
    };
  }, []);

  useEffect(() => {
    if (["inserted", "copied", "error"].includes(status.state) && view === "bubble") {
      const timer = window.setTimeout(() => {
        invoke("hide_bubble").catch(() => undefined);
      }, 2600);
      return () => window.clearTimeout(timer);
    }
  }, [status.state, view]);

  const primaryText = useMemo(() => {
    if (partial.trim()) return partial;
    return status.message || idlePayload.message || "";
  }, [partial, status.message]);

  if (view === "onboarding") {
    return (
      <main className="panelShell">
        <section className="panel">
          <header className="panelHeader">
            <div>
              <h1>LocalFlow</h1>
              <p>Local dictation for macOS power users.</p>
            </div>
            <button className="ghostButton" onClick={() => invoke("hide_bubble")}>
              Skip
            </button>
          </header>

          <div className="steps">
            <div className="step">
              <Mic size={20} />
              <div>
                <h2>Microphone</h2>
                <p>Approve the macOS prompt the first time recording starts.</p>
              </div>
              <Pill ok={permissions.microphone !== "denied"}>Ready</Pill>
            </div>

            <div className="step">
              <ShieldCheck size={20} />
              <div>
                <h2>Accessibility</h2>
                <p>Required for instant paste into the active app.</p>
              </div>
              <Pill ok={permissions.accessibility}>
                {permissions.accessibility ? "Enabled" : "Needed"}
              </Pill>
              <button className="iconButton" onClick={() => invoke("open_permission_settings")}>
                <Settings size={17} />
              </button>
            </div>

            <label className="checkRow">
              <input
                type="checkbox"
                checked={launchAtLogin}
                onChange={(event) => setLaunchAtLogin(event.target.checked)}
              />
              <Power size={18} />
              <span>Launch LocalFlow at login</span>
            </label>
          </div>

          <div className="testStation">
            <div className="testHeader">
              <ClipboardCheck size={19} />
              <h2>Test Station</h2>
            </div>
            <textarea
              value={testText}
              onChange={(event) => setTestText(event.target.value)}
              placeholder="Focus here, hold Option + Space, speak, then release."
            />
          </div>

          <footer className="panelFooter">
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
              Finish
            </button>
          </footer>
        </section>
      </main>
    );
  }

  if (view === "diagnostics") {
    const data = diagnostics;
    return (
      <main className="panelShell">
        <section className="panel diagnosticsPanel">
          <header className="panelHeader">
            <div>
              <h1>Diagnostics</h1>
              <p>Local status, paths, and recent logs.</p>
            </div>
            <button className="ghostButton" onClick={() => invoke("hide_bubble")}>
              Close
            </button>
          </header>

          <div className="statusGrid">
            <Pill ok={permissions.accessibility}>Accessibility</Pill>
            <Pill ok={Boolean(data?.worker_exists)}>Worker</Pill>
            <Pill ok={Boolean(data?.model_exists)}>Model</Pill>
            <Pill ok={settings.launch_at_login}>Login</Pill>
          </div>

          <div className="settingsGrid">
            <label className="checkRow">
              <input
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
              <Power size={18} />
              <span>Launch at login</span>
            </label>

            <label className="checkRow">
              <input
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
              <FileText size={18} />
              <span>Log transcripts locally</span>
            </label>

            <label className="numberRow">
              <span>Retention days</span>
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
            </label>
          </div>

          <div className="paths">
            <code>{data?.python_path || "Loading Python path..."}</code>
            <code>{data?.model_path || "Loading model path..."}</code>
            <code>{data?.log_path || "Loading log path..."}</code>
          </div>

          <div className="logColumns">
            <div>
              <h2>App Log</h2>
              <pre>{data?.logs || "No log lines yet."}</pre>
            </div>
            <div>
              <h2>Transcript Log</h2>
              <pre>{data?.transcript_logs || "Transcript logging is empty or off."}</pre>
            </div>
          </div>

          <footer className="panelFooter">
            <button className="secondaryButton" onClick={() => invoke("open_permission_settings")}>
              Accessibility
            </button>
            <button className="primaryButton" onClick={refreshDiagnostics}>
              Refresh
            </button>
          </footer>
        </section>
      </main>
    );
  }

  const showPermissionActions = status.state === "permission_needed" || !permissions.accessibility;

  return (
    <main className={`shell ${status.state}`}>
      <section className="bubble" aria-live="polite">
        <div className="indicator" aria-hidden="true">
          <span className="pulse" />
          {statusIcon(status.state)}
        </div>
        <div className="content">
          <div className="meta">
            <span>{labelForState(status.state)}</span>
            <span className="hotkey">Option Space</span>
          </div>
          <div className="transcript">{primaryText}</div>
        </div>
        {showPermissionActions && (
          <button
            className="iconButton"
            title="Open macOS privacy settings"
            onClick={() => invoke("open_permission_settings")}
          >
            <Settings size={17} />
          </button>
        )}
        {(status.state === "copied" || status.state === "error" || status.state === "permission_needed") &&
          partial && (
            <button
              className="iconButton"
              title="Copy transcript"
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
