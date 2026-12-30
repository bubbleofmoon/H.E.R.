export const title = "HER sticker reservations and library edits";

export const colors = {
  "Library": "blue",
  "Pending": "yellow",
  "Settled": "purple",
  "Admission": "teal"
};

export function group(v) {
  if (v.route === "library") return "Library";
  if (v.pending.length) return "Pending";
  return v.spent.length ? "Settled" : "Admission";
}

export function state(v) {
  const fields = Object.keys(v).sort().map(key => [key, v[key]]);
  return group(v) + " " + JSON.stringify(Object.fromEntries(fields));
}

const steps = {
  "Reserve": "Check the header and reserve one slot or reject",
  "FetchImage": "Fetch the image or fail before submission",
  "Submit": "Check the reservation and start transmission under authority",
  "Outcome": "Classify the response as refundable or chargeable",
  "Settle": "Remove the matching ID and keep any charge at its original time",
  "ElapseHour": "Age the first reservation out of the window",
  "Reset": "Replace the conversation and revoke pending IDs",
  "FetchList": "Fetch sticker one with a complete or truncated result",
  "EditNote": "Save the local note under the sticker lock",
  "ChangeRemark": "Change the remote remark",
  "SaveRemark": "Publish the successful remark locally",
  "Merge": "Merge the earlier response with the latest local array",
  "Done": "Finish both operations or the library race"
};

export function step(action, before, after) {
  return steps[action] ?? action;
}
