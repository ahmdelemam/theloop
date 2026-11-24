import { invoke } from "@tauri-apps/api/core";
import { listen } from "@tauri-apps/api/event";
import { open } from "@tauri-apps/plugin-dialog";
import { EditorState } from "@codemirror/state";
import { EditorView, keymap } from "@codemirror/view";
import { basicSetup } from "codemirror";
import { oneDark } from "@codemirror/theme-one-dark";
import { MergeView } from "@codemirror/merge";
import { javascript } from "@codemirror/lang-javascript";
import { python } from "@codemirror/lang-python";
import { rust } from "@codemirror/lang-rust";
import { json } from "@codemirror/lang-json";
import { markdown } from "@codemirror/lang-markdown";
import { html } from "@codemirror/lang-html";
import { css } from "@codemirror/lang-css";
import { go } from "@codemirror/lang-go";
import { yaml } from "@codemirror/lang-yaml";
import { budgetBody, budgetLabel, budgetSummary, readBudget } from "./budget-model.js";
import {
  STORAGE_KEY,
  modelLabel,
  pickerModels,
  readSettings,
  toggleModel,
} from "./settings-model.js";
import { renderSettingsPanel } from "./settings-ui.js";
import { partsFromAssistant } from "./transcript-model.js";

function loadStoredPrefs() {
  try {
    return readSettings(localStorage.getItem(STORAGE_KEY));
  } catch {
    return readSettings(null);
  }
}

const initialPrefs = loadStoredPrefs();

const quietTheme = EditorView.theme(
  {
    "&": { color: "#d4d4d4", backgroundColor: "#1e1e1e" },
    ".cm-content": { caretColor: "#d4d4d4" },
    ".cm-cursor, .cm-dropCursor": { borderLeftColor: "#d4d4d4" },
    "&.cm-focused > .cm-scroller > .cm-selectionLayer .cm-selectionBackground, .cm-selectionBackground, .cm-content ::selection":
      { backgroundColor: "#3a3d42" },
    ".cm-activeLine": { backgroundColor: "rgba(255,255,255,0.04)" },
    ".cm-activeLineGutter": { backgroundColor: "rgba(255,255,255,0.04)" },
    ".cm-gutters": { backgroundColor: "#1e1e1e", color: "#5c5c5c", border: "none" },
    ".cm-searchMatch": { backgroundColor: "#5a5a5a66", outline: "1px solid #8a8a8a" },
    ".cm-searchMatch.cm-searchMatch-selected": { backgroundColor: "#8a8a8a55" },
    ".cm-selectionMatch": { backgroundColor: "#ffffff14" },
    "&.cm-focused .cm-matchingBracket, &.cm-focused .cm-nonmatchingBracket": {
      backgroundColor: "#ffffff18",
    },
    "&.cm-focused": { outline: "none" },
    ".cm-scroller": {
      fontFamily: 'ui-monospace, "SF Mono", Menlo, Consolas, monospace',
      fontSize: "13px",
      lineHeight: "1.5",
    },
  },
  { dark: true },
);

const FOLDER_ICON =
  '<path fill="currentColor" d="M1.8 3.7c0-.6.5-1.1 1.1-1.1h3.1L7.2 3.9h5.9c.6 0 1.1.5 1.1 1.1v6.9c0 .6-.5 1.1-1.1 1.1H2.9c-.6 0-1.1-.5-1.1-1.1V3.7z"/>';
const FILE_ICON =
  '<path fill="none" stroke="currentColor" stroke-width="1.2" d="M4 1.8h5.1L12.2 5v9.2H4V1.8z"/><path fill="none" stroke="currentColor" stroke-width="1.2" d="M9 1.9V5h3.1"/>';
const TOOL_ICON =
  '<path fill="none" stroke="currentColor" stroke-width="1.3" stroke-linecap="round" stroke-linejoin="round" d="M3 4.2 6.3 8 3 11.8"/><path fill="none" stroke="currentColor" stroke-width="1.3" stroke-linecap="round" d="M8.2 12H13"/>';
const SUB_ICON =
  '<circle cx="5" cy="5.2" r="1.5" fill="currentColor"/><circle cx="11" cy="10.8" r="1.5" fill="currentColor"/><path d="M6.3 6.3 9.6 9.5" fill="none" stroke="currentColor" stroke-width="1.2" stroke-linecap="round"/>';
const THINK_ICON =
  '<path fill="none" stroke="currentColor" stroke-width="1.2" stroke-linecap="round" d="M3.2 8.2a4.8 4.8 0 1 1 1.4 3.4L3 13.2l1.6-1.2"/><path fill="none" stroke="currentColor" stroke-width="1.2" stroke-linecap="round" d="M6.2 7.2h.01M8 7.2h.01M9.8 7.2h.01"/>';

const state = {
  folder: null,
  side: "files",
  expanded: new Set(),
  dirs: {},
  openDirs: new Set(),
  activePath: null,
  tabs: [],
  activeTab: null,
  mountedKey: null,
  mountedId: null,
  sessions: [],
  activeSession: null,
  events: [],
  userMessages: [],
  status: null,
  budgets: {},
  models: pickerModels([], initialPrefs, false),
  catalog: [],
  catalogLoaded: false,
  prefs: initialPrefs,
  tokenPresent: false,
  settingsSection: "general",
  settingsQuery: "",
  healthNote: null,
  agents: [
    { name: "main", description: "" },
    { name: "explore", description: "Read-only codebase exploration" },
    { name: "implement", description: "Write and edit code" },
    { name: "general", description: "General-purpose worker" },
  ],
  mode: initialPrefs.defaultMode,
  sending: false,
  note: "",
};

let editorView = null;
let toastTimer = 0;

function inDesktop() {
  return Boolean(window.__TAURI_INTERNALS__);
}

function h(tag, attrs, kids) {
  const node = document.createElement(tag);
  for (const [key, value] of Object.entries(attrs || {})) {
    if (value == null || value === false) continue;
    if (key === "class") node.className = String(value);
    else node.setAttribute(key, value === true ? "" : String(value));
  }
  for (const kid of kids || []) {
    if (kid == null || kid === false) continue;
    node.append(kid);
  }
  return node;
}

function icon(markup, className = "tool-ico") {
  const holder = document.createElement("span");
  holder.innerHTML = `<svg viewBox="0 0 16 16" width="14" height="14" class="${className}" aria-hidden="true">${markup}</svg>`;
  return holder.firstChild;
}

