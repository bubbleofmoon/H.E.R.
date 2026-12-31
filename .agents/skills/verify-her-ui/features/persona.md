# Personas and prompts

## Sub-features

| Catalogue ID | Proof type | Chromium walk | Observation to check |
| --- | --- | --- | --- |
| `persona-list` | positive | `persona.list` | Refresh the library and check its initial state (read-only) |
| `persona-content` | positive | `persona.edit-load` | Read the selected item into the core editor |
| `persona-create` | positive | `persona.create` | Create a named persona with a core |
| `persona-save` | positive | `persona.save-version` | Save a new version and inspect the version list |
| `persona-rename` | positive | `persona.rename` | Change the name and re-read the item |
| `persona-copy` | positive | `persona.duplicate` | Duplicate under a distinct name |
| `persona-delete` | positive | `persona.delete` | Delete only the copy and verify the original |
| `persona-default` | positive | `persona.assign-default` | Set the global default |
| `persona-clear` | positive | `persona.assign-clear` | Clear the global default |
| `persona-override` | positive | `persona.assign-override` | Assign then clear the conversation override |
| `persona-versions` | positive | `persona.versions` | Find the historical version and approval action |
| `persona-approve` | positive | `persona.approve` | Confirm the pending version |
| `persona-suggestions-load` | positive | `persona.suggestions-load` | Filter suggestions by persona and inspect policy |
| `persona-suggestions-rules` | positive | `persona.suggestions-rules` | Resume automatic edits and check the weekly limit |
| `persona-suggestions-approve` | positive | `persona.suggestions-approve` | Apply a pending suggestion and verify status |
| `persona-suggestions-undo` | positive | `persona.suggestions-undo` | Undo the applied change and read the new status |
| `persona-suggestions-reject` | positive | `persona.suggestions-reject` | Reject a different pending suggestion |
| `effective-prompt` | positive | `persona.effective-prompt` | Load the effective prompt for one conversation (read-only) |
| `wake-words` | positive | `persona.wake-load` | Refresh the selected wake-word log |
| `wake-words-undo` | positive | `persona.wake-undo` | Confirm undo of a seeded wake change |

## How to get to it (user POV)

Open `/persona` (`人设与提示词`). Start in `人设库`, choose `新建人设` or open a row. The persona inspector has `属性与设定` and `版本历史`. Return to the main tabs `自改建议` and `仿真提示词`.

## Driving it with Playwright and WebView2 CDP

Run the [scripted check](README.md) with `--feature persona-and-rules`. For the table use the full Chromium recipe.

The short drive waits for `/api/personas` and the create control. Default CDP captures the library. For versions run the ordered Chromium walk, create a persona, save a new version, inspect and approve it. Read `/api/personas/item` again and compare `/api/personas` assignments. Filter suggestions with `#suggestion-persona-filter`, then load a preview for the assigned conversation.

## Gotchas

Suggestions depend on the seeded base version and earlier edits. A saved draft can differ from the active prompt. Prove activation by checking a synthetic model request separately. Recover an uncertain suggestion result by reading its status before any retry.
