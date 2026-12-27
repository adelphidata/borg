import { StrictMode } from "react";
import { createRoot } from "react-dom/client";
import { readCarried, Viewer } from "./Viewer";
import "@borg/ui/styles/app.css";

/**
 * The viewer: what draws an artifact behind a share link and in an exported
 * file. It is built as one script and one style sheet
 * (`vite.viewer.config.ts`), and the daemon puts both into a file beside the
 * artifact (`cortex::artifacts::document`). It asks the daemon for nothing.
 */
createRoot(document.getElementById("root")!).render(
  <StrictMode>
    <Viewer carried={readCarried(document)} />
  </StrictMode>,
);
