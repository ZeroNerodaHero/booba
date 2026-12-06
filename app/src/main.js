import { Channel, invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { homeDir } from "@tauri-apps/api/path";
import { getCurrentWebview } from "@tauri-apps/api/webview";
import { getCurrentWebviewWindow } from "@tauri-apps/api/webviewWindow";
import { FitAddon } from "@xterm/addon-fit";
import { ImageAddon } from "@xterm/addon-image";
import { Unicode11Addon } from "@xterm/addon-unicode11";
import { WebglAddon } from "@xterm/addon-webgl";
import { Terminal } from "@xterm/xterm";
import "@xterm/xterm/css/xterm.css";
import "./style.css";

const $ = (id) => document.getElementById(id);
const DEFAULT_FONT_SIZE = 13;

const theme = {
  background: "#16181d",
  foreground: "#c8ccd4",
  cursor: "#c8ccd4",
  cursorAccent: "#16181d",
  selectionBackground: "#3e4451",
  black: "#1e2127",
  red: "#e06c75",
  green: "#98c379",
  yellow: "#e5c07b",
  blue: "#61afef",
  magenta: "#c678dd",
  cyan: "#56b6c2",
  white: "#abb2bf",
  brightBlack: "#8b929e",
  brightRed: "#e06c75",
  brightGreen: "#98c379",
  brightYellow: "#e5c07b",
  brightBlue: "#61afef",
  brightMagenta: "#c678dd",
  brightCyan: "#56b6c2",
  brightWhite: "#ffffff",
};

let term;
let fit;
let session = 0;
let running = false;
let startedCells = "";

async function main() {
  const state = await invoke("window_state");
  $("version").textContent = `booba ${state.version}`;
  if (state.update) showUpdate(state.update);
  await listen("update-ready", (event) => showUpdate(event.payload));
  const current = getCurrentWebviewWindow();
  await current.listen("folder", () => start());
  await current.listen("zoom", (event) => zoom(event.payload));
  // F1 toggles the keys popup in booba's TUI.
  await current.listen("keys", () => running && invoke("pty_write", { data: "\x1bOP" }));
  await getCurrentWebview().onDragDropEvent((event) => {
    if (event.payload.type === "drop" && running) term.paste(event.payload.paths.map(shellQuote).join(" "));
  });
  $("open").addEventListener("click", () => invoke("choose_folder"));
  $("update-restart").addEventListener("click", () => invoke("restart"));
  // Capture phase, because xterm stops the keys it handles from bubbling.
  document.addEventListener(
    "keydown",
    (event) => {
      if (event.key !== "Enter" || $("detached").hidden) return;
      event.preventDefault();
      event.stopPropagation();
      start();
    },
    true,
  );
  if (state.folder) start();
  else showWelcome(state.recent);
}

async function showWelcome(recent) {
  $("welcome").hidden = false;
  const home = await homeDir().catch(() => "");
  const items = recent.map((path) => {
    const button = document.createElement("button");
    button.textContent = home && path.startsWith(home) ? `~${path.slice(home.length)}` : path;
    button.title = path;
    button.addEventListener("click", () => invoke("open_folder", { path }).catch((error) => (button.textContent = String(error))));
    const item = document.createElement("li");
    item.append(button);
    return item;
  });
  $("recent").replaceChildren(...items);
  $("recent-section").hidden = items.length === 0;
}

async function start() {
  $("welcome").hidden = true;
  $("detached").hidden = true;
  $("terminal").hidden = false;
  if (!term) createTerminal();
  term.reset();
  term.options.disableStdin = false;
  const id = ++session;
  running = true;
  startedCells = cellKey();
  const output = new Channel();
  output.onmessage = (data) => id === session && term.write(new Uint8Array(data));
  const exit = new Channel();
  exit.onmessage = () => id === session && detach();
  try {
    await invoke("pty_start", { ...size(), output, exit });
  } catch (error) {
    term.write(`\r\n${error}\r\n`);
    detach();
  }
  term.focus();
}

function detach() {
  running = false;
  term.options.disableStdin = true;
  $("detached").hidden = false;
}

function createTerminal() {
  term = new Terminal({
    allowProposedApi: true,
    cursorBlink: false,
    fontFamily: "ui-monospace, Menlo, monospace",
    fontSize: Number(localStorage.getItem("fontSize")) || DEFAULT_FONT_SIZE,
    macOptionClickForcesSelection: true,
    theme,
  });
  fit = new FitAddon();
  term.loadAddon(fit);
  term.loadAddon(new Unicode11Addon());
  term.unicode.activeVersion = "11";
  term.open($("terminal"));
  try {
    const webgl = new WebglAddon();
    webgl.onContextLoss(() => webgl.dispose());
    term.loadAddon(webgl);
  } catch {
    // The DOM renderer still works, just slower.
  }
  term.loadAddon(new ImageAddon());
  term.onData((data) => running && invoke("pty_write", { data }));
  snapCells();
  fit.fit();
  new ResizeObserver(relayout).observe($("terminal"));
  watchPixelRatio();
}

function cellSize() {
  // xterm keeps its metrics private; the image addon reads them the same way.
  return term._core._renderService.dimensions;
}

// The image addon covers ceil(imageHeight / cellHeight) rows, but booba sizes its images from
// the whole-pixel cell size xterm reports. With fractional cells (common on Retina) images
// spill into the next row and scroll the screen, so round the cells to whole CSS pixels.
function snapCells() {
  const ratio = window.devicePixelRatio;
  const { width, height } = cellSize().device.char;
  if (!width || !height || !Number.isInteger(ratio)) return;
  term.options.letterSpacing = (ratio - (width % ratio)) % ratio;
  term.options.lineHeight = (Math.ceil(height / ratio) * ratio + 0.5) / height;
}

function cellKey() {
  const { width, height } = cellSize().css.cell;
  return `${width}x${height}`;
}

function size() {
  const { width, height } = cellSize().css.cell;
  return { cols: term.cols, rows: term.rows, width: Math.round(term.cols * width), height: Math.round(term.rows * height) };
}

function relayout() {
  if (!term || $("terminal").hidden) return;
  fit.fit();
  if (!running) return;
  // booba measures the cell size once at startup, so a new size needs a fresh attach.
  if (cellKey() !== startedCells) start();
  else invoke("pty_resize", size()).catch(() => {});
}

function watchPixelRatio() {
  matchMedia(`(resolution: ${window.devicePixelRatio}dppx)`).addEventListener(
    "change",
    () => {
      snapCells();
      relayout();
      watchPixelRatio();
    },
    { once: true },
  );
}

function zoom(direction) {
  if (!term) return;
  const current = term.options.fontSize;
  const next = { "zoom-in": Math.min(current + 1, 32), "zoom-out": Math.max(current - 1, 8) }[direction] ?? DEFAULT_FONT_SIZE;
  if (next === current) return;
  term.options.fontSize = next;
  localStorage.setItem("fontSize", String(next));
  snapCells();
  relayout();
}

function showUpdate(version) {
  $("update-text").textContent = `booba ${version} is installed. Restart to use it; your agents keep running.`;
  $("update").hidden = false;
}

function shellQuote(path) {
  return path.replace(/[^\w\-.,:/@%+=]/g, "\\$&");
}

main();
