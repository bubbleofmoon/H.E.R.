export const title = "HER stream verification and durable tool ordering";

export const colors = {
  Input: "blue",
  Receipt: "purple",
  Tools: "orange",
  Results: "yellow",
  Done: "tan",
};

export function group(v) {
  if (["job","reserve","read","finish"].includes(v.phase)) return "Input";
  if (["receipt","check","retry","commit"].includes(v.phase)) return "Receipt";
  if (["prepare","start","worker"].includes(v.phase)) return "Tools";
  if (["settle","resume","continue"].includes(v.phase)) return "Results";
  return "Done";
}

export function state(v) {
  return [v.phase, ...Object.keys(v).sort().filter(k => k !== "phase")
    .map(k => k + "=" + JSON.stringify(v[k]))].join("\n");
}

const steps = {
  "RejectJobCalls": "Reject tool output on a text-only job",
  "Reserve": "Commit a fresh running attempt",
  "Observe": "Collect a proposal fragment",
  "TerminalFrame": "Observe the terminal frame",
  "DropStream": "Lose the stream before completion",
  "FinishFrames": "Compare the frame log with the SDK result",
  "Receipt": "Commit the model receipt",
  "CheckBatch": "Check call identities and decide whether to retry",
  "FailAttempt": "Close the dropped attempt",
  "CommitAssistant": "Commit the full assistant call list",
  "Prepare": "Check the submitted menu and arguments",
  "StartRun": "Commit a running tool identity",
  "Dispatch": "Invoke the worker or refuse on cancellation",
  "Settle": "Pair the result with its running call",
  "Resume": "Stop on ambiguity or advance the loop",
  "NextModel": "Reach the next request boundary",
  "Cancel": "Signal cancellation",
  "Interrupt": "Stop at the current durable prefix",
  "Done": "Remain at the terminal state"
};

export function step(action, before, after) {
  return steps[action] ?? action;
}
