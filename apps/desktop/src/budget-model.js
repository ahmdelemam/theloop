// Per-task budget for an agent session.
//
// Every field is stored as the raw string the user typed, so a half-finished
// value survives a reload. Parsing only happens when the budget goes out with
// a goal; anything unparseable is dropped instead of blocking the send.

const FIELDS = ["turns", "tokens", "cost", "secs"];

export function defaultBudget() {
  return { turns: "", tokens: "", cost: "", secs: "" };
}

function cleanField(value) {
  if (typeof value === "number") return Number.isFinite(value) ? String(value) : "";
  if (typeof value === "string") return value.trim();
  return "";
}

export function readBudget(raw) {
  const base = defaultBudget();
  if (raw == null) return base;
  let data = raw;
  if (typeof raw === "string") {
    try {
      data = JSON.parse(raw);
    } catch {
      return base;
    }
  }
  if (!data || typeof data !== "object" || Array.isArray(data)) return base;
  for (const field of FIELDS) base[field] = cleanField(data[field]);
  return base;
}

function parseInteger(text, suffix = false) {
  const raw = String(text ?? "").replace(/[,\s]/g, "");
  if (!raw) return null;
  const match = suffix ? raw.match(/^(\d+(?:\.\d+)?)([kKmM])?$/) : raw.match(/^(\d+)$/);
  if (!match) return null;
  let value = Number(match[1]);
  const unit = String(match[2] || "").toLowerCase();
  if (unit === "k") value *= 1000;
  else if (unit === "m") value *= 1_000_000;
  if (!Number.isSafeInteger(value) || value <= 0) return null;
  return value;
}

function parseCost(text) {
  const raw = String(text ?? "").replace(/[$,\s]/g, "");
  if (!raw || !/^\d*\.?\d+$/.test(raw)) return null;
  const amount = Number(raw);
  if (!Number.isFinite(amount) || amount <= 0) return null;
  return amount;
}

const MAX_TURNS = 4_294_967_295;

export function budgetBody(prefs) {
  const budget = readBudget(prefs);
  const body = {};
  const turns = parseInteger(budget.turns);
  if (turns != null && turns <= MAX_TURNS) body.max_turns = turns;
  const tokens = parseInteger(budget.tokens, true);
  if (tokens != null) body.max_total_tokens = tokens;
  const cost = parseCost(budget.cost);
  if (cost != null) body.max_cost_usd = cost;
  const secs = parseInteger(budget.secs);
  if (secs != null) body.max_duration_secs = secs;
  return Object.keys(body).length ? body : null;
}

function turnsLabel(turns) {
  return turns === 1 ? "1 turn" : `${turns} turns`;
}

function tokensLabel(tokens) {
  if (tokens >= 1_000_000 && tokens % 1_000_000 === 0) {
    return `${tokens / 1_000_000}m tokens`;
  }
  if (tokens >= 1000) {
    const thousands = tokens / 1000;
    const text = Number.isInteger(thousands)
      ? String(thousands)
      : thousands.toFixed(1).replace(/\.0$/, "");
    return `${text}k tokens`;
  }
  return `${tokens} tokens`;
}

function secsLabel(secs) {
  return secs % 60 === 0 ? `${secs / 60}m` : `${secs}s`;
}

function costLabel(cost) {
  if (cost >= 0.01) return `$${cost.toFixed(2)}`;
  return `$${cost.toFixed(4).replace(/0+$/, "")}`;
}

function wireInteger(value) {
  const count = Number(value);
  return Number.isSafeInteger(count) && count > 0 ? count : null;
}

function wireCost(value) {
  const cost = Number(value);
  return Number.isFinite(cost) && cost > 0 ? cost : null;
}

function summaryParts(budget) {
  if (!budget || typeof budget !== "object") return [];
  const parts = [];
  const turns = wireInteger(budget.max_turns);
  if (turns != null) parts.push(turnsLabel(turns));
  const tokens = wireInteger(budget.max_total_tokens);
  if (tokens != null) parts.push(tokensLabel(tokens));
  const cost = wireCost(budget.max_cost_usd);
  if (cost != null) parts.push(costLabel(cost));
  const secs = wireInteger(budget.max_duration_secs);
  if (secs != null) parts.push(secsLabel(secs));
  return parts;
}

export function budgetLabel(prefs) {
  const body = budgetBody(prefs);
  return body ? summaryParts(body).join(" · ") : "";
}

export function budgetSummary(budget) {
  return summaryParts(budget).join(" · ");
}
