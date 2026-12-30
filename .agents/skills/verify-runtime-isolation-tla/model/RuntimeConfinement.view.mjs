export const title = "HER runtime selection and path use";

export const colors = {
  Selection: "blue",
  Path: "purple",
  Use: "orange",
  Result: "teal",
};

export function group(v) {
  if (["complete", "blocked"].includes(v.phase)) return "Result";
  if (!v.admitted) return "Selection";
  return ["validate", "walk", "resolve", "again", "mkdir", "verifyDir"].includes(v.phase) ? "Path" : "Use";
}

export function state(v) {
  const facts = Object.keys(v).sort().map(key => [key, v[key]]);
  return `${v.op} / ${v.phase} / root ${v.root}` + "\n" + JSON.stringify(facts);
}

const steps = {
  BackupLexical: "check the configured backup name",
  BackupLocal: "check the resolved local destination",
  CheckImage: "check the image against the parsed root",
  StatRoot: "inspect the final root directory",
  MoveAncestor: "redirect the path above the root",
  Canonicalize: "resolve the current root",
  RecheckImage: "check the image against the resolved root",
  ChangeEntry: "change one directory or leaf entry",
  Validate: "validate relative components",
  Walk: "inspect one path component",
  MakeDir: "create a missing parent",
  VerifyDir: "inspect the created directory",
  Resolve: "check the canonical prefix",
  ResolveAgain: "resolve the same target a second time",
  PreOpen: "inspect the leaf before staging",
  OpenFile: "open the reader or create a sibling",
  UseFile: "read the handle or unlink the name",
  VerifyRead: "recheck the path after a protected read",
  AfterStage: "resolve the target after staging",
  BeforeEach: "revalidate before replacement",
  CheckTarget: "inspect the destination leaf",
  Publish: "attempt the sibling rename",
  PostCheck: "resolve the published path",
  Done: "retain the outcome",
};

export function step(action, before, after) {
  return steps[action] ?? action;
}
