import assert from "node:assert/strict";
import test from "node:test";
import {
  budgetBody,
  budgetLabel,
  budgetSummary,
  defaultBudget,
  readBudget,
} from "./budget-model.js";

test("an empty budget sends nothing and labels nothing", () => {
  assert.deepEqual(defaultBudget(), { turns: "", tokens: "", cost: "", secs: "" });
  assert.equal(budgetBody(defaultBudget()), null);
  assert.equal(budgetBody({}), null);
  assert.equal(budgetBody(null), null);
  assert.equal(budgetLabel(defaultBudget()), "");
  assert.equal(budgetSummary(null), "");
  assert.equal(budgetSummary({}), "");
});

test("each dimension travels on its own", () => {
  assert.deepEqual(budgetBody({ turns: "20" }), { max_turns: 20 });
  assert.deepEqual(budgetBody({ tokens: "150k" }), { max_total_tokens: 150000 });
  assert.deepEqual(budgetBody({ cost: "1.50" }), { max_cost_usd: 1.5 });
  assert.deepEqual(budgetBody({ secs: "90" }), { max_duration_secs: 90 });

  assert.equal(budgetLabel({ turns: "20" }), "20 turns");
  assert.equal(budgetLabel({ tokens: "150k" }), "150k tokens");
  assert.equal(budgetLabel({ cost: "1.50" }), "$1.50");
  assert.equal(budgetLabel({ secs: "90" }), "90s");
  assert.equal(budgetLabel({ secs: "1800" }), "30m");
  assert.equal(budgetLabel({ turns: "1" }), "1 turn");
});

test("invalid values are ignored instead of blocking the send", () => {
  const ignored = ["0", "-4", "abc", "", null, undefined, NaN, Infinity, -Infinity];
  for (const value of ignored) {
    assert.equal(budgetBody({ turns: value }), null, `turns ${String(value)}`);
    assert.equal(budgetBody({ tokens: value }), null, `tokens ${String(value)}`);
    assert.equal(budgetBody({ secs: value }), null, `secs ${String(value)}`);
    assert.equal(budgetBody({ cost: value }), null, `cost ${String(value)}`);
  }
  assert.equal(budgetBody({ turns: "1.5" }), null);
  assert.equal(budgetBody({ secs: "1.5" }), null);
  assert.deepEqual(budgetBody({ cost: "1.5" }), { max_cost_usd: 1.5 });
  assert.equal(budgetBody({ turns: "0", tokens: "-4", cost: "abc", secs: "0" }), null);
  assert.deepEqual(budgetBody({ turns: "0", cost: "2.5" }), { max_cost_usd: 2.5 });
});

test("token suffixes and separators parse to whole numbers", () => {
  assert.deepEqual(budgetBody({ tokens: "150k" }), { max_total_tokens: 150000 });
  assert.deepEqual(budgetBody({ tokens: "2m" }), { max_total_tokens: 2000000 });
  assert.deepEqual(budgetBody({ tokens: "1,500" }), { max_total_tokens: 1500 });
  assert.deepEqual(budgetBody({ tokens: "1.5k" }), { max_total_tokens: 1500 });
  assert.deepEqual(budgetBody({ turns: "1,500" }), { max_turns: 1500 });
});

test("multi-dimension budgets format compactly", () => {
  const prefs = { turns: "20", tokens: "150k", cost: "1.50", secs: "1800" };
  assert.deepEqual(budgetBody(prefs), {
    max_turns: 20,
    max_total_tokens: 150000,
    max_cost_usd: 1.5,
    max_duration_secs: 1800,
  });
  assert.equal(budgetLabel(prefs), "20 turns · 150k tokens · $1.50 · 30m");
  assert.equal(budgetLabel({ turns: "20", cost: "1.5" }), "20 turns · $1.50");
  assert.equal(budgetSummary({ max_turns: 3, max_cost_usd: 1.5 }), "3 turns · $1.50");
  assert.equal(
    budgetSummary({
      max_turns: 2,
      max_total_tokens: 2000000,
      max_cost_usd: 0.25,
      max_duration_secs: 90,
    }),
    "2 turns · 2m tokens · $0.25 · 90s",
  );
});

test("readBudget keeps typed text and falls back on junk", () => {
  assert.deepEqual(readBudget(null), defaultBudget());
  assert.deepEqual(readBudget("garbage"), defaultBudget());
  assert.deepEqual(readBudget(42), defaultBudget());
  assert.deepEqual(readBudget({ turns: {}, cost: [] }), defaultBudget());
  assert.deepEqual(
    readBudget({ turns: 20, tokens: " 150k ", cost: "1.50", secs: "1800", extra: "x" }),
    { turns: "20", tokens: "150k", cost: "1.50", secs: "1800" },
  );
  assert.deepEqual(readBudget(JSON.stringify({ turns: "3" })), {
    turns: "3",
    tokens: "",
    cost: "",
    secs: "",
  });
});