function oneLine(text) {
  const flat = String(text || "").replace(/\s+/g, " ").trim();
  if (!flat) return "";
  return flat.length > 72 ? `${flat.slice(0, 72)}…` : flat;
}

function toast(message) {
  const el = document.getElementById("toast");
  el.textContent = String(message || "");
  clearTimeout(toastTimer);
  toastTimer = setTimeout(() => {
    el.textContent = "";
  }, 6000);
}

function eventType(event) {
  return String(event?.type || "")
    .toLowerCase()
    .replaceAll("_", "");
}

function normalizeStatus(status) {
  const flat = String(status || "")
    .toLowerCase()
    .replaceAll("_", "");
  if (flat === "awaitingapproval") return "awaiting_approval";
  return flat || "idle";
}

function prettyStatus(status) {
  return normalizeStatus(status).replaceAll("_", " ");
}

function modeMark(mode) {
  if (mode === "orchestrated") return "· plan";
  if (mode === "parallel") return "· multi";
  return "";
}

function money(value) {
  const amount = Number(value) || 0;
  if (amount === 0) return "$0.00";
  if (Math.abs(amount) < 0.01) return `$${amount.toFixed(6)}`;
  return `$${amount.toFixed(4)}`;
}

function fileName(path) {
  const parts = String(path || "").split("/");
  return parts[parts.length - 1] || path;
}

function activeTab() {
  return state.tabs.find((tab) => tab.id === state.activeTab) || null;
}

function languageOf(path) {
  const ext = path.split(".").pop()?.toLowerCase();
  switch (ext) {
    case "js":
    case "mjs":
    case "cjs":
      return javascript();
    case "jsx":
      return javascript({ jsx: true });
    case "ts":
      return javascript({ typescript: true });
    case "tsx":
      return javascript({ typescript: true, jsx: true });
    case "py":
      return python();
    case "rs":
      return rust();
    case "json":
      return json();
    case "md":
      return markdown();
    case "html":
    case "htm":
      return html();
    case "css":
      return css();
    case "go":
      return go();
    case "yml":
    case "yaml":
      return yaml();
    default:
      return null;
  }
}

function writePrefs(next) {
  state.prefs = next;
  try {
    localStorage.setItem(STORAGE_KEY, JSON.stringify(next));
  } catch {
    /* the picker still follows the in-memory selection */
  }
}

const BUDGET_FIELDS = ["turns", "tokens", "cost", "secs"];

function budgetFields() {
  return BUDGET_FIELDS.map((key) => [key, document.getElementById(`budget-${key}`)]).filter(
    ([, el]) => el,
  );
}

function readBudgetInputs() {
  const next = { ...state.prefs.budget };
  for (const [key, el] of budgetFields()) next[key] = el.value;
  writePrefs({ ...state.prefs, budget: next });
  renderBudget();
  return next;
}

function renderBudget(fill = false) {
  const row = document.getElementById("budget-row");
  const toggle = document.getElementById("budget-toggle");
  if (!row || !toggle) return;
  const budget = readBudget(state.prefs.budget);
  if (fill) {
    for (const [key, el] of budgetFields()) el.value = budget[key];
  }
  const label = budgetLabel(budget);
  toggle.textContent = label ? `Budget · ${label}` : "Budget";
  toggle.dataset.set = label ? "true" : "false";
  toggle.setAttribute("aria-expanded", row.hidden ? "false" : "true");
}

function fillSelects() {
  const model = document.getElementById("model");
  const agent = document.getElementById("agent");
  const modelValue = model.value || state.prefs.defaultModel || "main";
  const agentValue = agent.value || state.prefs.defaultAgent || "main";
  model.replaceChildren(
    ...state.models.map((id) => {
      const option = new Option(modelLabel(id, state.catalog), id);
      option.title = id;
      return option;
    }),
  );
  const nextModel = state.models.includes(modelValue) ? modelValue : state.models[0];
  if (nextModel) model.value = nextModel;
  model.title = modelLabel(model.value, state.catalog);
  if (nextModel && state.prefs.defaultModel !== nextModel) {
    writePrefs({ ...state.prefs, defaultModel: nextModel });
  }
  agent.replaceChildren(
    ...state.agents.map((item) => {
      const option = new Option(item.name, item.name);
      option.title = item.description || "";
      return option;
    }),
  );
  const names = state.agents.map((item) => item.name);
  const nextAgent = names.includes(agentValue) ? agentValue : names[0] || "main";
  agent.value = nextAgent;
  if (nextAgent && state.prefs.defaultAgent !== nextAgent) {
    writePrefs({ ...state.prefs, defaultAgent: nextAgent });
  }
}

function setSide(side) {
  state.side = side === "agent" ? "agent" : "files";
  renderChrome();
}

function renderChrome() {
  const files = state.side !== "agent";
  const label = document.getElementById("folder-label");
  label.textContent = files ? state.folder?.name || "No folder" : "History";
  label.title = state.folder?.path || "";
  document.getElementById("st-folder").textContent = state.folder?.name || "No folder";
  document.getElementById("nav-files").classList.toggle("on", files);
  document.getElementById("nav-agent").classList.toggle("on", !files);
  document.getElementById("nav-files").setAttribute("aria-pressed", files ? "true" : "false");
  document.getElementById("nav-agent").setAttribute("aria-pressed", files ? "false" : "true");
  document.getElementById("sessions").hidden = files;
  document.getElementById("tree").hidden = !files;
}

function renderSessions() {
  const host = document.getElementById("sessions");
  if (!state.sessions.length) {
    host.replaceChildren(h("p", { class: "empty" }, ["No sessions yet."]));
    return;
  }
  host.replaceChildren(
    ...state.sessions.map((session) => {
      const status =
        state.status?.id === session.id ? state.status.status : session.status;
      const button = h(
        "button",
        {
          class: `session${session.id === state.activeSession ? " on" : ""}`,
          type: "button",
          title: `${prettyStatus(status)} ${modeMark(session.mode)}`.trim(),
        },
        [
          h("span", { class: "session-title" }, [session.title || session.id]),
          h("span", { class: `dot ${normalizeStatus(status)}` }),
        ],
      );
      button.addEventListener("click", () => selectSession(session.id));
      return button;
    }),
  );
}

