export const title = "HER gate acquisition and retry order";

export const colors = {
  restore: "purple",
  settings: "blue",
  release: "teal",
  interaction: "yellow",
  feedback: "orange",
};

export function group(v) {
  return v.chain;
}

export function state(v) {
  const facts = Object.keys(v).sort().map(key => [key, v[key]]);
  return `${v.chain} / positions ${JSON.stringify(v.pos)}` + "\n" + JSON.stringify(facts);
}

const steps = {
  Acquire: "take the next compatible gate",
  ProbeUpdate: "probe the update gate without retaining it",
  Fail: "unwind on error or contention",
  RetryOutside: "drop the prepared guards before another attempt",
  Return: "leave the lock scope",
  Done: "all callers have returned",
};

export function step(action, before, after) {
  return steps[action] ?? action;
}
