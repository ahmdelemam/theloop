import assert from "node:assert/strict";
import test from "node:test";
import {
  defaultSettings,
  modelLabel,
  modelRows,
  pickerModels,
  readSettings,
  rowsToShow,
  searchSections,
  toggleModel,
} from "./settings-model.js";

const catalog = [
  { id: "gpt-5.5", name: "GPT-5.5", context_length: 128000 },
  { id: "claude-opus", name: "Claude Opus", context_length: 200000 },
  { id: "deepseek/deepseek-v4-pro", name: "DeepSeek V4 Pro", context_length: 1000000 },
];

test("saved models stay in the picker until the catalog answers", () => {
  const prefs = toggleModel(defaultSettings(), "claude-opus", true);
  assert.deepEqual(pickerModels([], prefs, false), ["main", "fast", "claude-opus"]);
  assert.deepEqual(pickerModels([], prefs, true), ["main", "fast"]);
});

test("picker shows selected models and leaves the rest of the catalog out", () => {
  assert.deepEqual(pickerModels(catalog, defaultSettings()), ["main", "fast"]);
  const enabled = toggleModel(defaultSettings(), "claude-opus", true);
  assert.deepEqual(pickerModels(catalog, enabled), ["main", "fast", "claude-opus"]);
  assert.equal(pickerModels(catalog, enabled).includes("gpt-5.5"), false);
});

test("a model that left the catalog stays out of the picker", () => {
  const prefs = toggleModel(defaultSettings(), "retired", true);
  assert.deepEqual(pickerModels(catalog, prefs), ["main", "fast"]);
  const retired = modelRows(catalog, prefs).find((row) => row.id === "retired");
  assert.equal(retired.missing, true);
  assert.equal(retired.enabled, true);
  assert.equal(retired.detail, "This model left the catalog");
});

test("turning models off keeps at least one and moves the default", () => {
  let prefs = toggleModel(defaultSettings(), "fast", false);
  assert.deepEqual(prefs.enabledModels, ["main"]);
  prefs = toggleModel(prefs, "main", false);
  assert.deepEqual(prefs.enabledModels, ["main"]);
  prefs = toggleModel(defaultSettings(), "gpt-5.5", true);
  prefs = { ...prefs, defaultModel: "gpt-5.5" };
  prefs = toggleModel(prefs, "gpt-5.5", false);
  assert.equal(prefs.defaultModel, "main");
  assert.equal(prefs.enabledModels.includes("gpt-5.5"), false);
});

test("cloud stays on unless the user turns it off", () => {
  assert.equal(defaultSettings().cloud, true);
  assert.equal(readSettings("{}").cloud, true);
  assert.equal(readSettings(JSON.stringify({ cloud: false })).cloud, false);
});

test("stored settings ignore junk and restore a picker when empty", () => {
  assert.deepEqual(readSettings("{").enabledModels, ["main", "fast"]);
  const empty = readSettings(JSON.stringify({ enabledModels: [], defaultMode: "yolo", autoScroll: false }));
  assert.deepEqual(empty.enabledModels, ["main", "fast"]);
  assert.equal(empty.defaultMode, "direct");
  assert.equal(empty.autoScroll, false);
  const saved = readSettings(
    JSON.stringify({ enabledModels: ["fast", "gpt-5.5", "gpt-5.5"], defaultModel: "fast", defaultAgent: "implement" }),
  );
  assert.deepEqual(saved.enabledModels, ["fast", "gpt-5.5"]);
  assert.equal(saved.defaultAgent, "implement");
});

test("model rows list the catalog without putting it in the picker", () => {
  const rows = modelRows(catalog, defaultSettings());
  assert.deepEqual(
    rows.map((row) => row.id),
    ["main", "fast", "gpt-5.5", "claude-opus", "deepseek/deepseek-v4-pro"],
  );
  assert.equal(rows.find((row) => row.id === "gpt-5.5").enabled, false);
  assert.equal(rows.find((row) => row.id === "gpt-5.5").detail, "gpt-5.5 · 128k context");
  assert.equal(rows.find((row) => row.id === "deepseek/deepseek-v4-pro").detail.includes("1M context"), true);
  assert.equal(modelLabel("claude-opus", catalog), "Claude Opus");
  assert.equal(modelLabel("main", catalog), "Main");
});

test("search finds settings, including ones the app cannot perform", () => {
  const rows = modelRows(catalog, defaultSettings());
  const proxy = searchSections("proxy", rows);
  assert.deepEqual(
    proxy.map((section) => section.id),
    ["network"],
  );
  assert.equal(proxy[0].items.some((item) => item.id === "proxy" && item.available === false), true);

  const keys = searchSections("provider", rows).flatMap((section) => section.items);
  assert.equal(keys.some((item) => item.id === "provider-keys" && item.available === false), true);

  const tab = searchSections("tab", rows);
  assert.equal(tab.some((section) => section.id === "tab"), true);
  assert.equal(tab.find((section) => section.id === "tab").items.every((item) => item.available === false), true);

  const fast = rowsToShow(rows, "fast");
  assert.deepEqual(fast.map((row) => row.id), ["fast"]);
  assert.equal(rowsToShow(rows, "model").length, rows.length);
  const waiting = modelRows([], toggleModel(defaultSettings(), "claude-opus", true), false).find(
    (row) => row.id === "claude-opus",
  );
  assert.equal(waiting.missing, false);
  assert.equal(waiting.detail, "Waiting for the catalog");
  assert.equal(searchSections("claude", rows).some((section) => section.id === "models"), true);
});

test("a saved budget survives a round trip and junk falls back to empty", () => {
  const saved = readSettings(
    JSON.stringify({
      budget: { turns: "20", tokens: "150k", cost: "1.50", secs: "1800" },
    }),
  );
  assert.deepEqual(saved.budget, { turns: "20", tokens: "150k", cost: "1.50", secs: "1800" });
  assert.deepEqual(readSettings(JSON.stringify({ budget: "junk" })).budget, {
    turns: "",
    tokens: "",
    cost: "",
    secs: "",
  });
  assert.deepEqual(readSettings("{}").budget, { turns: "", tokens: "", cost: "", secs: "" });
  assert.deepEqual(defaultSettings().budget, { turns: "", tokens: "", cost: "", secs: "" });
});