function renderTree() {
  const host = document.getElementById("tree");
  if (!state.folder) {
    host.replaceChildren(h("p", { class: "empty" }, ["Open a folder to see files."]));
    return;
  }
  host.replaceChildren(renderDir("", 0));
}

function renderDir(rel, depth) {
  const frag = document.createDocumentFragment();
  const entries = state.dirs[rel];
  if (!entries) {
    if (rel === "") frag.append(h("p", { class: "empty" }, ["Loading…"]));
    return frag;
  }
  for (const entry of entries) {
    const row = h(
      "button",
      {
        class: `tree-row d${Math.min(depth, 12)}${state.activePath === entry.path ? " on" : ""}`,
        type: "button",
        title: entry.path,
      },
      [
        h("span", { class: "twist" }, [
          entry.is_dir ? (state.openDirs.has(entry.path) ? "▾" : "▸") : "",
        ]),
        icon(entry.is_dir ? FOLDER_ICON : FILE_ICON, "ico"),
        h("span", { class: "tree-name" }, [entry.name]),
      ],
    );
    row.addEventListener("click", () => onTree(entry));
    frag.append(row);
    if (entry.is_dir && state.openDirs.has(entry.path)) {
      frag.append(renderDir(entry.path, depth + 1));
    }
  }
  if (rel === "" && entries.length === 0) {
    frag.append(h("p", { class: "empty" }, ["This folder is empty."]));
  }
  return frag;
}

function renderTabs() {
  const host = document.getElementById("tabs");
  host.replaceChildren(
    ...state.tabs.map((tab) => {
      const button = h(
        "button",
        {
          class: `tab${tab.id === state.activeTab ? " on" : ""}`,
          type: "button",
          title: tab.path,
        },
        [h("span", { class: "tab-name" }, [fileName(tab.path)])],
      );
      if (tab.kind === "diff") {
        button.append(h("span", { class: "badge" }, [tab.diffKind === "added" ? "A" : "M"]));
      } else if (tab.dirty) {
        button.append(h("span", { class: "badge" }, ["●"]));
      }
      const close = h("span", { class: "close", title: "Close" }, ["×"]);
      close.addEventListener("click", (event) => {
        event.stopPropagation();
        closeTab(tab.id);
      });
      button.append(close);
      button.addEventListener("click", () => {
        state.activeTab = tab.id;
        renderTabs();
        renderEditor();
      });
      return button;
    }),
  );
}

function updateToolbar(tab) {
  const path = document.getElementById("editor-path");
  const keep = document.getElementById("keep");
  const undo = document.getElementById("undo");
  keep.hidden = tab?.kind !== "diff";
  undo.hidden = tab?.kind !== "diff";
  if (!tab) {
    path.hidden = true;
    path.title = "";
    path.replaceChildren();
    return;
  }
  path.hidden = false;
  path.title = tab.path || "";
  const parts = String(tab.path || "").split("/").filter(Boolean);
  const kids = [];
  parts.forEach((part, index) => {
    if (index) kids.push(h("span", { class: "sep" }, ["›"]));
    kids.push(h("span", { class: index === parts.length - 1 ? "here" : "crumb" }, [part]));
  });
  if (!parts.length) kids.push(h("span", { class: "here" }, [tab.path || ""]));
  if (tab.kind === "diff") {
    kids.push(h("span", { class: "sep" }, ["·"]));
    kids.push(h("span", { class: "kind" }, [tab.diffKind === "added" ? "added" : "changed"]));
    if (tab.truncated) {
      kids.push(h("span", { class: "sep" }, ["·"]));
      kids.push(h("span", { class: "kind" }, ["truncated"]));
    }
  } else if (tab.dirty) {
    kids.push(h("span", { class: "sep" }, ["·"]));
    kids.push(h("span", { class: "kind" }, ["edited"]));
  }
  path.replaceChildren(...kids);
}

function readOnlyExt(path) {
  const extensions = [
    basicSetup,
    oneDark,
    quietTheme,
    EditorState.readOnly.of(true),
    EditorView.editable.of(false),
  ];
  const lang = languageOf(path);
  if (lang) extensions.push(lang);
  return extensions;
}

function stashEditor() {
  const tab = state.tabs.find((item) => item.id === state.mountedId);
  if (!tab || tab.kind !== "file" || !tab.editable || !editorView?.state) return;
  tab.text = editorView.state.doc.toString();
  tab.dirty = tab.text !== tab.saved;
}

function destroyEditor() {
  if (editorView?.destroy) editorView.destroy();
  editorView = null;
  document.getElementById("editor-host").replaceChildren();
}

function renderEditor() {
  const tab = activeTab();
  const key = tab ? `${tab.id}:${tab.rev || 0}:${tab.kind}` : "empty";
  if (key === state.mountedKey) {
    updateToolbar(tab);
    return;
  }
  stashEditor();
  destroyEditor();
  state.mountedKey = key;
  state.mountedId = tab?.id || null;
  updateToolbar(tab);
  const host = document.getElementById("editor-host");
  if (!tab) {
    host.append(h("div", { class: "empty-editor" }, ["Open a file, or send a goal to review the diff."]));
    return;
  }
  if (tab.binary) {
    host.append(
      h("div", { class: "empty-editor" }, [
        tab.kind === "diff"
          ? "Binary file. Keep writes the snapshot copy. Undo leaves the folder unchanged."
          : "Binary file.",
      ]),
    );
    return;
  }
  if (tab.kind === "diff") {
    editorView = new MergeView({
      a: { doc: tab.before || "", extensions: readOnlyExt(tab.path) },
      b: { doc: tab.after || "", extensions: readOnlyExt(tab.path) },
      parent: host,
    });
    return;
  }
  const extensions = [
    basicSetup,
    oneDark,
    quietTheme,
    keymap.of([
      {
        key: "Mod-s",
        preventDefault: true,
        run() {
          saveActive();
          return true;
        },
      },
    ]),
  ];
  const lang = languageOf(tab.path);
  if (lang) extensions.push(lang);
  if (!tab.editable) {
    extensions.push(EditorState.readOnly.of(true), EditorView.editable.of(false));
  }
  editorView = new EditorView({
    state: EditorState.create({ doc: tab.text || "", extensions }),
    parent: host,
  });
}

