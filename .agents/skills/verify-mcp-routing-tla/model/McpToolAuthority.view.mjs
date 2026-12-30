export const title = "HER MCP negotiation, menu authority and session binding";

export const colors = {
  Protocol: "blue",
  Menu: "purple",
  Arguments: "orange",
  Authority: "yellow",
  Done: "tan",
};

export function group(v) {
  if (["receive","handle","write"].includes(v.phase)) return "Protocol";
  if (["capture","lookup"].includes(v.phase)) return "Menu";
  if (["schema","bind"].includes(v.phase)) return "Arguments";
  if (["verify","invoke"].includes(v.phase)) return "Authority";
  return "Done";
}

export function state(v) {
  return [v.phase, ...Object.keys(v).sort().filter(k => k !== "phase")
    .map(k => k + "=" + JSON.stringify(v[k]))].join("\n");
}

const steps = {
  "ListSnapshot": "Read the concurrent discovery generation",
  "EditLearning": "Change permission to learn",
  "Envelope": "Drop a notification or admit a request",
  "Handle": "Choose the reply or start a call",
  "Capture": "Capture the admitted definitions",
  "Lookup": "Look up the tool in its server menu",
  "PrepareCall": "Validate the supplied arguments",
  "BindSession": "Apply session defaults or reject a mismatch",
  "Verify": "Check permission at authorization",
  "Invoke": "Enter the handler with the prepared target",
  "WriteResponse": "Write one reply under the output lock",
  "Done": "Remain at the terminal state"
};

export function step(action, before, after) {
  return steps[action] ?? action;
}
