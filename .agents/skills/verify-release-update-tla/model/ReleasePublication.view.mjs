export const title = "HER release signing and publication";
export const colors = {
  "Build": "blue",
  "Stage": "purple",
  "Approval": "tan",
  "Stopped": "orange",
  "Confirmed": "teal",
  "Publish": "yellow"
};

export function group(v) {
  if (["source","checks","manifest","attest"].includes(v.pc)) return "Build";
  if (["stage","hash","sign","verify","rotate","rehearse","create","inspect","save"].includes(v.pc)) return "Stage";
  if (["approve","commit","decision"].includes(v.pc)) return "Approval";
  if (["stop","unknown"].includes(v.pc)) return "Stopped";
  if (["use","end"].includes(v.pc)) return "Confirmed";
  return "Publish";
}

export function state(v) {
  return `${v.pc} · ${JSON.stringify(v)}`;
}

const steps = {
  "ValidateSource": "Validate tag and signing metadata",
  "CheckMain": "Check the exact main revision and required jobs",
  "WriteManifest": "Write image hashes and build identity",
  "Attest": "Attest all three images together",
  "CheckBuild": "End a dry run or verify build provenance",
  "BuildSums": "Bind the images and key generation to the tag",
  "Sign": "Sign the checksum list",
  "VerifyManifest": "Verify the signed manifest",
  "CheckRotation": "Check generation and signer continuity",
  "Rehearse": "Rehearse feed admission",
  "CreateDraft": "Create the five-asset draft",
  "EditDraft": "Change notes or target, remove an asset or delete the draft",
  "RecreateDraft": "Create a replacement draft with a different identity",
  "UploadReplacement": "Upload an image from the other revision",
  "InspectStage": "Read and validate the staged snapshot",
  "SaveStage": "Save the stage receipt",
  "Approve": "Record the confirmed draft identity",
  "CommitApproval": "Commit the approval",
  "RequestPublish": "Make the separate publication decision",
  "ReadDraft": "Compare the draft with the approved snapshot",
  "VerifyGoAhead": "Check committed approval and evidence",
  "CheckDownload": "Check downloaded assets against the manifest",
  "CheckProvenance": "Verify the downloaded build provenance",
  "CheckPolicy": "Require the publication policy",
  "Refresh": "Read the draft one last time",
  "Publish": "Ask the server to publish by release ID",
  "ReadOnlyVerify": "Inspect the server after an ambiguous response",
  "ConfirmPublished": "Verify immutable release, tag and assets",
  "ReportSuccess": "Report verified distribution readiness",
  "Done": "Remain at the terminal outcome"
};

export function step(action, before, after) {
  return steps[action] ?? action;
}