function blocksFromState() {
  const blocks = [];
  const tools = new Map();
  const subs = new Map();
  const users = [...state.userMessages].sort((a, b) => a.after_seq - b.after_seq);
  let userIndex = 0;
  const flushUsers = (beforeSeq) => {
    while (userIndex < users.length && users[userIndex].after_seq < beforeSeq) {
      blocks.push({ kind: "user", text: users[userIndex].text });
      userIndex += 1;
    }
  };
  for (const item of state.events) {
    flushUsers(item.seq);
    const event = item.event || {};
    const type = eventType(event);
    if (type === "toolstarted") {
      const block = {
        kind: "tool",
        id: String(event.id || item.seq || ""),
        name: event.name || "tool",
        input: event.input_preview || "",
        output: "",
        error: false,
        duration: null,
      };
      tools.set(event.id || "", blocks.length);
      blocks.push(block);
    } else if (type === "toolfinished") {
      const idx = tools.get(event.id || "");
      const target =
        idx == null
          ? {
              kind: "tool",
              id: String(event.id || item.seq || ""),
              name: event.id || "tool",
              input: "",
              output: "",
              error: false,
              duration: null,
            }
          : blocks[idx];
      target.output = event.output_preview || "";
      target.error = Boolean(event.is_error);
      target.duration = event.duration_ms;
      if (idx == null) blocks.push(target);
    } else if (type === "subagentstarted") {
      const task = String(event.task || "").trim();
      const block = {
        kind: "sub",
        id: String(event.subagent_id || item.seq || ""),
        name: task || event.agent_type || "subagent",
        status: "running",
        wave: event.wave == null ? null : Number(event.wave),
      };
      subs.set(event.subagent_id || "", blocks.length);
      blocks.push(block);
    } else if (type === "subagentfinished") {
      const idx = subs.get(event.subagent_id || "");
      if (idx == null) {
        blocks.push({
          kind: "sub",
          id: String(event.subagent_id || item.seq || ""),
          name: "subagent",
          status: event.status || "",
          wave: event.wave == null ? null : Number(event.wave),
        });
      } else {
        blocks[idx].status = event.status || "";
        if (event.wave != null) blocks[idx].wave = Number(event.wave);
      }
    } else if (type === "assistantmessage") {
      const turn = event.turn == null ? item.seq : event.turn;
      let part = 0;
      for (const piece of partsFromAssistant(event)) {
        if (piece.kind === "thinking") {
          blocks.push({ kind: "thinking", id: `${turn}:${part}`, text: piece.text });
        } else {
          blocks.push(piece);
        }
        part += 1;
      }
    } else if (type === "turnstarted") {
      blocks.push({ kind: "meta", text: `Turn ${event.turn}` });
    } else if (type === "compacted") {
      blocks.push({
        kind: "meta",
        text: `Compacted ${event.before_tokens} → ${event.after_tokens} tokens`,
      });
    } else if (type === "usage") {
      const usage = event.usage || {};
      const input = (usage.input_tokens || 0) + (usage.cached_input_tokens || 0);
      blocks.push({
        kind: "meta",
        text: `Turn ${event.turn} · ${input} in / ${usage.output_tokens || 0} out · ${money(event.cost_usd)}`,
      });
    } else if (type === "approvalrequested") {
      blocks.push({
        kind: "meta",
        text: `Approval requested · ${event.action || "action"} · ${event.risk || ""}`.trim(),
      });
    } else if (type === "finished") {
      blocks.push({ kind: "meta", text: `Finished · ${prettyStatus(event.status)}` });
    } else if (type) {
      blocks.push({ kind: "meta", text: type });
    }
  }
  flushUsers(Number.POSITIVE_INFINITY);
  if (state.status?.id === state.activeSession && state.status.final_answer) {
    const answer = state.status.final_answer;
    const covered = blocks.some(
      (block) => block.kind === "assistant" && answer.startsWith(block.text) && block.text.length > 40,
    );
    if (!covered) blocks.push({ kind: "assistant", text: answer });
  }
  if (state.status?.id === state.activeSession && state.status.error) {
    blocks.push({ kind: "error", text: state.status.error });
  }
  if (state.note) blocks.push({ kind: "meta", text: state.note });
  return groupParallel(blocks);
}

function groupParallel(blocks) {
  const out = [];
  let index = 0;
  while (index < blocks.length) {
    const block = blocks[index];
    if (block.kind !== "sub" || block.wave == null || Number.isNaN(block.wave)) {
      out.push(block);
      index += 1;
      continue;
    }
    const wave = block.wave;
    const tasks = [block];
    let next = index + 1;
    while (next < blocks.length && blocks[next].kind === "sub" && blocks[next].wave === wave) {
      tasks.push(blocks[next]);
      next += 1;
    }
    if (tasks.length > 1) out.push({ kind: "wave", wave, tasks });
    else out.push(block);
    index = next;
  }
  return out;
}

function disclosure(key, glyph, name, preview, meta, lines, error) {
  const open = state.expanded.has(key);
  const row = h(
    "button",
    {
      class: "tool-row",
      type: "button",
      "data-key": key,
      "aria-expanded": open ? "true" : "false",
    },
    [
      icon(glyph),
      h("span", { class: "tool-name" }, [name || "tool"]),
      h("span", { class: "tool-preview" }, [preview || ""]),
      meta ? h("span", { class: "tool-meta" }, [meta]) : null,
      h("span", { class: open ? "chev open" : "chev", "aria-hidden": "true" }, ["›"]),
    ],
  );
  row.addEventListener("click", () => {
    if (state.expanded.has(key)) state.expanded.delete(key);
    else state.expanded.add(key);
    renderTranscript({ stick: false });
    document.querySelector(`[data-key="${CSS.escape(key)}"]`)?.focus();
  });
  const card = h("div", { class: `tool${error ? " error" : ""}` }, [row]);
  if (open) {
    const body = h("div", { class: "tool-body" });
    for (const line of lines) {
      if (line) body.append(h("pre", {}, [line]));
    }
    if (!body.childNodes.length) body.append(h("pre", {}, [error ? "Failed" : "Running"]));
    card.append(body);
  }
  return card;
}

