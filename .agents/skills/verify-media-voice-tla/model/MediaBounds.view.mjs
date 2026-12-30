export const title = "HER media extents, timing and decoded output";
export const colors = {
  "Image": "blue",
  "Video": "purple",
  "Speech": "teal",
  "Rejected": "orange",
  "Returned": "tan"
};

export function group(v) {
  if (v.phase === "returned") return "Returned";
  if (v.stopped || v.phase === "reject") return "Rejected";
  return {image: "Image", iso: "Video", silk: "Speech"}[v.input.kind];
}

export function state(v) {
  const ordered = Object.fromEntries(Object.keys(v).sort().map(k => [k, v[k]]));
  return group(v) + " " + JSON.stringify(ordered);
}

const steps = {
  "ReadChunk": "Read a bounded chunk",
  "EndStream": "Check final stream size",
  "Preflight": "Check pixel and memory budgets",
  "SampleFrames": "Decode the planned frame prefix",
  "Samples": "Account for both sample ranges",
  "Timing": "Check both presentation intervals",
  "ValidateStream": "Validate packet framing",
  "DecodeFrame": "Append one capped PCM frame",
  "Interrupt": "Signal a stop",
  "Abort": "Discard interrupted work",
  "ReturnMedia": "Return the completed output",
  "Done": "Finish processing"
};

export function step(action, before, after) {
  return steps[action] ?? action;
}
