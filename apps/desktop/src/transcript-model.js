// Turn an assistant event into transcript parts. Thinking is separate from
// the answer so a reasoning model does not hide the reply inside one preview.

export function partsFromAssistant(event) {
  const parts = [];
  const thinking = String(event?.thinking || "").trim();
  if (thinking) parts.push({ kind: "thinking", text: thinking });
  const text = String(event?.text_preview || "");
  if (text) parts.push({ kind: "assistant", text });
  return parts;
}
