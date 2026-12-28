import { render } from "preact";
import "@fontsource/ibm-plex-sans/400.css";
import "@fontsource/ibm-plex-sans/500.css";
import "@fontsource/ibm-plex-sans/600.css";
import "@fontsource/ibm-plex-mono/400.css";
import "@fontsource/ibm-plex-mono/500.css";
import "./styles.css";
import { inTauri, setBackend } from "./api";
import { App } from "./ui/App";

async function start(): Promise<void> {
  // Outside the Tauri shell (a plain browser during development) there is
  // no back end. A simulated one is loaded then, in development builds
  // only; it is not part of the application bundle.
  if (import.meta.env.DEV && !inTauri()) {
    const mock = await import("./mock");
    setBackend(mock.mockBackend);
  }
  const root = document.getElementById("app");
  if (root) render(<App />, root);
}

void start();