function renderBlock(block) {
  if (block.kind === "user") return h("div", { class: "msg user" }, [block.text]);
  if (block.kind === "assistant") return h("div", { class: "msg assistant" }, [block.text]);
  if (block.kind === "thinking") {
    const card = disclosure(
      `think:${block.id}`,
      THINK_ICON,
      "Thinking",
      oneLine(block.text),
      "",
      [block.text],
      false,
    );
    card.classList.add("thinking");
    return card;
  }
  if (block.kind === "error") return h("div", { class: "error-line" }, [block.text]);
  if (block.kind === "meta") return h("div", { class: "meta" }, [block.text]);
  if (block.kind === "tool") {
    const preview =
      oneLine(block.input) ||
      oneLine(block.output) ||
      (block.error ? "Failed" : block.duration == null ? "Running" : "Done");
    const meta = block.duration == null ? "" : `${block.duration}ms`;
    return disclosure(
      `tool:${block.id}`,
      TOOL_ICON,
      block.name,
      preview,
      meta,
      [block.input, block.output],
      block.error,
    );
  }
  if (block.kind === "wave") {
    const card = h("div", { class: "wave" }, [h("div", { class: "wave-label" }, ["Parallel"])]);
    const tasks = h("div", { class: "wave-tasks" });
    for (const task of block.tasks) tasks.append(renderBlock(task));
    card.append(tasks);
    return card;
  }
  if (block.kind === "sub") {
    return disclosure(
      `sub:${block.id}`,
      SUB_ICON,
      block.name,
      oneLine(String(block.status || "")) || "running",
      "",
      [block.id],
      false,
    );
  }
  return h("div", { class: "meta" }, [""]);
}

function syncApproval() {
  const card = document.getElementById("approval");
  const host = document.getElementById("transcript");
  const approval = currentApproval();
  if (!approval) {
    card.hidden = true;
    return;
  }
  const action = document.getElementById("approval-action");
  const risk = document.getElementById("approval-risk");
  const details = document.getElementById("approval-details");
  if (action.textContent !== approval.action) action.textContent = approval.action;
  const riskText = approval.risk || "";
  if (risk.textContent !== riskText) risk.textContent = riskText;
  const next = approval.details || "";
  if (details.textContent !== next) details.textContent = next;
  details.hidden = !next;
  card.hidden = false;
  if (card.parentElement !== host) host.append(card);
}

function renderTranscript(opts = {}) {
  const host = document.getElementById("transcript");
  const card = document.getElementById("approval");
  const stick =
    opts.stick != null
      ? opts.stick
      : state.prefs.autoScroll !== false &&
        host.scrollHeight - host.scrollTop - host.clientHeight < 48;
  const top = host.scrollTop;
  const blocks = blocksFromState().filter((block) => !(block.kind === "assistant" && !block.text));
  for (const child of [...host.childNodes]) {
    if (child !== card) child.remove();
  }
  const nodes = blocks.length
    ? blocks.map(renderBlock)
    : [h("p", { class: "empty" }, ["No messages yet."])];
  const anchor = card.parentElement === host ? card : null;
  for (const node of nodes) {
    if (anchor) host.insertBefore(node, anchor);
    else host.append(node);
  }
  syncApproval();
  host.scrollTop = stick ? host.scrollHeight : top;
}

function currentApproval() {
  if (!state.activeSession) return null;
  if (state.status?.status === "awaiting_approval" || state.status?.pending_approval) {
    const pending = state.status?.pending_approval;
    const fromEvent = [...state.events]
      .reverse()
      .find((item) => eventType(item.event) === "approvalrequested")?.event;
    return {
      action: pending?.action || fromEvent?.action || "approval",
      risk: pending?.risk || fromEvent?.risk || "",
      details: pending?.details || "",
    };
  }
  const last = state.events[state.events.length - 1];
  if (last && eventType(last.event) === "approvalrequested") {
    return {
      action: last.event.action || "approval",
      risk: last.event.risk || "",
      details: "",
    };
  }
  return null;
}

function renderDock() {
  syncApproval();
  const status = state.status;
  const busy = status && ["pending", "running", "awaiting_approval"].includes(status.status);
  document.getElementById("cancel").disabled = !busy || !state.activeSession;
  const title =
    status?.title ||
    state.sessions.find((session) => session.id === state.activeSession)?.title ||
    "Agent";
  document.getElementById("agent-title").textContent = state.activeSession ? title : "Agent";
  document.getElementById("send").disabled = state.sending;
}

function renderStatus() {
  const status = state.status;
  const el = document.getElementById("st-status");
  const name = status ? normalizeStatus(status.status) : "";
  const cloud = document.getElementById("st-cloud");
  const onCloud = state.prefs.cloud !== false;
  cloud.hidden = !onCloud;
  cloud.textContent = onCloud ? "Cloud" : "";
  el.textContent = status ? prettyStatus(status.status) : "No session";
  el.className = name;
  document.getElementById("st-turn").textContent = status ? `Turn ${status.turn ?? 0}` : "Turn —";
  document.getElementById("st-cost").textContent = status ? money(status.cost_usd) : "Cost —";
  const budgetEl = document.getElementById("st-budget");
  const budgetText =
    budgetSummary(status?.budget) || budgetSummary(state.budgets[state.activeSession]);
  budgetEl.hidden = !budgetText;
  budgetEl.textContent = budgetText;
  budgetEl.title = budgetText ? "Task budget" : "";
  renderDock();
}

function render() {
  renderChrome();
  renderSessions();
  renderTree();
  renderTabs();
  renderEditor();
  renderTranscript();
  renderStatus();
}

async function loadDir(rel) {
  state.dirs[rel] = await invoke("list_dir", { path: rel });
}

async function loadBranch() {
  const el = document.getElementById("st-branch");
  if (!state.folder || !inDesktop()) {
    el.hidden = true;
    el.textContent = "";
    el.title = "";
    return;
  }
  try {
    const file = await invoke("read_file", { path: ".git/HEAD" });
    const text = String(file.text || "").trim();
    const ref = text.match(/^ref:\s+refs\/heads\/(.+)$/);
    let name = "";
    if (ref) name = ref[1];
    else if (/^[0-9a-fA-F]{7,64}$/.test(text)) name = text.slice(0, 7);
    el.hidden = !name;
    el.textContent = name;
    el.title = name;
  } catch {
    el.hidden = true;
    el.textContent = "";
    el.title = "";
  }
}

async function refreshOpenDirs() {
  if (!state.folder) return;
  await loadDir("");
  for (const dir of [...state.openDirs]) {
    try {
      await loadDir(dir);
    } catch {
      state.openDirs.delete(dir);
    }
  }
  renderTree();
}

