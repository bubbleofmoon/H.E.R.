export const title = "HER multi-item send attribution and refunds";

export const colors = {
  "Admission": "blue",
  "Sending": "orange",
  "Proof": "yellow",
  "Settlement": "teal",
  "Complete": "purple"
};

export function group(v) {
  if (v.stage === "end") return "Complete";
  if (["verify", "record", "fold"].includes(v.stage)) return "Proof";
  if (["item", "wire", "result", "cancel"].includes(v.stage)) return "Sending";
  return ["settle", "drop"].includes(v.stage) ? "Settlement" : "Admission";
}

export function state(v) {
  const fields = Object.keys(v).sort().map(key => [key, v[key]]);
  return group(v) + " " + JSON.stringify(Object.fromEntries(fields));
}

const steps = {
  Preflight: "Require a nonempty agent token for text sends",
  "Reserve": "Reserve one timestamp per planned item",
  "Claim": "Claim the new or resumed batch",
  "Contend": "Reject the other resume caller",
  "Intent": "Append one durable two-item intent",
  "Attempt": "Append the item attempt before transmission",
  "Transmit": "Check transport authority and start or refuse the send",
  "Cancel": "Write one unsent cancellation",
  "Outcome": "Append a confirmed or uncertain outcome",
  "Settle": "Refund cancelled items by timestamp",
  "Release": "Release the claim after settlement or refusal",
  "Crash": "Drop the process and ignore an incomplete append",
  "TakeChain": "Acquire the send chain after claiming the resume",
  "Fold": "Fold the outbox and check the requested conversation and epoch",
  "Verify": "Look for a single unclaimed history match",
  "RecordProof": "Append a verified confirmation",
  "PlanRetry": "Select only pending and cancelled indices",
  "Done": "Finish the bounded send and resume"
};

export function step(action, before, after) {
  return steps[action] ?? action;
}
