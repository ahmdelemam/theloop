import assert from "node:assert/strict";
import test from "node:test";
import { partsFromAssistant } from "./transcript-model.js";

test("thinking is its own part and the answer stays visible", () => {
  const parts = partsFromAssistant({
    type: "assistantmessage",
    turn: 1,
    text_preview: "the file is empty",
    thinking: "check the file first",
  });
  assert.deepEqual(parts, [
    { kind: "thinking", text: "check the file first" },
    { kind: "assistant", text: "the file is empty" },
  ]);
});

test("an older event without thinking is only the answer", () => {
  assert.deepEqual(partsFromAssistant({ text_preview: "done" }), [
    { kind: "assistant", text: "done" },
  ]);
});

test("blank thinking is omitted", () => {
  assert.deepEqual(partsFromAssistant({ text_preview: "done", thinking: "  " }), [
    { kind: "assistant", text: "done" },
  ]);
});
