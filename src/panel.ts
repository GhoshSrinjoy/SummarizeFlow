// The chat panel: choose a folder, watch it being read, then ask about it.

import { api, asFail, type Fail, type Folder, type Progress, type Sources, type Turn } from "./api";
import { el, icon, markdown } from "./dom";
import { button, link, modelsPage, ready, SOURCE_NAMES } from "./models";

interface Hooks {
  collapse: () => void;
  /** 0 to 1 while working, or null when idle. Shown around the bubble. */
  progress: (done: number | null) => void;
}

export function createPanel(root: HTMLElement, hooks: Hooks) {
  let folder: Folder | null = null;
  let sources: Sources | null = null;
  let summarized = false;
  let busy = false;
  let choosing = false;
  let turns: Turn[] = [];
  /** Changes when the folder does, so that late results for the old one are dropped. */
  let session = 0;

  // ---- Frame ----

  const title = el("h1");
  const lead = el("button", { className: "tool" });
  const save = tool("save", "Save summary", saveSummary);
  const other = tool("folder", "Choose another folder", pick);
  const header = el("header", {}, el("div", {}, lead), title, el("div", { className: "end" }, save, other));
  header.setAttribute("data-tauri-drag-region", "");

  const top = el("div");
  const log = el("div", { className: "log", aria: { live: "polite" } });
  const body = el("div", { className: "body" }, top, log);

  const input = el("textarea", { rows: 1, aria: { label: "Message" } });
  const send = el("button", { className: "send" });
  const model = el("button", { className: "model", title: "Choose a model", onclick: () => showModels(true) }, el("span"), icon("chevron"));
  const plan = el("span", { className: "plan" });
  const footer = el("footer", {}, el("div", { className: "composer" }, input, send), el("div", { className: "under" }, model, plan));
  const models = modelsPage(() => void refreshSource());
  root.append(header, body, footer);

  input.oninput = () => drawControls();
  input.onkeydown = (e) => {
    if (e.key === "Enter" && !e.shiftKey && !e.isComposing) {
      e.preventDefault();
      if (!busy) void ask();
    }
  };
  send.onclick = () => (busy ? api.stop() : ask());

  function tool(name: "save" | "folder", label: string, onclick: () => unknown) {
    return el("button", { className: "tool", title: label, aria: { label }, onclick: () => void onclick() }, icon(name));
  }

  function drawControls() {
    title.textContent = choosing ? "Model" : (folder?.name ?? "SummarizeFlow");
    const label = choosing ? "Back" : "Collapse to bubble";
    lead.replaceChildren(icon(choosing ? "back" : "collapse"));
    lead.title = label;
    lead.setAttribute("aria-label", label);
    lead.onclick = () => (choosing ? showModels(false) : hooks.collapse());
    save.hidden = choosing || !summarized;
    other.hidden = choosing || !folder || busy;
    footer.hidden = choosing;

    input.placeholder = folder ? `Ask about ${folder.name}` : "Ask, or paste text to summarise";
    send.disabled = !busy && !input.value.trim();
    send.replaceChildren(icon(busy ? "stop" : "send"));
    send.title = busy ? "Stop" : "Send";
    send.setAttribute("aria-label", send.title);
    model.disabled = busy;
  }

  // ---- Model ----

  let named = 0;
  async function refreshSource() {
    const turn = ++named;
    const now = await api.sources();
    if (turn !== named) return;
    sources = now;
    const name = model.querySelector("span")!;
    const usable = ready(now.selected, now);
    name.textContent = usable ? SOURCE_NAMES[now.selected] : "Choose a model";
    plan.replaceChildren(
      ...(now.selected === "chatgpt" && usable ? ["Using ChatGPT plan · ", link("Manage usage", () => api.openLink("usage"))] : []),
    );
    if (usable) {
      const list = await api.models(now.selected).catch(() => null);
      if (turn !== named) return;
      const chosen = list?.models.find((m) => m.id === list.selected);
      cloudNote = chosen?.note?.includes("cloud") ? "Ollama's cloud" : null;
      if (chosen) {
        const where = now.selected === "local" ? (cloudNote ?? "on this computer") : SOURCE_NAMES[now.selected];
        name.textContent = `${chosen.name}, ${where}`;
      }
    }
    if (folder && !busy) {
      const mine = session;
      const seen = await api.folderView();
      if (turn === named && mine === session && seen) folder = seen;
    }
    drawTop();
    drawControls();
  }
  let cloudNote: string | null = null;

  function showModels(show: boolean) {
    choosing = show;
    body.replaceChildren(...(show ? [models.node] : [top, log]));
    drawControls();
    if (show) void models.refresh();
    else input.focus();
  }

  // ---- Folder ----

  async function pick() {
    await load(() => api.pickFolder());
  }

  async function openPath(path: string) {
    await load(() => api.openFolder(path));
  }

  async function load(get: () => Promise<Folder | null>) {
    if (choosing) showModels(false);
    let next: Folder | null;
    try {
      next = await get();
    } catch (error) {
      say(asFail(error));
      return;
    }
    if (!next) return;
    folder = next;
    session++;
    // Work on the previous folder was stopped, and its results will be dropped.
    busy = false;
    hooks.progress(null);
    summarized = false;
    turns = [];
    log.replaceChildren();
    drawTop();
    drawControls();
    // Nothing new to read, so there is nothing to confirm.
    if (next.remaining === 0) await summarize();
  }

  function drawTop() {
    if (summarized || busy) return;
    if (!folder) {
      const last = sources?.lastFolder;
      const start = el(
        "div",
        { className: "start" },
        icon("folder"),
        el("h2", {}, "Summarise a folder"),
        el("p", {}, "Get a plain explanation of every file, then ask questions about them."),
        button("Choose Folder…", pick, "main"),
        last ? link(`Open ${last.split(/[\\/]/).pop()} again`, () => openPath(last)) : el("span", { className: "small quiet" }, "or drop one here"),
      );
      top.replaceChildren(log.childElementCount ? "" : start);
      return;
    }
    const { files, read, remaining, skipped, links } = folder;
    const count = remaining ?? files;
    const usable = sources ? ready(sources.selected, sources) : false;
    const rows: [string, string][] = [["Files", files.toLocaleString()]];
    if (read) rows.push(["Already read", read.toLocaleString()]);
    if (links) rows.push(["Links between files", links.toLocaleString()]);
    const left = [
      [skipped.binary, "media or binary"],
      [skipped.generated, "generated"],
      [skipped.too_large, "over 2 MB"],
      [skipped.unreadable, "unreadable"],
    ].filter(([n]) => n);
    if (left.length) rows.push(["Skipped", left.map(([n, what]) => `${n} ${what}`).join(", ")]);
    if (skipped.secret.length) rows.push(["Private, not read", skipped.secret.join(", ")]);

    top.replaceChildren(
      el(
        "div",
        { className: "folder" },
        el("h2", {}, folder.name),
        el("dl", {}, ...rows.flatMap(([k, v]) => [el("dt", {}, k), el("dd", {}, v)])),
        el("p", { className: "quiet" }, usable ? destination() : "Choose a model to read this folder with."),
        el(
          "div",
          { className: "actions" },
          usable
            ? button(count ? `Summarise ${count.toLocaleString()} ${count === 1 ? "File" : "Files"}` : "Summarise", summarize, "main")
            : button("Choose Model…", () => showModels(true), "main"),
        ),
      ),
    );
  }

  /** Where the files are about to go. Someone pressing the button should know. */
  function destination(): string {
    if (sources?.selected === "chatgpt") return "File contents will be sent to OpenAI and count toward your ChatGPT plan.";
    if (sources?.selected === "claude") return "File contents will be sent to Anthropic and billed to your Claude Console account.";
    return cloudNote ? `File contents will be sent to ${cloudNote}.` : "Everything stays on this computer.";
  }

  async function summarize() {
    if (!folder || busy) return;
    const mine = session;
    const { name } = folder;
    const fill = el("i");
    fill.style.width = "0";
    // A large model can take half a minute to load, and that shouldn't look like being stuck.
    const what = el("span", {}, sources?.selected === "local" ? "Loading the model…" : "Starting…");
    const count = el("span");
    const feed = el("div", { className: "feed" });
    top.replaceChildren(
      el(
        "div",
        { className: "folder" },
        el("h2", {}, `Reading ${name}`),
        el("div", { className: "progress" }, fill),
        el("p", { className: "now small quiet" }, what, count),
        feed,
      ),
    );
    log.replaceChildren();
    setBusy(true);
    hooks.progress(0);

    let reply: Reply | null = null;
    const on = (p: Progress) => {
      if (mine !== session) return;
      if (p.type === "files") {
        const part = p.done / Math.max(p.total, 1);
        fill.style.width = `${part * 100}%`;
        if (p.path) what.textContent = p.path;
        if (p.summary) feed.prepend(entry(p.path, p.summary));
        while (feed.childElementCount > 30) feed.lastElementChild!.remove();
        count.textContent = `${p.done.toLocaleString()} of ${p.total.toLocaleString()}`;
        hooks.progress(part * 0.95);
      } else if (p.type === "part") {
        what.textContent = `${p.path}, part ${p.part} of ${p.parts}`;
      } else if (p.type === "overview") {
        what.textContent = "Writing the overview…";
        count.textContent = "";
      } else {
        if (!reply) {
          top.replaceChildren();
          reply = startReply();
        }
        reply.add(p.text);
      }
    };

    try {
      const done = await api.summarize(on);
      if (mine !== session) return;
      summarized = true;
      top.replaceChildren();
      reply ??= startReply();
      const time = done.seconds < 1 ? "under a second" : `${Math.round(done.seconds)} s`;
      const read = done.files.length - done.reused;
      const parts = read ? [`Read ${read.toLocaleString()} ${read === 1 ? "file" : "files"} in ${time}`] : ["Nothing changed since last time"];
      if (read && done.reused) parts.push(`${done.reused.toLocaleString()} unchanged`);
      reply.finish(
        done.overview,
        el("p", { className: "foot" }, parts.join(" · ")),
        el("details", { className: "foot" }, el("summary", {}, "All file summaries"), el("div", { className: "feed" }, ...done.files.map(([f, s]) => entry(f, s)))),
        done.failed.length > 0 && files("Couldn't be read", done.failed),
      );
      body.scrollTop = 0;
    } catch (error) {
      if (mine !== session) return;
      const fail = asFail(error);
      reply?.remove();
      if (fail.kind !== "cancelled") say(fail, summarize);
    } finally {
      if (mine === session) {
        setBusy(false);
        hooks.progress(null);
        // Files read before a stop are kept, so the count to show has changed.
        if (!summarized) await refreshSource();
      }
    }
  }

  // ---- Conversation ----

  async function ask() {
    const text = input.value.trim();
    if (!text) return;
    if (sources && !ready(sources.selected, sources)) {
      showModels(true);
      return;
    }
    input.value = "";
    if (!folder) top.replaceChildren();
    log.append(el("div", { className: "you" }, text));
    body.scrollTop = body.scrollHeight;
    await answer(text);
  }

  async function answer(text: string) {
    const mine = session;
    const reply = startReply();
    setBusy(true);
    try {
      const done = await api.ask([...turns, { user: true, text }], (t) => mine === session && reply.add(t));
      if (mine !== session) return;
      turns.push({ user: true, text }, { user: false, text: done.text });
      const n = done.sources.length;
      reply.finish(done.text, n > 0 && files(`Based on ${n} ${n === 1 ? "file" : "files"}`, done.sources));
    } catch (error) {
      if (mine !== session) return;
      const fail = asFail(error);
      if (fail.kind === "cancelled" && reply.text) {
        // Keep what was written; a follow-up may be about it.
        turns.push({ user: true, text }, { user: false, text: reply.text });
        reply.finish(reply.text, el("p", { className: "foot" }, "Stopped"));
      } else {
        reply.remove();
        if (fail.kind !== "cancelled") say(fail, () => answer(text));
      }
    } finally {
      if (mine === session) {
        setBusy(false);
        input.focus();
      }
    }
  }

  function entry(path: string, summary: string) {
    return el("div", {}, fileLink(path), markdown(summary));
  }

  function fileLink(path: string) {
    return el("button", { className: "link", title: "Show in folder", onclick: () => void api.reveal(path) }, path);
  }

  function files(label: string, list: string[]) {
    return el(
      "details",
      { className: "foot" },
      el("summary", {}, label),
      ...list.map(fileLink),
    );
  }

  type Reply = ReturnType<typeof startReply>;
  function startReply() {
    const text = el("div", { className: "text" }, el("div", { className: "wait", aria: { label: "Working" } }, el("i"), el("i"), el("i")));
    const node = el("div", { className: "reply" }, text);
    let all = "";
    let due = false;
    follow(() => log.append(node));
    const draw = () => {
      due = false;
      if (all.trim()) follow(() => text.replaceChildren(markdown(all)));
    };
    return {
      get text() {
        return all;
      },
      add(more: string) {
        all += more;
        if (!due) {
          due = true;
          requestAnimationFrame(draw);
        }
      },
      finish(final: string, ...extra: (Node | false)[]) {
        all = final;
        draw();
        follow(() => node.append(...extra.filter((e): e is Node => e !== false)));
      },
      remove: () => node.remove(),
    };
  }

  /** Keeps the newest text in view, unless the reader has scrolled up. */
  function follow(change: () => void) {
    const atEnd = body.scrollHeight - body.scrollTop - body.clientHeight < 40;
    change();
    if (atEnd) body.scrollTop = body.scrollHeight;
  }

  function say(fail: Fail, again?: () => unknown) {
    const node = el("div", { className: "notice bad", role: "alert" }, el("p", {}, fail.message));
    const actions = el("div", { className: "actions" });
    if (fail.kind === "limit") actions.append(button("Manage Usage", () => api.openLink("usage"), "main"));
    if (fail.kind === "offline" || fail.kind === "signin" || fail.kind === "limit") {
      actions.append(button("Choose Model…", () => showModels(true), fail.kind === "limit" ? "" : "main"));
    }
    if (again) {
      actions.append(
        button("Try Again", () => {
          node.remove();
          return again();
        }),
      );
    }
    if (actions.childElementCount) node.append(actions);
    if (!folder) top.replaceChildren();
    log.append(node);
    body.scrollTop = body.scrollHeight;
  }

  async function saveSummary() {
    try {
      const name = await api.save();
      if (name) {
        save.replaceChildren(icon("check"));
        save.title = `Saved ${name}`;
        setTimeout(() => {
          save.replaceChildren(icon("save"));
          save.title = "Save summary";
        }, 2000);
      }
    } catch (error) {
      say(asFail(error));
    }
  }

  function setBusy(value: boolean) {
    busy = value;
    drawControls();
  }

  drawControls();
  drawTop();

  return {
    openPath,
    refresh: refreshSource,
    focus: () => !choosing && input.focus(),
    /** Escape goes back one step. */
    escape: () => (choosing ? showModels(false) : hooks.collapse()),
  };
}
