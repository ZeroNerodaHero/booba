import { defineConfig } from "vite";

export default defineConfig({
  clearScreen: false,
  server: { port: 1420, strictPort: true },
  // xterm and its addons are one ~600 KB chunk, loaded from disk.
  build: { target: "safari15", outDir: "dist", chunkSizeWarningLimit: 1500 },
});
