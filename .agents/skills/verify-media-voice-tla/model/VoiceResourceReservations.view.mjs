export const title = "HER voice budgets, file identity and temporary WAV lifetime";
export const colors = {
  "Checking": "blue",
  "Processing": "purple",
  "Delivery": "teal",
  "Cleanup": "orange",
  "Finished": "tan"
};

export function group(v) {
  const phases = Object.values(v.pc);
  if (phases.every(p => p === "end")) return "Finished";
  if (v.chain) return "Delivery";
  if (phases.includes("drop")) return "Cleanup";
  if (phases.some(p => ["synth", "create", "verify", "process", "retry", "ready"].includes(p))) return "Processing";
  return "Checking";
}

export function state(v) {
  const ordered = Object.fromEntries(Object.keys(v).sort().map(k => [k, v[k]]));
  return group(v) + " " + JSON.stringify(ordered);
}

const steps = {
  "Transmit": "Submit with the applicable epoch guard",
  "Age": "Cross the temporary file age threshold",
  "Replace": "Replace the first file at the same path",
  "Resolve": "Resolve an audio file or emotion reference",
  "Preview": "Probe the operator preview",
  "Check": "Read the shared quota without reserving it",
  "Synthesize": "Read the reference and check the synthesis reply",
  "Create": "Write and flush a new temporary WAV",
  "VerifyWav": "Probe the staged WAV",
  "Inspect": "Inspect audio for the send",
  "Process": "Process audio or pass through the WAV",
  "RetryWav": "Retry conversion and select the surviving file",
  "Lock": "Acquire the send chain",
  "Confirm": "Settle a confirmed voice delivery",
  "Commit": "Charge the checked budget",
  "Unlock": "Release the chain after success or failure",
  "Sweep": "Remove a stale temporary entry",
  "Drop": "Release the temporary WAV after use",
  "Done": "Finish both callers"
};

export function step(action, before, after) {
  return steps[action] ?? action;
}
