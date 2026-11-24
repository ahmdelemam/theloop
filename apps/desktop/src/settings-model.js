import { defaultBudget, readBudget } from "./budget-model.js";

export const ROLE_MODELS = ["main", "fast"];

export const STORAGE_KEY = "loop.settings";

const MODES = ["direct", "orchestrated", "parallel"];

export const SECTIONS = [
  {
    id: "general",
    label: "General",
    items: [
      {
        id: "token",
        title: "Account",
        detail: "Bootstrap token for the workload API, stored in the keychain.",
        available: true,
        control: "token",
      },
      {
        id: "api",
        title: "API",
        detail: "Check that Loop can reach the workload API.",
        available: true,
        control: "health",
      },
      {
        id: "privacy",
        title: "Privacy mode",
        detail: "Training and retention stay with the workload API.",
        available: false,
      },
      {
        id: "keys",
        title: "Keyboard shortcuts",
        detail: "Save uses Cmd+S. Other shortcuts stay fixed.",
        available: false,
      },
      {
        id: "import",
        title: "Import from VS Code",
        detail: "Loop keeps its own settings.",
        available: false,
      },
    ],
  },
  {
    id: "agents",
    label: "Agents",
    items: [
      {
        id: "mode",
        title: "Default mode",
        detail: "Agent, Plan, or Multi for the next message.",
        available: true,
        control: "mode",
      },
      {
        id: "cloud",
        title: "Cloud",
        detail: "Run the goal in a sandbox on the cluster. The run keeps going until it finishes, even if this window is closed.",
        available: true,
        control: "cloud",
      },
      {
        id: "agent",
        title: "Default agent",
        detail: "Which agent receives a new message.",
        available: true,
        control: "agent",
      },
      {
        id: "scroll",
        title: "Auto-scroll",
        detail: "Keep the transcript pinned to the latest message.",
        available: true,
        control: "scroll",
      },
      {
        id: "autorun",
        title: "Auto-run",
        detail: "Tools that need approval wait for Allow.",
        available: false,
      },
      {
        id: "queue",
        title: "Queue messages",
        detail: "Send the next message after the current run finishes.",
        available: false,
      },
      {
        id: "max",
        title: "Max mode",
        detail: "Each model uses the context length from the catalog.",
        available: false,
      },
    ],
  },
  {
    id: "tab",
    label: "Tab",
    items: [
      {
        id: "tab",
        title: "Inline suggestions",
        detail: "The editor has no Tab completion.",
        available: false,
      },
      {
        id: "partial",
        title: "Partial accepts",
        detail: "Partial accept applies to inline suggestions.",
        available: false,
      },
    ],
  },
  {
    id: "models",
    label: "Models",
    items: [
      {
        id: "models",
        title: "Models",
        detail: "Enabled models are the only ones in the picker.",
        available: true,
        control: "models",
      },
      {
        id: "custom-model",
        title: "Add custom model",
        detail: "Models come from the workload catalog.",
        available: false,
      },
      {
        id: "provider-keys",
        title: "Provider API keys",
        detail: "The bootstrap token is the only credential. OpenAI, Anthropic, Google, and Azure keys are unused.",
        available: false,
      },
    ],
  },
  {
    id: "rules",
    label: "Rules",
    items: [
      {
        id: "user-rules",
        title: "User rules",
        detail: "Rules live with the workload configuration.",
        available: false,
      },
      {
        id: "project-rules",
        title: "Project rules",
        detail: "Project rules stay in the repository.",
        available: false,
      },
      {
        id: "memories",
        title: "Memories",
        detail: "Memory stays on the workload, outside this panel.",
        available: false,
      },
    ],
  },
  {
    id: "mcp",
    label: "MCP",
    items: [
      {
        id: "mcp",
        title: "MCP servers",
        detail: "MCP servers are configured on the workload.",
        available: false,
      },
    ],
  },
  {
    id: "indexing",
    label: "Indexing",
    items: [
      {
        id: "index",
        title: "Codebase index",
        detail: "Each run sends a snapshot of the open folder.",
        available: false,
      },
      {
        id: "docs",
        title: "Docs",
        detail: "External docs stay out of the snapshot.",
        available: false,
      },
      {
        id: "ignore",
        title: "Ignore files",
        detail: "Snapshots skip .git, target, node_modules, dist, and .DS_Store.",
        available: false,
      },
    ],
  },
  {
    id: "network",
    label: "Network",
    items: [
      {
        id: "http",
        title: "HTTP compatibility",
        detail: "Loop always uses the workload API endpoint.",
        available: false,
      },
      {
        id: "proxy",
        title: "Proxy",
        detail: "Traffic uses the system network, with no proxy override.",
        available: false,
      },
    ],
  },
  {
    id: "beta",
    label: "Beta",
    items: [
      {
        id: "beta",
        title: "Beta features",
        detail: "No beta features are available.",
        available: false,
      },
    ],
  },
];

export function defaultSettings() {
  return {
    enabledModels: [...ROLE_MODELS],
    defaultModel: "main",
    defaultMode: "direct",
    defaultAgent: "main",
    autoScroll: true,
    cloud: true,
    budget: defaultBudget(),
  };
}

