//! Limits for owner notifications and gateway silence warnings.

use crate::settings::{kinds::{Choice, FileRule, Integer}, Setting};

pub(crate) const GATEWAY_KIND: Setting = Setting {
    key: "gateway.kind",
    pointer: "/gateway/kind",
    kind: &Choice { options: &["snowluma", "onebot11"], default: "snowluma" },
    applies: "restart",
    group: "alerts",
    label: "QQ gateway adapter",
    hint: "Gateway adapter: snowluma (default, with WebUI and token self-heal) or onebot11 (generic OneBot v11 HTTP+WS such as NapCat or LLOneBot).",
    chat: false,
    secret: false,
};

pub(crate) const ALERT_KEY_WINDOW: Setting = Setting {
    key: "alerts.keyWindowSecs",
    pointer: "/alerts/keyWindowSecs",
    kind: &Integer { min: 1, max: 3_600, default: Some(60), file: FileRule::Clamp },
    applies: "live",
    group: "alerts",
    label: "Alert deduplication",
    hint: "Seconds between notifications with the same key for this runtime.",
    chat: false,
    secret: false,
};

pub(crate) const ALERT_HOURLY_CAP: Setting = Setting {
    key: "alerts.hourlyCap",
    pointer: "/alerts/hourlyCap",
    kind: &Integer { min: 1, max: 100, default: Some(10), file: FileRule::Clamp },
    applies: "live",
    group: "alerts",
    label: "Alerts per hour",
    hint: "Maximum per process in a sliding hour, for each notification budget.",
    chat: false,
    secret: false,
};

pub(crate) const GATEWAY_SILENCE_WARN: Setting = Setting {
    key: "snowluma.silenceWarnMs",
    pointer: "/snowluma/silenceWarnMs",
    kind: &Integer { min: 60_000, max: 86_400_000, default: Some(600_000), file: FileRule::PositiveClamp },
    applies: "live",
    group: "alerts",
    label: "Gateway silence warning",
    hint: "Milliseconds without an event packet before the dependency watch reports silence.",
    chat: false,
    secret: false,
};

pub(super) const SETTINGS: &[Setting] = &[GATEWAY_KIND, ALERT_KEY_WINDOW, ALERT_HOURLY_CAP, GATEWAY_SILENCE_WARN];
