export const title = "HER resident gates and verified retirement";

export const colors = {
  Admission: "blue",
  Verify: "purple",
  Retire: "orange",
  Result: "teal",
};

export function group(v) {
  if (v.stop === "idle") return "Admission";
  if (["success", "refused"].includes(v.stop)) return "Result";
  return ["probe", "read", "verify"].includes(v.stop) ? "Verify" : "Retire";
}

export function state(v) {
  const facts = Object.keys(v).sort().map(key => [key, v[key]]);
  return `${v.role} / ${v.stop} / generations ${JSON.stringify(v.life)}` + "\n" + JSON.stringify(facts);
}

const steps = {
  TakeOwner: "lock the runtime and role",
  PublishMarker: "publish the owner generation",
  ShareEndpoint: "take the shared endpoint transition gate",
  TakeSource: "reserve the common conversation",
  ExitProcess: "exit and release process handles",
  BeginStop: "confirm the stopped revision under the desired gate",
  ProbeOwner: "probe the selected role gate",
  ReadMarker: "read the retained marker",
  VerifyOwner: "verify role, image and live generation",
  Unreadable: "refuse uncertain ownership or identity",
  PinProcess: "open the process handle for the recorded PID",
  CompareIdentity: "compare the pinned generation",
  Signal: "request termination through the pinned handle",
  ObserveRelease: "observe a free gate or exhaust the wait",
  ReportStop: "return from retirement",
  Done: "retain the stop result",
};

export function step(action, before, after) {
  return steps[action] ?? action;
}
