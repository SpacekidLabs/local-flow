import React, { useEffect, useMemo, useState } from "react";
import ReactDOM from "react-dom/client";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { Check, Copy, Mic, Settings, TriangleAlert } from "lucide-react";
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

const idlePayload: StatusPayload = {
  state: "idle",
  message: "Hold Option + Space",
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

function App() {
  const [status, setStatus] = useState<StatusPayload>(idlePayload);
  const [partial, setPartial] = useState("");
  const [permissions, setPermissions] = useState<PermissionStatus | null>(null);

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
    ];

    invoke<PermissionStatus>("check_permissions")
      .then(setPermissions)
      .catch(() => {
        setStatus({
          state: "error",
          message: "Could not check macOS permissions.",
        });
      });

    return () => {
      unlisteners.forEach((promise) => {
        promise.then((unlisten) => unlisten());
      });
    };
  }, []);

  useEffect(() => {
    if (["inserted", "copied", "error"].includes(status.state)) {
      const timer = window.setTimeout(() => {
        invoke("hide_bubble").catch(() => undefined);
      }, 2600);
      return () => window.clearTimeout(timer);
    }
  }, [status.state]);

  const primaryText = useMemo(() => {
    if (partial.trim()) return partial;
    return status.message || idlePayload.message || "";
  }, [partial, status.message]);

  const showPermissionActions =
    status.state === "permission_needed" ||
    (permissions && !permissions.accessibility);

  const icon = (() => {
    if (status.state === "error" || status.state === "permission_needed") {
      return <TriangleAlert size={18} />;
    }
    if (status.state === "copied" || status.state === "inserted") {
      return <Check size={18} />;
    }
    if (status.state === "inserting") {
      return <Copy size={18} />;
    }
    return <Mic size={18} />;
  })();

  return (
    <main className={`shell ${status.state}`}>
      <section className="bubble" aria-live="polite">
        <div className="indicator" aria-hidden="true">
          <span className="pulse" />
          {icon}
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
        {(status.state === "copied" || status.state === "error") && partial && (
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
