*“I asked my AI to summarize my codebase. It replied, ‘You could’ve just written cleaner comments.’”*

# SummarizeFlow

[![License: MIT](https://img.shields.io/badge/license-MIT-blue)](LICENSE)
![Runs on Windows, macOS and Linux](https://img.shields.io/badge/platform-Windows%20%7C%20macOS%20%7C%20Linux-lightgrey)
[![Built with Tauri 2](https://img.shields.io/badge/Tauri-2-24C8DB?logo=tauri&logoColor=white)](https://tauri.app)
[![Rust 1.94.1 or later](https://img.shields.io/badge/Rust-1.94.1%2B-000000?logo=rust&logoColor=white)](https://rustup.rs)
[![TypeScript, no framework](https://img.shields.io/badge/TypeScript-no%20framework-3178C6?logo=typescript&logoColor=white)](src)
[![Local models through Ollama or LM Studio](https://img.shields.io/badge/local%20models-Ollama%20%7C%20LM%20Studio-555?logo=ollama&logoColor=white)](#choosing-a-model)

A small bubble that floats on your desktop. Drop a folder on it and it explains every file, tells you how the
project fits together, and answers questions about it.

It runs on Windows, macOS and Linux, and works with models on your own computer, with ChatGPT, or with Claude.

<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/images/bubble-dark.png">
    <img src="docs/images/bubble.png" width="76" alt="The bubble">
  </picture>
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/images/bubble-working-dark.png">
    <img src="docs/images/bubble-working.png" width="76" alt="The bubble with a progress ring while it works">
  </picture>
</p>
<p align="center">
  <picture>
    <source media="(prefers-color-scheme: dark)" srcset="docs/images/overview-dark.png">
    <img src="docs/images/overview.png" width="400" alt="The panel showing an overview of a small project: what it is, how it fits together and where to start reading">
  </picture>
</p>

[Getting started](#getting-started) · [Usage examples](#usage-examples) · [Choosing a model](#choosing-a-model) ·
[How it works](#how-it-works) · [Development](#development)

## Getting started

**1. Get a model.** For one that runs on your computer, install [Ollama](https://ollama.com/download) and download a
model. This one is about 3 GB:

```bash
ollama pull gemma3:4b
```

Larger models give better answers if your computer has the memory. With 24 GB of graphics memory, try
`muse-glimmer-1.5:30b`, a download of 19 GB. To use ChatGPT or Claude instead, skip this step.

**2. Build the app.** You need [Node.js](https://nodejs.org) 20.19 or later, [Rust](https://rustup.rs) 1.94.1 or later,
and Tauri's [system libraries](https://tauri.app/start/prerequisites/) for your platform.

```bash
git clone https://github.com/GhoshSrinjoy/SummarizeFlow.git
cd SummarizeFlow
npm install
npm run package
```

**3. Install it** from `src-tauri/target/release/bundle`. The installers aren't signed, so Windows and macOS will warn you
the first time you open one.

**4. Open a folder.** Click the bubble, choose a folder, and press **Summarise**.

## Usage examples

These use a small sample project that plans trips between cities, with a 3 GB model running locally.

### Get to know a project

Drop its folder on the bubble. Before anything is read by a model, you see how many files there are, how they link, and
which were left out for being private. Press **Summarise** for the overview shown at the top of this page, with a summary
of every file underneath.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/images/folder-dark.png">
  <img src="docs/images/folder.png" width="360" alt="The panel after opening a folder: 6 files, 5 links between them, and .env listed as private and not read">
</picture>

### Ask about it

Type a question in the box. Each answer lists the files it is based on, and you can follow up.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/images/question-dark.png">
  <img src="docs/images/question.png" width="360" alt="Asking what happens if the weather service is down, and the answer">
</picture>

It helps to name a file, a feature or a behaviour, as in *How does `app.py` use `routes.py`?* Small models miss things now
and then, so choose a larger one, ChatGPT or Claude when the details matter.

### Summarise some text

You don't need a folder. Paste an email, an article or an error message into the box and say what you want from it.

### Save the result

Press the save button and choose Markdown, or JSON that follows your folder structure:

```json
{
  "project": "trip-planner",
  "overview": "This project is a trip planner application that calculates the shortest route ...",
  "files": {
    "app.py": "This file is the main entry point for the trip planning application. ...",
    "store.py": "This Python file manages a list of planned trips stored in a JSON file ...",
    "web": {
      "map.js": "This JavaScript file fetches a list of trips from a JSON file ..."
    }
  }
}
```

That makes it easy to use in scripts. With [jq](https://jqlang.org), for example:

```bash
jq -r '.files.web["map.js"]' trip-planner-summary.json
```

## Choosing a model

Click the model name under the message box.

<picture>
  <source media="(prefers-color-scheme: dark)" srcset="docs/images/models-dark.png">
  <img src="docs/images/models.png" width="360" alt="The model page, with a choice of this computer, ChatGPT or Claude">
</picture>

| Source | What you need | Where your files go |
| --- | --- | --- |
| **On this computer** | [Ollama](https://ollama.com/download) or LM Studio, with a model downloaded | Nowhere. Ollama's *cloud* models are the exception, and are labelled. |
| **ChatGPT** | A ChatGPT account. Your usual browser opens and you approve. | OpenAI. Use counts toward your ChatGPT plan. |
| **Claude** | A [Claude Console](https://platform.claude.com) API key, or a browser sign-in made with Anthropic's [`ant`](https://platform.claude.com/docs/en/cli-sdks-libraries/cli/quickstart) tool | Anthropic. Billed to your Console account. |

ChatGPT uses OpenAI's [Sign in with ChatGPT](https://developers.openai.com/siwc/token-sharing-open-source) for open-source
apps. Claude Pro and Max plans can't be used here, because Anthropic
[doesn't allow](https://code.claude.com/docs/en/legal-and-compliance) other apps to use a Claude.ai sign-in.

Your Claude key is kept in the system keychain. ChatGPT tokens are kept in a file in the app's data folder that only your
user account can read.

## Using the bubble

- **Click** it to open the panel. **Esc** closes it again.
- **Drag** it anywhere. It stays on top and remembers its place.
- **Drop a folder** on it to open that folder.
- **Right-click** it to quit.
- You can close the panel while it works. A ring around the bubble shows progress, and stays full when it's done.

## How it works

1. **Reads the folder.** It follows `.gitignore` and leaves out media, lock files, generated files and anything over
   2 MB. Files that look like credentials (`.env`, private keys and similar) are never read, and are listed so you can see
   which they were.
2. **Links the files.** It works out which files import which, for Python, JavaScript and TypeScript, Rust, Go, Java,
   Kotlin, Scala, C, C++ and HTML.
3. **Shortens the code.** A syntax tree shows where functions begin and end. Long ones are cut to how each of their steps
   begins, with a note on what was left out. Names, signatures and comments stay. This takes a third to a half off what the
   model has to read.
4. **Summarises each file**, starting with the ones others depend on. Small files share a request and several requests run
   at once. A file that is still too long is read from beginning to end in parts that overlap a little. Before each part,
   the model is reminded of its notes on the ones before.
5. **Writes an overview**: what the project is, how it fits together, and where to start reading.
6. **Answers questions.** The model picks the files to read from a list of what each one is about and defines, and a word
   search adds what it may have missed. Of long code it sees the outline, with the functions that match in full. Of other
   long files it sees the notes and the passages that match. Each answer lists the files it is based on.

Summaries are kept on your computer. Next time, only files that changed are read again, and a long file continues where it
was stopped.

### Fitting the model to your computer

How much a model can read at once depends on graphics memory. If the model doesn't fit there completely, it becomes several
times slower. So with Ollama, the app looks at how much is free, and asks for as much context as fits next to the model:
between 8,192 and 32,768 tokens. The parts of a long file are cut to match. If the free memory can't be read, it asks for
16,384. Should loading fail, it tries again, with less if it has to.

A small model sometimes loses its way and repeats itself without end. The app notices, stops it and asks once more.

## Development

```bash
npm run app            # run it while developing
npm run package        # build an installer for this system
npm run build && cargo test --lib --manifest-path src-tauri/Cargo.toml
```

Each system builds its own installers. The **Build** workflow on GitHub does all three, and pushing a tag such as
`v2.0.0` puts them in a draft release.

On Linux, Wayland doesn't let apps place their own windows or stay on top, so the bubble may behave like an ordinary
window there. X11 has no such limit.

### How it's put together

The interface is plain TypeScript with no framework. Everything else is Rust, so sign-ins and file contents stay out of
the web view. It is built with [Tauri](https://tauri.app), which uses the browser engine your system already has.

| File | What it does |
| --- | --- |
| `src/main.ts` | The bubble: clicking, dragging, dropping |
| `src/panel.ts` | The chat panel |
| `src/models.ts` | Choosing and connecting a model |
| `src-tauri/src/lib.rs` | What the interface can ask for |
| `src-tauri/src/window.rs` | Turning the bubble into the panel and back |
| `src-tauri/src/scan.rs` | Reading a folder and linking its files |
| `src-tauri/src/code.rs` | Shortening code and finding its functions |
| `src-tauri/src/summarize.rs` | Summaries and the overview |
| `src-tauri/src/ask.rs` | Finding the right files for a question |
| `src-tauri/src/providers/` | Local models, ChatGPT and Claude |

## License

[MIT](LICENSE)

---

More of my work: [projects](https://ghoshsrinjoy.github.io/projects/) and [machine learning playgrounds](https://ghoshsrinjoy.github.io/spaces/) that run in your browser.