async function onTree(entry) {
  if (entry.is_dir) {
    if (state.openDirs.has(entry.path)) {
      state.openDirs.delete(entry.path);
      renderTree();
      return;
    }
    state.openDirs.add(entry.path);
    try {
      if (!state.dirs[entry.path]) await loadDir(entry.path);
    } catch (err) {
      toast(err);
      state.openDirs.delete(entry.path);
    }
    renderTree();
    return;
  }
  state.activePath = entry.path;
  try {
    await openFile(entry.path);
  } catch (err) {
    toast(err);
  }
  renderTree();
}

async function openFile(path) {
  const file = await invoke("read_file", { path });
  const id = `file:${path}`;
  let tab = state.tabs.find((item) => item.id === id);
  if (!tab) {
    tab = {
      id,
      kind: "file",
      path,
      text: file.text || "",
      saved: file.text || "",
      binary: file.binary,
      editable: file.editable,
      dirty: false,
      rev: 0,
    };
    state.tabs.push(tab);
  }
  state.activeTab = id;
  state.activePath = path;
  renderTabs();
  renderEditor();
}

function closeTab(id, options = {}) {
  const index = state.tabs.findIndex((tab) => tab.id === id);
  if (index < 0) return;
  state.tabs.splice(index, 1);
  if (state.activeTab === id) {
    state.activeTab = state.tabs[Math.max(0, index - 1)]?.id || null;
    state.mountedKey = "";
  }
  if (options.render !== false) {
    renderTabs();
    renderEditor();
  }
}

async function saveActive() {
  const tab = activeTab();
  if (!tab || tab.kind !== "file" || !tab.editable || !editorView?.state) return;
  const text = editorView.state.doc.toString();
  try {
    await invoke("write_file", { path: tab.path, text });
    tab.text = text;
    tab.saved = text;
    tab.dirty = false;
    updateToolbar(tab);
    renderTabs();
    toast("Saved");
  } catch (err) {
    toast(err);
  }
}

async function keepActive() {
  const tab = activeTab();
  if (!tab || tab.kind !== "diff") return;
  try {
    await invoke("keep_file", { path: tab.path });
    closeTab(tab.id, { render: false });
    await openFile(tab.path);
    await refreshOpenDirs();
  } catch (err) {
    toast(err);
  }
}

function undoActive() {
  const tab = activeTab();
  if (!tab || tab.kind !== "diff") return;
  closeTab(tab.id);
}

function openDiffs(files) {
  state.tabs = state.tabs.filter((tab) => tab.kind !== "diff");
  for (const file of files) {
    state.tabs.push({
      id: `diff:${file.path}`,
      kind: "diff",
      path: file.path,
      diffKind: file.kind,
      binary: file.binary,
      truncated: file.truncated,
      before: file.before || "",
      after: file.after || "",
      rev: Date.now(),
    });
  }
  state.activeTab = files.length ? `diff:${files[0].path}` : state.activeTab;
  state.mountedKey = "";
  state.note = files.length ? "" : "No file changes to review.";
  renderTabs();
  renderEditor();
  renderTranscript();
}

async function chooseFolder() {
  if (!inDesktop()) {
    toast("Open Loop from the desktop app to choose a folder.");
    return;
  }
  const picked = await open({ directory: true, multiple: false, title: "Open folder" });
  if (!picked || Array.isArray(picked)) return;
  await invoke("stop_watch");
  state.folder = await invoke("set_folder", { path: picked });
  state.side = "files";
  state.expanded.clear();
  state.activeSession = null;
  state.events = [];
  state.userMessages = [];
  state.status = null;
  state.tabs = [];
  state.activeTab = null;
  state.mountedKey = "";
  state.dirs = {};
  state.openDirs = new Set();
  state.note = "";
  await loadDir("");
  await loadBranch();
  await refreshSessions();
  render();
}

async function selectSession(id) {
  state.activeSession = id;
  state.expanded.clear();
  state.events = [];
  state.userMessages = [];
  state.note = "";
  const known = state.sessions.find((session) => session.id === id);
  state.status = known
    ? {
        id,
        title: known.title,
        status: known.status,
        mode: known.mode || "direct",
        turn: known.turn || 0,
        cost_usd: known.cost_usd || 0,
        budget: known.budget,
      }
    : null;
  render();
  if (!inDesktop()) return;
  await invoke("watch_session", { sessionId: id });
}

async function newSession() {
  if (inDesktop()) await invoke("stop_watch");
  state.expanded.clear();
  state.activeSession = null;
  state.events = [];
  state.userMessages = [];
  state.status = null;
  state.note = "";
  render();
}

async function refreshSessions() {
  if (!inDesktop()) return;
  try {
    state.sessions = await invoke("list_sessions");
    renderSessions();
  } catch (err) {
    toast(err);
  }
}

async function loadCatalog() {
  if (!inDesktop()) return;
  const [models, agents] = await Promise.allSettled([
    invoke("list_models"),
    invoke("list_agents"),
  ]);
  if (models.status === "fulfilled") {
    state.catalog = Array.isArray(models.value) ? models.value.filter((model) => model?.id) : [];
    state.catalogLoaded = true;
    state.models = pickerModels(state.catalog, state.prefs, true);
  }
  if (agents.status === "fulfilled" && agents.value.length) {
    state.agents = agents.value;
  }
  fillSelects();
  renderSettingsIfOpen();
}

function maxSeq() {
  return state.events.reduce((max, item) => Math.max(max, item.seq || 0), 0);
}

function fitGoal() {
  const goal = document.getElementById("goal");
  goal.style.height = "auto";
  goal.style.height = `${Math.min(Math.max(goal.scrollHeight, 48), 180)}px`;
}

async function sendGoal() {
  const text = document.getElementById("goal").value.trim();
  if (!text || state.sending) return;
  if (!inDesktop()) {
    toast("Open Loop from the desktop app to send a goal.");
    return;
  }
  if (state.prefs.cloud === false) {
    toast("Turn on Cloud. The goal runs in a sandbox on the cluster until it finishes.");
    return;
  }
  const mode =
    state.mode === "orchestrated" || state.mode === "parallel" ? state.mode : "direct";
  const afterSeq = maxSeq();
  const budget = budgetBody(state.prefs.budget);
  state.sending = true;
  state.userMessages.push({ text, after_seq: afterSeq, pending: true });
  renderTranscript();
  renderDock();
  try {
    const session = await invoke("send", {
      text,
      agent: document.getElementById("agent").value || "main",
      mode,
      modelAlias: document.getElementById("model").value || null,
      sessionId: state.activeSession,
      afterSeq,
      budget,
    });
    document.getElementById("goal").value = "";
    state.activeSession = session.id;
    if (budget) state.budgets[session.id] = budget;
    else delete state.budgets[session.id];
    state.status = session;
    state.note = "";
    await refreshSessions();
    await invoke("watch_session", { sessionId: session.id });
  } catch (err) {
    state.userMessages = state.userMessages.filter((item) => !item.pending);
    toast(err);
    renderTranscript();
  } finally {
    state.sending = false;
    fitGoal();
    renderDock();
    renderStatus();
  }
}

