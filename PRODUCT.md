# Product

<!-- impeccable:product-schema 1 -->

## Platform

web

## Users

- **The owner** runs HER on a Windows computer. A first-time owner may have little technical experience. As administrator, they decide where she can participate, check what happened in a conversation and intervene when needed.
- **QQ participants** talk with HER in private chats and groups. They experience her through what she remembers, when she joins in and when she gives others room to talk.

## Product Purpose

HER keeps people company in QQ private chats and groups. Local companionship on the owner’s computer is also a product goal.

A new owner should be able to set up HER and get her running with little technical knowledge. Once she is running, natural conversation and reliable owner control carry equal weight. HER should know when to join in, and the owner should be able to tell why she spoke or stayed quiet and intervene safely.

**Open decisions.** How the owner will interact with HER locally and which messaging platforms might follow QQ remain open.

## Positioning

In a busy QQ group, HER can read a conversation, wait through a burst of messages, join in later or stay quiet. Her participation mode, wake conditions, persona and permitted memories shape that behavior. The owner can inspect recorded turns and check which participation rules apply.

## Operating Context

The owner opens **HER 控制台** from the Windows tray or a browser on the same computer. Both use the same Simplified Chinese web app. The desktop window hosts it in WebView2. The owner can also receive alerts and issue selected commands by private QQ message.

When HER goes quiet, the owner checks QQ readiness, conversation access, participation mode, wake conditions, pauses and quotas. If a send may have reached QQ, the owner checks the outbox and the conversation before deciding whether to send again.

## Capabilities and Constraints

- 普通聊天 replies to eligible messages in order. 二代仿真 lets HER choose when to speak, wait or wake. 管理员代理 serves only the administrator’s private chat.
- Conversation settings can inherit global values. Access rules govern which memories HER may recall. Resetting a session preserves local chat history. Clearing that history is a separate action.
- The console listens on loopback and serves its embedded app under a strict Content Security Policy. Use 管理员密码 for the administrator password, 控制台令牌 for the machine credential and 浏览器会话 for a signed-in browser. The browser needs the token only to set the first password.

## Product Principles

1. **Make the first conversation easy to reach.** Explain what the owner needs to do next, how to tell when QQ is ready and which settings can wait.
2. **Respect the pace of the conversation.** Let people finish a thought. A well-timed silence can be as appropriate as a reply.
3. **Explain participation with evidence.** Distinguish waiting from a blocked reply or an outage. Say when the cause is unknown or the last observation is stale.
4. **Keep intervention deliberate.** Show which conversations a change affects and distinguish drafts from saved values. Inspecting a turn must never replay it. Verify uncertain outcomes before retrying.
5. **Respect conversation boundaries.** Keep private memories, administrator approvals and operational diagnostics within their permitted audience.

## Accessibility & Inclusion

Support keyboard navigation, visible focus, Chinese input methods and pinyin initials in command search. Respect reduced motion and Windows High Contrast. Maintain WCAG 2.1 AA text contrast in light and dark themes.

## Evidence on Hand

- [Owner guide](docs/user-guide.zh-CN.md) and [glossary](GLOSSARY.md) for daily operations and Chinese terminology.
- [Console navigation](her-ui/src/catalog/navigation.ts) and [console contracts](her-ui/AGENTS.md) for current workflows and safeguards.
- [UI fixture catalogue](her/tests/ui/catalogue.json) for reproducible examples. Use synthetic data in public materials.
