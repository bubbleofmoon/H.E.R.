export const title = "Hand approval, files and ledger";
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
  "ReplaceDraft": "Commit a replacement proposal",
  "Lookup": "Read the pending bundle by ID",
  "Evaluate": "Repeat the regression gate",
  "CheckPending": "Compare the pending bundle under the writer lock",
  "BeginRollback": "Load the prior approved bundle",
  "WriteSkill": "Replace the instructions",
  "WriteExperience": "Replace the experience document",
  "WriteScript": "Replace the incoming script",
  "Retire": "Try to delete the obsolete script",
  "FileError": "Fail a file write and try restoration once",
  "SaveRow": "Stage the skill row",
  "InsertEntry": "Stage the ledger entry",
  "Commit": "Commit the row and ledger together",
  "SqlError": "Abort SQL without restoring files",
  "Crash": "Interrupt the open transaction",
  "ReadIndex": "Read the active SQLite index",
  "Done": "Finish the observation"
};

export function step(action, before, after) {
  return steps[action] ?? action;
}