async function decide(allow) {
  if (!state.activeSession) return;
  try {
    await invoke("approve", {
      sessionId: state.activeSession,
      allow,
      reason: document.getElementById("reason").value,
      remember: document.getElementById("remember").checked,
    });
    document.getElementById("reason").value = "";
    document.getElementById("remember").checked = false;
    if (state.status?.status === "awaiting_approval") state.status.status = "running";
    renderDock();
    renderStatus();
    renderSessions();
  } catch (err) {
    toast(err);
  }
}

async function cancelRun() {
  if (!state.activeSession) return;
  try {
    await invoke("cancel_session", { sessionId: state.activeSession });
  } catch (err) {
    toast(err);
  }
}

function setCloud(on) {
  const next = on !== false;
  const button = document.getElementById("run-cloud");
  if (button) {
    button.classList.toggle("on", next);
    button.setAttribute("aria-pressed", next ? "true" : "false");
  }
  if (state.prefs.cloud !== next) {
    writePrefs({ ...state.prefs, cloud: next });
    renderSettingsIfOpen();
  }
  renderStatus();
}

function setMode(mode) {
  const next = mode === "orchestrated" || mode === "parallel" ? mode : "direct";
  state.mode = next;
  document.getElementById("mode-agent").classList.toggle("on", next === "direct");
  document.getElementById("mode-plan").classList.toggle("on", next === "orchestrated");
  document.getElementById("mode-multi").classList.toggle("on", next === "parallel");
  if (state.prefs.defaultMode !== next) {
    writePrefs({ ...state.prefs, defaultMode: next });
    renderSettingsIfOpen();
  }
}

function selectAgent(name) {
  const select = document.getElementById("agent");
  const names = [...select.options].map((option) => option.value);
  const next = names.includes(name) ? name : names[0] || "main";
  select.value = next;
  if (state.prefs.defaultAgent !== next) writePrefs({ ...state.prefs, defaultAgent: next });
  renderSettingsIfOpen();
}

function toggleEnabledModel(id, on) {
  const next = toggleModel(state.prefs, id, on);
  const kept = !on && state.prefs.enabledModels.includes(id) && next.enabledModels.includes(id);
  writePrefs(next);
  state.models = pickerModels(state.catalog, state.prefs, state.catalogLoaded);
  fillSelects();
  if (kept) toast("Keep at least one model in the picker.");
  renderSettings(next.enabledModels.includes(id) ? `model:${id}` : "");
}

function renderSettings(focus = "") {
  const root = document.getElementById("settings");
  if (!root || root.hidden) return;
  renderSettingsPanel({
    prefs: state.prefs,
    catalog: state.catalog,
    catalogLoaded: state.catalogLoaded,
    tokenPresent: state.tokenPresent,
    agents: state.agents,
    section: state.settingsSection,
    query: state.settingsQuery,
    health: state.healthNote,
    focus,
    onSection: (id) => {
      state.settingsSection = id;
      state.settingsQuery = "";
      const input = document.getElementById("settings-search");
      input.value = "";
      renderSettings();
    },
    onMode: (mode) => setMode(mode),
    onAgent: (name) => selectAgent(name),
    onScroll: (value) => {
      writePrefs({ ...state.prefs, autoScroll: value });
      renderSettings("scroll");
    },
    onCloud: (value) => {
      setCloud(value);
      renderSettings("cloud");
    },
    onToggleModel: (id, on) => toggleEnabledModel(id, on),
    onToken: () => openTokenDialog(),
    onHealth: () => {
      refreshHealth().catch((err) => toast(err));
    },
  });
}

function renderSettingsIfOpen() {
  renderSettings();
}

function openSettings() {
  document.getElementById("settings").hidden = false;
  const button = document.getElementById("nav-settings");
  button.classList.add("on");
  button.setAttribute("aria-expanded", "true");
  renderSettings();
  document.getElementById("settings-search").focus();
}

function closeSettings() {
  document.getElementById("settings").hidden = true;
  const button = document.getElementById("nav-settings");
  button.classList.remove("on");
  button.setAttribute("aria-expanded", "false");
}

function openTokenDialog() {
  document.getElementById("modal").hidden = false;
  document.getElementById("token-input").focus();
  refreshHealth();
}

function closeTokenDialog() {
  document.getElementById("modal").hidden = true;
}

function paintHealth() {
  const note = state.healthNote;
  const el = document.getElementById("health");
  if (!el) return;
  el.className = !note || note.ok == null ? "health" : note.ok ? "health ok" : "health bad";
  el.textContent = note?.text || "";
}

async function refreshHealth() {
  if (!inDesktop()) {
    state.healthNote = { ok: false, text: "Open Loop from the desktop app to reach the API." };
    paintHealth();
    renderSettingsIfOpen();
    return;
  }
  state.healthNote = { ok: null, text: "Checking the API…" };
  paintHealth();
  renderSettingsIfOpen();
  try {
    await invoke("health");
    state.healthNote = { ok: true, text: "API reachable" };
  } catch (err) {
    state.healthNote = { ok: false, text: String(err) };
  }
  paintHealth();
  renderSettingsIfOpen();
}

async function saveToken(event) {
  event.preventDefault();
  const token = document.getElementById("token-input").value;
  if (!inDesktop()) return;
  try {
    await invoke("save_token", { token });
    document.getElementById("token-input").value = "";
    state.tokenPresent = true;
    closeTokenDialog();
    await loadCatalog();
    await refreshSessions();
    toast("Token saved to the keychain");
  } catch (err) {
    toast(err);
  }
}

async function clearToken() {
  if (!inDesktop()) return;
  try {
    await invoke("clear_token");
    state.tokenPresent = false;
    state.catalog = [];
    state.catalogLoaded = false;
    state.models = pickerModels([], state.prefs, false);
    fillSelects();
    renderSettingsIfOpen();
    toast("Token removed");
  } catch (err) {
    toast(err);
  }
}

