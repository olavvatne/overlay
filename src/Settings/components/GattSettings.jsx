import { useState, useEffect, useCallback } from "preact/hooks";
import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { useKeymapStore } from "../hooks/store";
import { debounce } from "../utils/debounce";
import "./GattSettings.css";

export default function GattSettings() {
  const [enabled, setEnabled] = useState(false);
  const [deviceName, setDeviceName] = useState("");
  const [status, setStatus] = useState("disconnected");
  const { settingsStore } = useKeymapStore();

  useEffect(() => {
    (async () => {
      const savedEnabled = await settingsStore.get("gatt-enabled");
      const savedName = await settingsStore.get("gatt-device-name");
      if (savedName) setDeviceName(savedName);
      if (savedEnabled) {
        setEnabled(true);
        setStatus("connecting");
      }
    })();
  }, []);

  // Listen for status events from the backend
  useEffect(() => {
    let statusUnsub;
    let layerUnsub;
    (async () => {
      statusUnsub = await listen("gatt-status", (event) => {
        setStatus(event.payload.status);
      });
      // When we receive a layer event, we know we're connected
      layerUnsub = await listen("gatt-layer-changed", () => {
        setStatus("connected");
      });
    })();
    return () => {
      statusUnsub?.();
      layerUnsub?.();
    };
  }, []);

  const debounceSaveName = useCallback(
    debounce(async (name) => {
      await settingsStore.set("gatt-device-name", name);
    }, 600),
    [],
  );

  const handleNameChange = (e) => {
    const val = e.target.value;
    setDeviceName(val);
    debounceSaveName(val);
  };

  const handleToggle = async () => {
    const next = !enabled;
    setEnabled(next);
    await settingsStore.set("gatt-enabled", next);

    if (next && deviceName) {
      setStatus("connecting");
      try {
        await invoke("gatt_start", { deviceName });
      } catch (err) {
        console.error("gatt_start failed:", err);
        setStatus("error");
      }
    } else {
      try {
        await invoke("gatt_stop");
      } catch (err) {
        console.error("gatt_stop failed:", err);
      }
      setStatus("disconnected");
    }
  };

  const statusLabel = {
    disconnected: "Disconnected",
    connecting: "Connecting…",
    connected: "Connected",
    error: "Error",
  };

  return (
    <div className="gatt-settings">
      <label>BLE GATT</label>
      <button
        className={`gatt-toggle-btn ${enabled ? "gatt-toggle-btn--on" : ""}`}
        onClick={handleToggle}
        type="button"
      >
        {enabled ? "On" : "Off"}
      </button>

      <label className={!enabled ? "gatt-disabled" : ""}>Device name</label>
      <input
        type="text"
        value={deviceName}
        onInput={handleNameChange}
        placeholder="e.g. Eyelash Corne"
        disabled={!enabled}
      />

      <label className={!enabled ? "gatt-disabled" : ""}>Status</label>
      <span
        className={`gatt-status gatt-status--${status} ${!enabled ? "gatt-disabled" : ""}`}
      >
        {statusLabel[status] || status}
      </span>
    </div>
  );
}
