import { modelRows, rowsToShow, searchSections, SECTIONS } from "./settings-model.js";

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

function textButton(label, onClick) {
  const node = h("button", { type: "button", class: "text" }, [label]);
  node.addEventListener("click", onClick);
  return node;
}

function renderSwitch(on, label, focus, onClick) {
  const button = h(
    "button",
    {
      type: "button",
      class: on ? "switch on" : "switch",
      role: "switch",
      "aria-checked": on ? "true" : "false",
      "aria-label": label,
      "data-focus": focus,
    },
    [h("span", { class: "switch-knob" })],
  );
  button.addEventListener("click", onClick);
  return button;
}

function renderMode(ctx) {
  const modes = [
    ["direct", "Agent"],
    ["orchestrated", "Plan"],
    ["parallel", "Multi"],
  ];
  const group = h("div", { class: "mode", role: "group", "aria-label": "Default mode" });
  for (const [id, label] of modes) {
    const button = h(
      "button",
      { type: "button", class: ctx.prefs.defaultMode === id ? "on" : "" },
      [label],
    );
    button.addEventListener("click", () => ctx.onMode(id));
    group.append(button);
  }
  return group;
}

function renderAgent(ctx) {
  const select = h("select", { class: "field", "aria-label": "Default agent" });
  const agents = ctx.agents.length ? ctx.agents : [{ name: "main", description: "" }];
  for (const agent of agents) {
    const option = new Option(agent.name, agent.name);
    option.title = agent.description || "";
    select.append(option);
  }
  const names = agents.map((agent) => agent.name);
  select.value = names.includes(ctx.prefs.defaultAgent) ? ctx.prefs.defaultAgent : names[0];
  select.addEventListener("change", () => ctx.onAgent(select.value));
  return select;
}

function healthClass(health) {
  if (!health || health.ok == null) return "health";
  return health.ok ? "health ok" : "health bad";
}

function renderModels(ctx, rows) {
  const shown = rowsToShow(rows, ctx.query);
  const kids = [
    h("p", { class: "settings-note" }, ["Enabled models are the only ones in the picker."]),
  ];
  if (!ctx.catalogLoaded) {
    kids.push(
      h("p", { class: "settings-note" }, [
        ctx.tokenPresent
          ? "The catalog has not loaded."
          : "Save a token to load the catalog.",
      ]),
    );
  } else if (!ctx.catalog.length) {
    kids.push(h("p", { class: "settings-note" }, ["The catalog is empty."]));
  }
  if (!shown.length) {
    kids.push(h("p", { class: "empty" }, ["No models match."]));
  }
  for (const row of shown) {
    const copy = h("div", { class: "setting-copy" }, [
      h("div", { class: "model-name" }, [row.name]),
      row.detail ? h("div", { class: "model-detail" }, [row.detail]) : null,
    ]);
    kids.push(
      h(
        "div",
        {
          class: "model-row",
          "data-model-id": row.id,
          "data-enabled": row.enabled ? "true" : "false",
          "data-missing": row.missing ? "true" : "false",
        },
        [
          copy,
          renderSwitch(row.enabled, row.name, `model:${row.id}`, () => ctx.onToggleModel(row.id, !row.enabled)),
        ],
      ),
    );
  }
  return h("div", { class: "model-list", "data-setting": "models", "data-available": "true" }, kids);
}

function renderItem(ctx, item) {
  let control;
  if (!item.available) {
    control = h("span", { class: "pill" }, ["Unavailable"]);
  } else if (item.control === "token") {
    control = textButton("Manage", ctx.onToken);
  } else if (item.control === "health") {
    const status = h(
      "span",
      { class: healthClass(ctx.health), title: ctx.health?.text || "" },
      [ctx.health?.text || ""],
    );
    control = h("span", { class: "setting-inline" }, [status, textButton("Check", ctx.onHealth)]);
  } else if (item.control === "mode") {
    control = renderMode(ctx);
  } else if (item.control === "agent") {
    control = renderAgent(ctx);
  } else if (item.control === "scroll") {
    control = renderSwitch(ctx.prefs.autoScroll !== false, "Auto-scroll", "scroll", () =>
      ctx.onScroll(ctx.prefs.autoScroll === false),
    );
  } else if (item.control === "cloud") {
    control = renderSwitch(ctx.prefs.cloud !== false, "Cloud", "cloud", () =>
      ctx.onCloud(ctx.prefs.cloud === false),
    );
  }
  return h(
    "div",
    {
      class: item.available ? "setting-row" : "setting-row unavailable",
      "data-setting": item.id,
      "data-available": item.available ? "true" : "false",
    },
    [
      h("div", { class: "setting-copy" }, [
        h("div", { class: "setting-title" }, [item.title]),
        h("div", { class: "setting-detail" }, [item.detail]),
      ]),
      control ? h("div", { class: "setting-control" }, [control]) : null,
    ],
  );
}

export function renderSettingsPanel(ctx) {
  const rows = modelRows(ctx.catalog, ctx.prefs, ctx.catalogLoaded);
  const query = String(ctx.query || "");
  const sections = query.trim()
    ? searchSections(query, rows)
    : SECTIONS.filter((section) => section.id === ctx.section);
  const title = document.getElementById("settings-title");
  const active = SECTIONS.find((section) => section.id === ctx.section);
  title.textContent = query.trim() ? "Search" : active?.label || "Settings";

  const nav = document.getElementById("settings-tabs");
  const navSections = query.trim() ? sections : SECTIONS;
  nav.replaceChildren(
    ...navSections.map((section) => {
      const button = h(
        "button",
        {
          type: "button",
          class: !query.trim() && section.id === ctx.section ? "on" : "",
          "data-section": section.id,
        },
        [section.label],
      );
      button.addEventListener("click", () => ctx.onSection(section.id));
      return button;
    }),
  );

  const body = document.getElementById("settings-body");
  if (!sections.length) {
    body.replaceChildren(h("p", { class: "empty" }, ["No settings match."]));
  } else {
    const blocks = [];
    for (const section of sections) {
      if (query.trim()) blocks.push(h("h3", { class: "settings-section" }, [section.label]));
      for (const item of section.items) {
        blocks.push(item.control === "models" ? renderModels(ctx, rows) : renderItem(ctx, item));
      }
    }
    body.replaceChildren(...blocks);
  }

  if (ctx.focus) {
    document.querySelector(`[data-focus="${CSS.escape(ctx.focus)}"]`)?.focus();
  }
}
