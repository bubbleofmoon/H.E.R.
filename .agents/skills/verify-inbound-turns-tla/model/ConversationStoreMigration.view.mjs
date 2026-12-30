export const title = "HER cold conversation store and reader snapshots"

export const colors = {
  Inspect: "blue",
  Mixed: "orange",
  Remnant: "purple",
  Import: "yellow",
  Migrated: "teal",
}

export function group(v) {
  if (v.reader === "inspect") return "Inspect"
  if (v.mixed) return "Mixed"
  if (v.stale) return "Remnant"
  if (!v.marked) return "Import"
  return "Migrated"
}

export function state(v) {
  const entries = Object.keys(v).sort().map(key => [key, v[key]])
  return group(v) + " " + JSON.stringify(Object.fromEntries(entries))
}

const steps = {
  Inspect: "Inspect the path and existing schema",
  Verify: "Validate required legacy rows and report syntax",
  Open: "Open or create the database file",
  EnableWal: "Finish WAL negotiation",
  Rollback: "Interrupt the immediate transaction",
  Commit: "Recheck schema and commit the import together",
  Retire: "Remove the legacy turn file after commit",
  Snapshot: "Read version and empty schema in one transaction",
  Marker: "Read migration metadata on the released snapshot handle",
  ReadLegacy: "Select readable legacy rows or retry after absence",
  Done: "Keep the finished state",
}

export function step(action, before, after) {
  return steps[action] ?? null
}
