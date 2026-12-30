export const title = "HER owner questions and group approval";

export const colors = {
  "Empty": "blue",
  "Waiting": "teal",
  "Reply": "yellow",
  "Sending": "purple",
  "Offline": "tan"
};

export function group(v) {
  if (v.offline) return "Offline";
  if (v.worker !== "idle") return "Sending";
  if (v.input !== "none") return "Reply";
  return v.status === "empty" ? "Empty" : "Waiting";
}

export function state(v) {
  const fields = Object.keys(v).sort().map(key => [key, v[key]]);
  return group(v) + " " + JSON.stringify(Object.fromEntries(fields));
}

const steps = {
  "Reserve": "Reserve an empty slot for the question or group preview",
  "Deliver": "Confirm the gateway delivered every part",
  "Confirm": "Write the snapshot and open the lease",
  "Route": "Route owner text or defer an approval command",
  "ReadSlot": "Capture the open request ID before waiting",
  "Answer": "Recheck owner, request and deadline under the gate",
  "Interrupt": "Signal cancellation or reach a deadline",
  "ChangeOwner": "Install the second owner",
  "Take": "Retire the lease and settle an accepted reply",
  "CheckGroup": "Check the reviewed operation again before sending",
  "HandOff": "Recheck at transport and submit the reviewed message once",
  "Crash": "Lose the live handler and keep the display file",
  "Start": "Clear the snapshot and start with an empty mailbox",
  "Done": "Both interactions retired"
};

export function step(action, before, after) {
  return steps[action] ?? action;
}
