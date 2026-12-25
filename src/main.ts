import { listen } from "@tauri-apps/api/event";
import { getCurrentWebview } from "@tauri-apps/api/webview";
import { getCurrentWindow } from "@tauri-apps/api/window";
import { api } from "./api";
import { createPanel } from "./panel";

const bubble = document.getElementById("bubble") as HTMLButtonElement;
const root = document.getElementById("panel") as HTMLElement;

let open = false;
let moving = Promise.resolve();

/** The window changes size between the two, so whichever is leaving goes before it does. */
function setOpen(next: boolean): Promise<void> {
  moving = moving.then(async () => {
    if (next === open) return;
    open = next;
    bubble.hidden = true;
    root.hidden = true;
    await api.setOpen(next);
    bubble.hidden = next;
    root.hidden = !next;
    if (next) {
      bubble.classList.remove("ready");
      panel.focus();
      void panel.refresh();
    } else {
      bubble.focus({ preventScroll: true });
    }
  });
  return moving;
}

const panel = createPanel(root, {
  collapse: () => void setOpen(false),
  progress: (done) => {
    const finished = done === null && bubble.classList.contains("working");
    bubble.classList.toggle("working", done !== null);
    // A full ring says there's something new to see, until the panel is opened.
    bubble.classList.toggle("ready", finished && !open);
    bubble.style.setProperty("--done", String(done ?? 1));
  },
});

// A press that moves is a drag; one that doesn't is a click.
let pressed: { x: number; y: number } | null = null;
let dragged = false;
bubble.onpointerdown = (e) => {
  dragged = false;
  pressed = e.button === 0 ? { x: e.screenX, y: e.screenY } : null;
};
bubble.onpointermove = (e) => {
  if (pressed && Math.hypot(e.screenX - pressed.x, e.screenY - pressed.y) > 4) {
    pressed = null;
    dragged = true;
    void getCurrentWindow().startDragging();
  }
};
bubble.onpointerup = () => (pressed = null);
bubble.onclick = (e) => {
  // A click from the keyboard has no pointer behind it, so an earlier drag doesn't matter.
  if (!dragged || e.detail === 0) void setOpen(true);
  dragged = false;
};

addEventListener("contextmenu", (e) => {
  const target = e.target as Element;
  if (target.closest("#bubble")) void api.bubbleMenu();
  if (!target.closest("textarea, input") && !getSelection()?.toString()) e.preventDefault();
});

addEventListener("keydown", (e) => {
  if (e.key === "Escape" && open && !e.defaultPrevented && !document.querySelector("dialog[open]")) panel.escape();
});

void listen("open", () => setOpen(true));

// Look for models now, so the panel already knows when it opens.
void panel.refresh();

void getCurrentWebview().onDragDropEvent(async ({ payload }) => {
  const over = payload.type === "enter" || payload.type === "over";
  bubble.classList.toggle("drop", over);
  root.classList.toggle("drop", over);
  if (payload.type === "drop" && payload.paths[0]) {
    await setOpen(true);
    await panel.openPath(payload.paths[0]);
  }
});
