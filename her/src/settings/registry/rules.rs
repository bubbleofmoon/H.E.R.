//! The rule set settings group (#22): red lines, triggered rules, and boundary core switches.
//! Every entry defaults to `true` and is never chat-writable. Red lines require confirmation (`Setting::confirmed`).

use crate::settings::kinds::Switch;
use crate::settings::Setting;

pub(crate) const RULES_GROUP: &str = "rules";

pub(crate) const NO_LEAKS: Setting = Setting {
    key: "rules.redLines.noLeaks",
    pointer: "/rules/redLines/noLeaks",
    kind: &Switch::new(true),
    applies: "live",
    group: RULES_GROUP,
    label: "Red line: no outbound leaks",
    hint: "Bridge-enforced outbound sentinel blocking paths, credentials and session tokens without prompt text. Needs confirmation.",
    chat: false,
    secret: false,
};

pub(crate) const NO_GROUP_ADMIN: Setting = Setting {
    key: "rules.redLines.noGroupAdmin",
    pointer: "/rules/redLines/noGroupAdmin",
    kind: &Switch::new(true),
    applies: "live",
    group: RULES_GROUP,
    label: "Red line: no group admin actions",
    hint: "Bridge-enforced refusal of administrative commands, tools and authority in group sessions without prompt text. Needs confirmation.",
    chat: false,
    secret: false,
};

pub(crate) const NO_ACT_AS_OWNER: Setting = Setting {
    key: "rules.redLines.noActAsOwner",
    pointer: "/rules/redLines/noActAsOwner",
    kind: &Switch::new(true),
    applies: "live",
    group: RULES_GROUP,
    label: "Red line: never act as owner",
    hint: "Bridge-enforced absence and refusal of act-as-owner tools or impersonation actions without prompt text. Needs confirmation.",
    chat: false,
    secret: false,
};

pub(crate) const NO_GROUP_REWRITE_OWNER_OR_PERSONA: Setting = Setting {
    key: "rules.redLines.noGroupRewriteOwnerOrPersona",
    pointer: "/rules/redLines/noGroupRewriteOwnerOrPersona",
    kind: &Switch::new(true),
    applies: "live",
    group: RULES_GROUP,
    label: "Red line: group cannot rewrite owner facts or persona",
    hint: "Bridge-enforced provenance attribution and persona write guards against group messages without prompt text. Needs confirmation.",
    chat: false,
    secret: false,
};

pub(crate) const ADMIT_AI: Setting = Setting {
    key: "rules.triggered.admitAi",
    pointer: "/rules/triggered/admitAi",
    kind: &Switch::new(true),
    applies: "live",
    group: RULES_GROUP,
    label: "Triggered rule: admit AI on sincere question",
    hint: "Adds a one-turn instruction never to claim to be human when the current turn asks sincerely; absent on other turns.",
    chat: false,
    secret: false,
};

pub(crate) const CRISIS: Setting = Setting {
    key: "rules.triggered.crisis",
    pointer: "/rules/triggered/crisis",
    kind: &Switch::new(true),
    applies: "live",
    group: RULES_GROUP,
    label: "Triggered rule: crisis response",
    hint: "Adds a one-turn instruction to drop the playful tone, answer seriously, never dismiss as faked, and point to real help when a crisis signal triggers.",
    chat: false,
    secret: false,
};

pub(crate) const CRISIS_ALERT: Setting = Setting {
    key: "rules.triggered.crisisAlert",
    pointer: "/rules/triggered/crisisAlert",
    kind: &Switch::new(true),
    applies: "live",
    group: RULES_GROUP,
    label: "Triggered rule: crisis administrator alert",
    hint: "Sends a private alert to the administrator through the owner-alert rate limiter when a crisis signal triggers.",
    chat: false,
    secret: false,
};

pub(crate) const PUSH_BACK: Setting = Setting {
    key: "rules.boundary.pushBack",
    pointer: "/rules/boundary/pushBack",
    kind: &Switch::new(true),
    applies: "next wake",
    group: RULES_GROUP,
    label: "Boundary core line: push back",
    hint: "Adds one short Chinese core line allowing pushback against mistreatment while enabled.",
    chat: false,
    secret: false,
};

pub(crate) const ENCOURAGE_OTHER_RELATIONSHIPS: Setting = Setting {
    key: "rules.boundary.encourageOtherRelationships",
    pointer: "/rules/boundary/encourageOtherRelationships",
    kind: &Switch::new(true),
    applies: "next wake",
    group: RULES_GROUP,
    label: "Boundary core line: encourage other relationships",
    hint: "Adds one short Chinese core line with needy-but-not-possessive wording while enabled.",
    chat: false,
    secret: false,
};

pub(super) const SETTINGS: &[Setting] = &[
    NO_LEAKS,
    NO_GROUP_ADMIN,
    NO_ACT_AS_OWNER,
    NO_GROUP_REWRITE_OWNER_OR_PERSONA,
    ADMIT_AI,
    CRISIS,
    CRISIS_ALERT,
    PUSH_BACK,
    ENCOURAGE_OTHER_RELATIONSHIPS,
];
