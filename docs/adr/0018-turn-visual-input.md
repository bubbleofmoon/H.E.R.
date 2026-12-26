# Keep automatic visual input within the authorized turn

Status: accepted

A model may need the same picture again after a tool call. Keeping every original in ordinary conversation history would let later turns, backups and fallback routes acquire large private files after the user changed the conversation setting. HER therefore binds automatic visual input to a live receipt and one authorized primary Model route, and keeps the attachment bytes out of canonical model history.

Only a restriction on legacy replay survives in the inbound journal. Recovery cannot recreate permission from a retained message or a media label. This trades an automatic resend after a crash for a predictable privacy boundary. Explicit image tools and locally prepared Voice transcripts keep their own permission checks.
