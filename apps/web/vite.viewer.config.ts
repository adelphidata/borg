import { fileURLToPath } from "node:url";
import { defineConfig } from "vite";
import react from "@vitejs/plugin-react";
import tailwindcss from "@tailwindcss/vite";

/**
 * The viewer build: `dist/viewer/viewer.js` and `dist/viewer/viewer.css`.
 *
 * The gateway embeds both and writes them into the one file a share link
 * serves and an export saves, so each must be a single file under a fixed
 * name, with no part loaded later. It runs after the app's build and adds to
 * `dist` without clearing it.
 */
export default defineConfig({
  plugins: [react(), tailwindcss()],
  define: {
    "process.env.NODE_ENV": JSON.stringify("production"),
    // One classic script has no module address. The one use of it is the
    // base of a picture's address. The picture is inlined, so its address
    // is whole and takes nothing from the base; the base only has to parse.
    "import.meta.url": JSON.stringify("about:blank"),
  },
  resolve: {
    alias: [
      {
        // The code highlighter loads grammars on demand; see the stand-in.
        find: /^\.\.\/lib\/highlight$/,
        replacement: fileURLToPath(new URL("./src/viewer/highlight.ts", import.meta.url)),
      },
    ],
  },
  // The app's build owns `public/`; the viewer is two files and no more.
  publicDir: false,
  build: {
    outDir: "dist/viewer",
    emptyOutDir: true,
    cssCodeSplit: false,
    // Fonts and pictures a style names go into the style sheet itself.
    assetsInlineLimit: Number.MAX_SAFE_INTEGER,
    lib: {
      entry: fileURLToPath(new URL("./src/viewer/main.tsx", import.meta.url)),
      formats: ["iife"],
      name: "BorgViewer",
      fileName: () => "viewer.js",
      cssFileName: "viewer",
    },
  },
});
