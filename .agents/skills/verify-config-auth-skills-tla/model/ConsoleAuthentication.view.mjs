export const title = "Console browser authentication and delayed proofs";
export const colors = { Start: "blue", Work: "orange", Recovery: "purple", Refused: "pink", Complete: "teal" };

export function group(v) {
  if (["failed", "denied", "blocked", "crashed"].includes(v.phase)) return "Refused";
  if (["done", "committed", "success"].includes(v.phase)) return "Complete";
  if (/^(repair|rollback|recover|compensate)/i.test(v.phase)) return "Recovery";
  return v.phase === "start" ? "Start" : "Work";
}

export function state(v) {
  const facts = Object.keys(v).sort().map(key => [key, v[key]]);
  return v.phase + "\n" + JSON.stringify(facts);
}

const steps = {
  "Boundary": "Check the browser request or local page context",
  "Install": "Commit the first password and browser session",
  "SecondSetup": "Reject setup after the winning commit",
  "LoadChallenge": "Read the password challenge and throttle",
  "OtherFailure": "Record a competing password failure",
  "Change": "Rotate password and invalidate prior sessions",
  "CompleteLogin": "Recheck the challenge and issue a session",
  "WrongPassword": "Persist the threshold failure",
  "RefuseLogin": "Refuse a superseded or throttled proof",
  "Restart": "Restart with the saved throttle",
  "Reverse": "Move the wall clock backward",
  "Clamp": "Limit the stored wait to fifteen minutes",
  "Retry": "Check the saved deadline on retry",
  "AutoSignIn": "Issue a local browser session",
  "Admit": "Admit the old browser session",
  "Revoke": "Delete the selected session",
  "Restore": "Publish another restore generation",
  "ClockChange": "Reverse the clock or reach idle expiry",
  "Recheck": "Recheck the delayed browser proof",
  "Done": "Finish the authentication request"
};

export function step(action, before, after) {
  return steps[action] ?? action;
}
