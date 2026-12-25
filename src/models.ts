// The page for choosing which model answers, and for connecting to it.

import { api, asFail, type Source, type Sources } from "./api";
import { el } from "./dom";

export const SOURCE_NAMES: Record<Source, string> = {
  local: "On this computer",
  chatgpt: "ChatGPT",
  claude: "Claude",
};

const ABOUT: Record<Source, string> = {
  local: "Free and private. Uses Ollama or LM Studio.",
  chatgpt: "Uses your own ChatGPT plan. You sign in with your browser.",
  claude: "Uses your Claude Console account, billed by use.",
};

export function ready(source: Source, s: Sources): boolean {
  if (source === "local") return s.localRunning;
  return source === "chatgpt" ? s.chatgptConnected : s.claude !== "none";
}

/** Builds the page and keeps it up to date. `changed` runs whenever the choice may have changed. */
export function modelsPage(changed: () => void): { node: HTMLElement; refresh: () => Promise<void> } {
  const node = el("div", { className: "sources" });
  const problems: Partial<Record<Source, string>> = {};
  let waiting: Source | null = null;
  let drawn = 0;

  async function refresh() {
    const turn = ++drawn;
    const s = await api.sources();
    const cards = (["local", "chatgpt", "claude"] as const).map((source) => card(source, s));
    if (turn !== drawn) return;
    node.replaceChildren(
      ...cards,
      el("button", { className: "link quit small", onclick: () => api.quit() }, "Quit SummarizeFlow"),
    );
    if (s.chatgptConnected && !s.planNoticeSeen) planNotice();
  }

  /** Does something for a source, showing that it's under way and what went wrong if it fails. */
  async function act(source: Source, work: () => Promise<unknown>) {
    delete problems[source];
    waiting = source;
    void refresh();
    try {
      await work();
    } catch (error) {
      const fail = asFail(error);
      if (fail.kind !== "cancelled") problems[source] = fail.message;
    }
    if (waiting === source) waiting = null;
    changed();
    await refresh();
  }

  function card(source: Source, s: Sources): HTMLElement {
    const usable = ready(source, s);
    const more = el("div", { className: "more" });
    const problem = problems[source];
    if (problem) more.append(el("p", { className: "bad" }, problem));

    if (waiting === source) {
      const text = source === "local" ? "Starting…" : "Waiting for your browser…";
      more.append(el("div", { className: "actions" }, el("span", { className: "quiet" }, text), source !== "local" && button("Cancel", () => api.stop())));
    } else {
      if (usable) more.append(picker(source));
      more.append(...{ local, chatgpt, claude }[source](s));
    }

    const radio = el("input", {
      type: "radio",
      name: "source",
      checked: s.selected === source,
      disabled: !usable,
      onchange: async () => {
        await api.choose(source, null);
        changed();
      },
    });
    return el(
      "section",
      { className: "source" },
      el("label", {}, radio, el("b", {}, SOURCE_NAMES[source]), el("span", { className: "about small" }, ABOUT[source])),
      more,
    );
  }

  function picker(source: Source): HTMLElement {
    const select = el("select", { disabled: true, aria: { label: `${SOURCE_NAMES[source]} model` } }, el("option", {}, "Loading models…"));
    select.onchange = async () => {
      await api.choose(source, select.value);
      changed();
      await refresh();
    };
    api.models(source).then(
      ({ models, selected }) => {
        const options = models.map((m) => el("option", { value: m.id, selected: m.id === selected }, m.note ? `${m.name} (${m.note})` : m.name));
        select.replaceChildren(...(options.length ? options : [el("option", {}, "No models installed")]));
        select.disabled = !options.length;
      },
      (error) => select.replaceWith(el("p", { className: "bad" }, asFail(error).message)),
    );
    return select;
  }

  function local(s: Sources): HTMLElement[] {
    if (s.localRunning) return [];
    if (s.ollamaInstalled) return [button("Start Ollama", () => act("local", api.startOllama), "main")];
    return [
      el("p", {}, "Install Ollama, download a model, then come back here."),
      el("div", { className: "actions" }, button("Get Ollama", () => api.openLink("ollama"), "main"), button("Check Again", refresh)),
    ];
  }

  function chatgpt(s: Sources): HTMLElement[] {
    const connect = (another: boolean) => act("chatgpt", () => api.connectChatgpt(another));
    if (!s.chatgptConnected) {
      return [
        button("Continue with ChatGPT", () => connect(false), "chatgpt"),
        ...(s.chatgptKnown ? [link("Use another account", () => connect(true))] : []),
      ];
    }
    const signOut = () =>
      act("chatgpt", async () => {
        if (!(await api.disconnectChatgpt())) {
          problems.chatgpt = "Signed out here, but OpenAI didn't confirm it. You can disconnect SummarizeFlow in ChatGPT's settings.";
        }
      });
    return [
      el("p", { className: "small quiet" }, `Using ChatGPT plan${s.chatgptEmail ? ` as ${s.chatgptEmail}` : ""}`),
      el("div", { className: "actions" }, button("Manage Usage", () => api.openLink("usage")), button("Sign Out", signOut)),
    ];
  }

  function claude(s: Sources): HTMLElement[] {
    if (s.claude === "key") return [button("Remove Key", () => act("claude", api.disconnectClaude))];
    if (s.claude !== "none") {
      const from = s.claude === "login" ? "Signed in through Claude Console" : "Using the key set on this computer";
      return [el("p", { className: "small quiet" }, from)];
    }
    const key = el("input", { type: "password", placeholder: "API key", autocomplete: "off", spellcheck: false, aria: { label: "Claude API key" } });
    const save = () => act("claude", () => api.connectClaude(key.value));
    key.onkeydown = (e) => {
      if (e.key === "Enter") void save();
    };
    const paste = [el("div", { className: "row" }, key, button("Connect", save, s.antInstalled ? "" : "main")), link("Get a key", () => api.openLink("claude-keys"))];
    if (s.antInstalled) {
      return [button("Sign In with Browser", () => act("claude", () => api.connectClaude(null)), "main"), el("p", { className: "small quiet" }, "or use a key"), ...paste];
    }
    return [...paste, link("How to sign in with your browser", () => api.openLink("ant"))];
  }

  return { node, refresh };
}

/** OpenAI asks apps to show this once, after the first sign-in. */
function planNotice() {
  if (document.querySelector("dialog")) return;
  const dialog: HTMLDialogElement = el(
    "dialog",
    {},
    el("h2", {}, "You're using your ChatGPT plan"),
    el("p", {}, "Summaries and answers here count toward your ChatGPT plan. You can manage usage in ChatGPT's settings."),
    button("Got It", () => dialog.close(), "main"),
  );
  dialog.onclose = () => {
    void api.noticeSeen();
    dialog.remove();
  };
  document.getElementById("panel")!.append(dialog);
  dialog.showModal();
}

export function button(label: string, onclick: () => unknown, kind = ""): HTMLButtonElement {
  return el("button", { className: `button ${kind}`.trim(), onclick: () => void onclick() }, label);
}

export function link(label: string, onclick: () => unknown): HTMLButtonElement {
  return el("button", { className: "link small", onclick: () => void onclick() }, label);
}
