// Everything the interface can ask the app to do. The other side is src-tauri/src/lib.rs.

import { Channel, invoke } from "@tauri-apps/api/core";

export type Source = "local" | "chatgpt" | "claude";

export interface Fail {
  kind: "offline" | "signin" | "limit" | "cancelled" | "other";
  message: string;
}

export interface Folder {
  name: string;
  path: string;
  files: number;
  links: number;
  skipped: { binary: number; generated: number; too_large: number; unreadable: number; secret: string[] };
  read: number | null;
  remaining: number | null;
}

export type Progress =
  | { type: "files"; done: number; total: number; path: string; summary: string }
  | { type: "part"; path: string; part: number; parts: number }
  | { type: "overview" }
  | { type: "text"; text: string };

export interface Summary {
  overview: string;
  files: [path: string, summary: string][];
  reused: number;
  failed: string[];
  seconds: number;
}

export interface Turn {
  user: boolean;
  text: string;
}

export interface Model {
  id: string;
  name: string;
  note: string | null;
}

export interface Sources {
  selected: Source;
  localRunning: boolean;
  ollamaInstalled: boolean;
  chatgptEmail: string | null;
  chatgptConnected: boolean;
  chatgptKnown: boolean;
  claude: "none" | "key" | "environment" | "login";
  antInstalled: boolean;
  planNoticeSeen: boolean;
  lastFolder: string | null;
}

/** Errors arrive as a `Fail`. Anything else is a fault in the app, shown the same way. */
export function asFail(error: unknown): Fail {
  if (error && typeof error === "object" && "kind" in error && "message" in error) return error as Fail;
  return { kind: "other", message: String(error) };
}

function channel<T>(onMessage: (message: T) => void): Channel<T> {
  const c = new Channel<T>();
  c.onmessage = onMessage;
  return c;
}

export const api = {
  pickFolder: () => invoke<Folder | null>("pick_folder"),
  openFolder: (path: string) => invoke<Folder>("open_folder", { path }),
  closeFolder: () => invoke<void>("close_folder"),
  folderView: () => invoke<Folder | null>("folder_view"),
  summarize: (on: (p: Progress) => void) => invoke<Summary>("summarize_folder", { progress: channel(on) }),
  ask: (turns: Turn[], on: (text: string) => void) =>
    invoke<{ text: string; sources: string[] }>("ask_question", { turns, text: channel(on) }),
  stop: () => invoke<void>("stop"),
  save: () => invoke<string | null>("save_summary"),
  reveal: (file: string) => invoke<void>("reveal", { file }),

  sources: () => invoke<Sources>("sources"),
  models: (source: Source) => invoke<{ models: Model[]; selected: string | null }>("models", { source }),
  choose: (source: Source, model: string | null) => invoke<void>("choose", { source, model }),
  startOllama: () => invoke<void>("start_ollama"),
  connectChatgpt: (another: boolean) => invoke<void>("connect_chatgpt", { another }),
  disconnectChatgpt: () => invoke<boolean>("disconnect_chatgpt"),
  noticeSeen: () => invoke<void>("notice_seen"),
  connectClaude: (key: string | null) => invoke<void>("connect_claude", { key }),
  disconnectClaude: () => invoke<void>("disconnect_claude"),
  openLink: (name: "usage" | "claude-keys" | "ant" | "ollama") => invoke<void>("open_link", { name }),

  setOpen: (open: boolean) => invoke<void>("set_open", { open }),
  bubbleMenu: () => invoke<void>("bubble_menu"),
  quit: () => invoke<void>("quit"),
};
