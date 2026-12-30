export const title = "HER transcription deadlines, results and worker shutdown";
export const colors = {
  "Queue": "blue",
  "Helper": "purple",
  "Journal": "teal",
  "Shutdown": "orange",
  "Finished": "tan"
};

export function group(v) {
  if (v.listener !== "open") return "Shutdown";
  if (v.phase === "end") return "Finished";
  if (["submit", "queued", "claimed"].includes(v.phase)) return "Queue";
  if (["download", "request", "socket", "accepted", "reserved", "working", "reply"].includes(v.phase)) return "Helper";
  return "Journal";
}

export function state(v) {
  const ordered = Object.fromEntries(Object.keys(v).sort().map(k => [k, v[k]]));
  return group(v) + " " + JSON.stringify(ordered);
}

const steps = {
  "Accept": "Read the stop flag after accepting the socket",
  "MirrorEvent": "Write the structured event in its own transaction",
  "ObserveToken": "Check the conversation token after draining",
  "Submit": "Register a pending transcription and hold deadline",
  "Delay": "Spend one time unit",
  "Claim": "Claim the runtime permit",
  "Contend": "Try to admit the other uncached message",
  "Lookup": "Look up the second message",
  "Mirror": "Mirror the cached structured result",
  "StartAttempt": "Start the blocking attempt clock",
  "Fetch": "Download within the reserved share",
  "Request": "Pass the remaining deadline to the helper",
  "Reserve": "Test the last helper slot",
  "Spawn": "Start a detached worker",
  "OtherWorker": "Occupy the last slot with another client",
  "Stop": "Signal listener shutdown",
  "Join": "Join the listener thread",
  "Answer": "Write success or failure",
  "WorkerExit": "Release a worker slot",
  "Timeout": "End the client wait",
  "Receive": "Check the reply and remaining budget",
  "Store": "Commit cache and event together",
  "StoreFailed": "Roll back a failed store",
  "Release": "Drop the runtime permit",
  "Notify": "Enqueue the settled job",
  "Cancel": "Remove the handle and abort the task",
  "Expire": "Abort an overdue handle",
  "Drain": "Match completion against active handles",
  "Rotate": "Change the conversation generation",
  "Patch": "Check the token and patch the original row",
  "Done": "Finish the pipeline"
};

export function step(action, before, after) {
  return steps[action] ?? action;
}