function stringList(value) {
  if (!Array.isArray(value)) return null;
  const out = [];
  for (const item of value) {
    const id = String(item ?? "").trim();
    if (id && !out.includes(id)) out.push(id);
  }
  return out;
}

export function readSettings(raw) {
  const base = defaultSettings();
  if (raw == null || raw === "") return base;
  let data = raw;
  if (typeof raw === "string") {
    try {
      data = JSON.parse(raw);
    } catch {
      return base;
    }
  }
  if (!data || typeof data !== "object") return base;
  const listed = stringList(data.enabledModels);
  const enabledModels = listed && listed.length ? listed : base.enabledModels;
  return {
    enabledModels,
    defaultModel: String(data.defaultModel || base.defaultModel).trim() || base.defaultModel,
    defaultMode: MODES.includes(data.defaultMode) ? data.defaultMode : base.defaultMode,
    defaultAgent: String(data.defaultAgent || base.defaultAgent).trim() || base.defaultAgent,
    autoScroll: data.autoScroll !== false,
    cloud: data.cloud !== false,
    budget: readBudget(data.budget),
  };
}

export function formatContext(length) {
  const n = Number(length);
  if (!Number.isFinite(n) || n <= 0) return "";
  if (n >= 1_000_000) {
    const millions = n / 1_000_000;
    const label = Number.isInteger(millions) ? String(millions) : millions.toFixed(1);
    return `${label}M context`;
  }
  if (n >= 1000) return `${Math.round(n / 1000)}k context`;
  return `${n} context`;
}

export function modelLabel(id, catalog) {
  if (id === "main") return "Main";
  if (id === "fast") return "Fast";
  const found = (catalog || []).find((model) => model?.id === id);
  if (found?.name && found.name !== id) return found.name;
  return id;
}

export function modelRows(catalog, settings, catalogLoaded = true) {
  const prefs = readSettings(settings);
  const enabled = new Set(prefs.enabledModels);
  const rows = [];
  const seen = new Set();
  const push = (row) => {
    if (!row.id || seen.has(row.id)) return;
    seen.add(row.id);
    rows.push({ ...row, enabled: enabled.has(row.id) });
  };
  for (const id of ROLE_MODELS) {
    push({
      id,
      name: id === "main" ? "Main" : "Fast",
      detail: "Built-in role",
      missing: false,
    });
  }
  for (const model of catalog || []) {
    const id = String(model?.id || "").trim();
    if (!id || ROLE_MODELS.includes(id)) continue;
    const context = formatContext(model.context_length);
    const named = Boolean(model.name && model.name !== id);
    push({
      id,
      name: named ? model.name : id,
      detail: named ? [id, context].filter(Boolean).join(" · ") : context || "Catalog model",
      missing: false,
    });
  }
  for (const id of prefs.enabledModels) {
    push({
      id,
      name: id,
      detail: catalogLoaded ? "This model left the catalog" : "Waiting for the catalog",
      missing: Boolean(catalogLoaded),
    });
  }
  return rows;
}

export function pickerModels(catalog, settings, catalogLoaded = true) {
  const prefs = readSettings(settings);
  if (!catalogLoaded) {
    return prefs.enabledModels.length ? prefs.enabledModels : ["main"];
  }
  const known = new Set(ROLE_MODELS);
  for (const model of catalog || []) {
    const id = String(model?.id || "").trim();
    if (id) known.add(id);
  }
  const enabled = prefs.enabledModels.filter((id) => known.has(id));
  return enabled.length ? enabled : ["main"];
}

export function toggleModel(settings, id, on) {
  const prefs = readSettings(settings);
  const target = String(id || "").trim();
  const next = prefs.enabledModels.filter((item) => item !== target);
  if (on && target && !next.includes(target)) next.push(target);
  if (!next.length) next.push("main");
  const defaultModel = next.includes(prefs.defaultModel) ? prefs.defaultModel : next[0];
  return { ...prefs, enabledModels: next, defaultModel };
}

export function filterModelRows(rows, query) {
  const q = String(query || "").trim().toLowerCase();
  if (!q) return rows;
  return rows.filter((row) => `${row.name} ${row.id} ${row.detail}`.toLowerCase().includes(q));
}

export function rowsToShow(rows, query) {
  const q = String(query || "").trim().toLowerCase();
  if (!q) return rows;
  const modelsItem = SECTIONS.flatMap((section) => section.items).find((item) => item.control === "models");
  const itemText = `${modelsItem?.title || ""} ${modelsItem?.detail || ""}`.toLowerCase();
  if (itemText.includes(q)) return rows;
  const hits = filterModelRows(rows, q);
  return hits.length ? hits : rows;
}

export function searchSections(query, rows) {
  const q = String(query || "").trim().toLowerCase();
  if (!q) return SECTIONS;
  const modelHits = filterModelRows(rows || [], q);
  return SECTIONS.map((section) => {
    const sectionHit = section.label.toLowerCase().includes(q);
    const items = section.items.filter((item) => {
      if (sectionHit) return true;
      if (`${item.title} ${item.detail}`.toLowerCase().includes(q)) return true;
      return item.control === "models" && modelHits.length > 0;
    });
    return { ...section, items };
  }).filter((section) => section.items.length > 0);
}