function applyEvent(payload) {
  if (payload.session_id !== state.activeSession) return;
  if (state.events.some((item) => item.seq === payload.seq)) return;
  state.events.push(payload);
  const event = payload.event || {};
  const type = eventType(event);
  if (!state.status) state.status = { id: payload.session_id, status: "running", turn: 0, cost_usd: 0 };
  if (type === "turnstarted") {
    state.status.turn = event.turn ?? state.status.turn;
    if (state.status.status === "pending" || state.status.status === "idle") {
      state.status.status = "running";
    }
  } else if (type === "usage") {
    state.status.turn = event.turn ?? state.status.turn;
    if (event.cost_usd != null) state.status.cost_usd = event.cost_usd;
  } else if (type === "finished") {
    state.status.status = normalizeStatus(event.status);
  }
  renderTranscript();
  renderStatus();
  renderSessions();
}

function bindEvents() {
  listen("watch-reset", (event) => {
    const payload = event.payload || {};
    if (payload.session_id !== state.activeSession) return;
    state.events = [];
    state.expanded.clear();
    state.userMessages = payload.messages || [];
    state.note = "";
    renderTranscript();
  });
  listen("agent-event", (event) => applyEvent(event.payload || {}));
  listen("session-status", (event) => {
    const status = event.payload || {};
    if (status.id !== state.activeSession) return;
    state.status = { ...state.status, ...status, status: normalizeStatus(status.status) };
    renderStatus();
    renderSessions();
    renderTranscript();
  });
  listen("review", (event) => {
    const payload = event.payload || {};
    if (payload.session_id !== state.activeSession) return;
    openDiffs(payload.files || []);
  });
  listen("agent-error", (event) => {
    const payload = event.payload || {};
    if (payload.session_id && payload.session_id !== state.activeSession) return;
    toast(payload.message || "request failed");
  });
  listen("sessions-changed", () => {
    refreshSessions();
  });
}

function bind() {
  document.getElementById("nav-files").addEventListener("click", () => setSide("files"));
  document.getElementById("nav-agent").addEventListener("click", () => setSide("agent"));
  document.getElementById("open-folder").addEventListener("click", () => {
    chooseFolder().catch((err) => toast(err));
  });
  document.getElementById("new-session").addEventListener("click", () => {
    newSession().catch((err) => toast(err));
  });
  document.getElementById("token-btn").addEventListener("click", openTokenDialog);
  document.getElementById("nav-settings").addEventListener("click", () => {
    if (document.getElementById("settings").hidden) openSettings();
    else closeSettings();
  });
  document.getElementById("settings-close").addEventListener("click", closeSettings);
  document.getElementById("settings").addEventListener("click", (event) => {
    if (event.target.id === "settings") closeSettings();
  });
  document.getElementById("settings-search").addEventListener("input", (event) => {
    state.settingsQuery = event.target.value;
    renderSettings();
  });
  document.getElementById("model").addEventListener("change", () => {
    const value = document.getElementById("model").value;
    if (!value || value === state.prefs.defaultModel) return;
    writePrefs({ ...state.prefs, defaultModel: value });
  });
  document.getElementById("agent").addEventListener("change", () => {
    selectAgent(document.getElementById("agent").value);
  });
  document.getElementById("close-token").addEventListener("click", closeTokenDialog);
  document.getElementById("token-form").addEventListener("submit", (event) => {
    saveToken(event).catch((err) => toast(err));
  });
  document.getElementById("clear-token").addEventListener("click", () => {
    clearToken().catch((err) => toast(err));
  });
  document.getElementById("composer").addEventListener("submit", (event) => {
    event.preventDefault();
    sendGoal();
  });
  document.getElementById("goal").addEventListener("keydown", (event) => {
    if (event.key === "Enter" && !event.shiftKey && !event.isComposing) {
      event.preventDefault();
      sendGoal();
    }
  });
  document.getElementById("goal").addEventListener("input", fitGoal);
  document.getElementById("mode-agent").addEventListener("click", () => setMode("direct"));
  document.getElementById("mode-plan").addEventListener("click", () => setMode("orchestrated"));
  document.getElementById("mode-multi").addEventListener("click", () => setMode("parallel"));
  document.getElementById("budget-toggle").addEventListener("click", () => {
    const row = document.getElementById("budget-row");
    row.hidden = !row.hidden;
    renderBudget();
  });
  for (const [, el] of budgetFields()) el.addEventListener("input", readBudgetInputs);
  document.getElementById("run-cloud").addEventListener("click", () => {
    setCloud(state.prefs.cloud === false);
  });
  document.getElementById("allow").addEventListener("click", () => decide(true));
  document.getElementById("deny").addEventListener("click", () => decide(false));
  document.getElementById("cancel").addEventListener("click", () => cancelRun());
  document.getElementById("keep").addEventListener("click", () => keepActive());
  document.getElementById("undo").addEventListener("click", () => undoActive());
  document.getElementById("modal").addEventListener("click", (event) => {
    if (event.target.id === "modal") closeTokenDialog();
  });
  window.addEventListener("keydown", (event) => {
    if ((event.metaKey || event.ctrlKey) && event.key === ",") {
      event.preventDefault();
      if (document.getElementById("settings").hidden) openSettings();
      else closeSettings();
      return;
    }
    if (event.key === "Escape") {
      if (!document.getElementById("modal").hidden) closeTokenDialog();
      else closeSettings();
    }
    if ((event.metaKey || event.ctrlKey) && event.key.toLowerCase() === "s") {
      event.preventDefault();
      saveActive();
    }
  });
  fitGoal();
}

async function boot() {
  bind();
  setMode(state.prefs.defaultMode);
  setCloud(state.prefs.cloud !== false);
  renderBudget(true);
  fillSelects();
  render();
  if (!inDesktop()) {
    toast("Run Loop from the desktop app to open a folder and talk to the API.");
    return;
  }
  bindEvents();
  try {
    const token = await invoke("token_status");
    state.tokenPresent = Boolean(token.present);
    state.folder = await invoke("current_folder");
    if (state.folder) await loadDir("");
    await loadBranch();
    await refreshSessions();
    if (token.present) await loadCatalog();
    else openTokenDialog();
    render();
  } catch (err) {
    toast(err);
  }
}

boot();
