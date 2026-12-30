export const title = "HER alert claims, recipient checks and settlement";

export const colors = {
  Claims: "blue",
  Budget: "purple",
  Queue: "orange",
  Delivery: "yellow",
  Finished: "teal",
};

export function group(v) {
  if (["claim","offer","retry"].includes(v.phase)) return "Claims";
  if (["admit"].includes(v.phase)) return "Budget";
  if (["submit","check"].includes(v.phase)) return "Queue";
  if (["checkpoint","send","checkOutcome","settle"].includes(v.phase)) return "Delivery";
  return "Finished";
}

export function state(v) {
  return v.phase + " " + JSON.stringify(Object.fromEntries(
    Object.keys(v).sort().map(key => [key, v[key]])
  ));
}

const steps = {
  "Claim": "Persist a seen key, offer lease or retry deadline before dispatch",
  "Other": "Spend the other runtime's one hourly slot in a selected class",
  "Admit": "Charge the process notice limiter using the runtime-scoped key",
  "Submit": "Hand the job to the outbox or waiting worker",
  "Rotate": "Change the configured administrator",
  "Check": "Reload the administrator configuration before delivery",
  "Checkpoint": "Checkpoint route or dependency dispatch, or prepare a plain message",
  "Replace": "Start a new numbered incident before the old worker settles",
  "Expire": "Let a caller time out or an unstarted route offer expire",
  "Reclaim": "Claim again after the retry deadline while the first job survives",
  "Send": "Submit the private message and record its transport result",
  "Settle": "Apply an outcome only to the matching incident",
  "Inspect": "Check incident eligibility, including optional supervisor release and unknown login",
  "Result": "Return the worker outcome or lose the waiting caller to timeout",
  "Done": "Finish this delivery window"
};

export function step(action, before, after) {
  return steps[action] ?? action;
}
