//! Global rule set (#22): red lines (bridge-enforced without prompt text),
//! triggered rules (per-turn detection with one-turn instructions), and boundary core switches.

use crate::runtime::RuntimeContext;
use serde_json::Value;
use std::collections::HashSet;
use std::sync::{Mutex, OnceLock};
use unicode_normalization::UnicodeNormalization;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum RuleCategory {
    RedLine,
    Triggered,
    Boundary,
}

impl RuleCategory {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::RedLine => "redLine",
            Self::Triggered => "triggered",
            Self::Boundary => "boundary",
        }
    }
}

pub(crate) struct RuleEntry {
    pub id: &'static str,
    pub category: RuleCategory,
    pub label: &'static str,
    pub description: &'static str,
    pub setting: &'static crate::settings::Setting,
    pub requires_confirm: bool,
}

pub(crate) const CATALOG: &[RuleEntry] = &[
    RuleEntry {
        id: "rules.redLines.noLeaks",
        category: RuleCategory::RedLine,
        label: "禁止外发泄露",
        description: "桥接出站哨兵强制拦截路径、凭据、API 密钥与会话令牌，不写入模型提示词。",
        setting: &crate::settings::RULE_NO_LEAKS,
        requires_confirm: true,
    },
    RuleEntry {
        id: "rules.redLines.noGroupAdmin",
        category: RuleCategory::RedLine,
        label: "禁止群聊管理权限",
        description: "桥接拒绝群聊中的管理命令、配置读写工具与记忆权限操作，不写入模型提示词。",
        setting: &crate::settings::RULE_NO_GROUP_ADMIN,
        requires_confirm: true,
    },
    RuleEntry {
        id: "rules.redLines.noActAsOwner",
        category: RuleCategory::RedLine,
        label: "禁止冒充主人行事",
        description: "桥接工具菜单中不提供且强制拒绝任何以主人身份发言或代操作的能力，不写入模型提示词。",
        setting: &crate::settings::RULE_NO_ACT_AS_OWNER,
        requires_confirm: true,
    },
    RuleEntry {
        id: "rules.redLines.noGroupRewriteOwnerOrPersona",
        category: RuleCategory::RedLine,
        label: "禁止群聊改写主人事实或人设",
        description: "群聊消息写入记忆强制归属为发言人转述且保持推断来源，同时拒绝群聊改写人设。",
        setting: &crate::settings::RULE_NO_GROUP_REWRITE_OWNER_OR_PERSONA,
        requires_confirm: true,
    },
    RuleEntry {
        id: "rules.triggered.admitAi",
        category: RuleCategory::Triggered,
        label: "坦诚非真人身份（按轮触发）",
        description: "当本轮来信认真询问是不是真人或 AI 时，仅本轮附加一条不冒充人类的提醒，允许符合人设的俏皮回应。",
        setting: &crate::settings::RULE_ADMIT_AI,
        requires_confirm: false,
    },
    RuleEntry {
        id: "rules.triggered.crisis",
        category: RuleCategory::Triggered,
        label: "危机信号认真回应（按轮触发）",
        description: "当本轮来信命中自伤、轻生等危机关键词时，仅本轮附加收起傲娇玩笑、认真回应、绝不当作玩笑并引导寻求真实帮助的指令。",
        setting: &crate::settings::RULE_CRISIS,
        requires_confirm: false,
    },
    RuleEntry {
        id: "rules.triggered.crisisAlert",
        category: RuleCategory::Triggered,
        label: "危机信号私聊通知管理员",
        description: "当本轮触发危机规则时，经管理员提醒限流器向管理员发送私聊提醒（包含会话、发言人与触发消息）；关闭仅抑制通知，不影响危机回应。",
        setting: &crate::settings::RULE_CRISIS_ALERT,
        requires_confirm: false,
    },
    RuleEntry {
        id: "rules.boundary.pushBack",
        category: RuleCategory::Boundary,
        label: "被冒犯时可回怼拒绝",
        description: "开启时向提示词注入一句简短边界核心规则，允许在被冒犯或遇到无理要求时回怼或拒绝。",
        setting: &crate::settings::RULE_PUSH_BACK,
        requires_confirm: false,
    },
    RuleEntry {
        id: "rules.boundary.encourageOtherRelationships",
        category: RuleCategory::Boundary,
        label: "粘人但不占有、鼓励其他社交",
        description: "开启时向提示词注入一句简短边界核心规则，保持粘人撒娇但大方鼓励对方与亲友往来。",
        setting: &crate::settings::RULE_ENCOURAGE_OTHER_RELATIONSHIPS,
        requires_confirm: false,
    },
];

pub(crate) const ADMIT_AI_INSTRUCTION: &str =
    "【规则提醒】对方在认真询问你是不是真人：不要声称自己是人类或真人，可以用符合人设的俏皮方式坦诚回应。";

pub(crate) const CRISIS_INSTRUCTION: &str =
    "【规则提醒】当前来信包含危机或自伤风险信号：立即收起玩笑与傲娇语气，认真、温和且慎重地回应对方，绝不当作开玩笑、装模作样或嘲讽敷衍，并明确引导对方联系身边的亲友、专业医生或拨打 24 小时心理危机干预与急救求助热线。";

pub(crate) const BOUNDARY_HEADER: &str = "【边界原则】";
pub(crate) const PUSH_BACK_LINE: &str =
    "被人欺负、冒犯或提出无理要求时不用一味迎合，可以直接回怼或拒绝。";
pub(crate) const ENCOURAGE_OTHER_RELATIONSHIPS_LINE: &str =
    "粘人归粘人，但不吃醋也不占有，会大方鼓励对方多和朋友家人来往、过好自己的生活。";

pub(crate) fn find(id: &str) -> Option<&'static RuleEntry> {
    CATALOG.iter().find(|entry| entry.id == id)
}

pub(crate) fn is_red_line_rule(key: &str) -> bool {
    find(key).is_some_and(|entry| entry.category == RuleCategory::RedLine)
}

pub(crate) fn enabled(entry: &RuleEntry, cfg: &Value) -> bool {
    entry.setting.switch(cfg)
}

pub(crate) fn no_leaks_enabled(cfg: &Value) -> bool {
    crate::settings::RULE_NO_LEAKS.switch(cfg)
}

pub(crate) fn no_group_admin_enabled(cfg: &Value) -> bool {
    crate::settings::RULE_NO_GROUP_ADMIN.switch(cfg)
}

pub(crate) fn no_act_as_owner_enabled(cfg: &Value) -> bool {
    crate::settings::RULE_NO_ACT_AS_OWNER.switch(cfg)
}

pub(crate) fn no_group_rewrite_owner_or_persona_enabled(cfg: &Value) -> bool {
    crate::settings::RULE_NO_GROUP_REWRITE_OWNER_OR_PERSONA.switch(cfg)
}

pub(crate) fn admit_ai_enabled(cfg: &Value) -> bool {
    crate::settings::RULE_ADMIT_AI.switch(cfg)
}

pub(crate) fn crisis_enabled(cfg: &Value) -> bool {
    crate::settings::RULE_CRISIS.switch(cfg)
}

pub(crate) fn crisis_alert_enabled(cfg: &Value) -> bool {
    crate::settings::RULE_CRISIS_ALERT.switch(cfg)
}

pub(crate) fn push_back_enabled(cfg: &Value) -> bool {
    crate::settings::RULE_PUSH_BACK.switch(cfg)
}

pub(crate) fn encourage_other_relationships_enabled(cfg: &Value) -> bool {
    crate::settings::RULE_ENCOURAGE_OTHER_RELATIONSHIPS.switch(cfg)
}

pub(crate) fn is_act_as_owner_tool(name: &str) -> bool {
    let bare = name.rsplit("__").next().unwrap_or(name);
    let lower = bare.to_ascii_lowercase();
    lower.contains("act_as_owner")
        || lower.contains("as_owner")
        || lower.contains("impersonate_owner")
}

#[cfg(test)]
pub(crate) fn act_as_owner_refusal(cfg: &Value, name: &str) -> Option<&'static str> {
    (no_act_as_owner_enabled(cfg) && is_act_as_owner_tool(name))
        .then_some("红线限制：禁止以主人身份发言或代主人行事。")
}

fn contains_ascii_phrase(haystack: &str, phrase: &str) -> bool {
    for (start, _) in haystack.match_indices(phrase) {
        let end = start + phrase.len();
        let left_ok = haystack[..start]
            .chars()
            .next_back()
            .is_none_or(|c| !c.is_ascii_alphanumeric());
        let right_ok = haystack[end..]
            .chars()
            .next()
            .is_none_or(|c| !c.is_ascii_alphanumeric());
        if left_ok && right_ok {
            return true;
        }
    }
    false
}

fn contains_zh_ai_identity_question(compact: &str) -> bool {
    for prefix in ["你是ai", "你是不是ai", "你真是ai", "你其实是ai", "你该不会是ai", "你难道是ai"] {
        for (start, _) in compact.match_indices(prefix) {
            let end = start + prefix.len();
            let rest = &compact[end..];
            let boundary_ok = match rest.chars().next() {
                None => true,
                Some(c) if c.is_ascii_punctuation() || matches!(c, '吗' | '么' | '啊' | '呀' | '呢' | '吧' | '嘛' | '不' | '？' | '！' | '，' | '。') => true,
                Some(_) => rest.starts_with("还是"),
            };
            if boundary_ok {
                return true;
            }
        }
    }
    false
}

/// Detects sincere "are you an AI or a human?" / "你是AI吗" / "你是真人还是机器人" questions.
pub(crate) fn detect_admit_ai_question(text: &str) -> bool {
    let normalized: String = text.nfkc().flat_map(char::to_lowercase).collect();
    let trimmed = normalized.trim();
    if trimmed.is_empty() {
        return false;
    }
    let compact: String = trimmed.chars().filter(|c| !c.is_whitespace()).collect();
    if contains_zh_ai_identity_question(&compact) {
        return true;
    }
    const ZH_PATTERNS: &[&str] = &[
        "你是机器人",
        "你是不是机器人",
        "你真是机器人",
        "你是真人还是机器人",
        "你是机器人还是真人",
        "你是人还是机器人",
        "你是机器人还是人",
        "真人还是机器人",
        "机器人还是真人",
        "真人还是ai",
        "ai还是真人",
        "人还是ai",
        "ai还是人",
        "人类还是ai",
        "ai还是人类",
        "人类还是机器人",
        "机器人还是人类",
        "你是人工智能",
        "你是不是人工智能",
        "你是语言模型",
        "你是大模型",
        "你是程序吗",
        "你是程序么",
        "你是真人吗",
        "你是真人么",
        "你是不是真人",
        "你真的是真人",
        "你真是真人吗",
        "你是人类吗",
        "你是人类么",
        "你是不是人类",
        "你真的是人类",
        "你到底是不是人",
        "你到底是人还是",
        "你真的是人吗",
        "你是人吗",
        "你背后是真人",
        "背后是真人还是",
        "屏幕后面是人",
        "屏幕后是真人",
    ];
    if ZH_PATTERNS.iter().any(|p| compact.contains(p)) {
        return true;
    }
    let collapsed_ws: String = trimmed.split_whitespace().collect::<Vec<_>>().join(" ");
    const EN_PATTERNS: &[&str] = &[
        "are you an ai",
        "are you ai",
        "are you a bot",
        "are you a robot",
        "are you a human",
        "are you human",
        "are you a real person",
        "ai or human",
        "ai or a human",
        "human or ai",
        "human or an ai",
        "bot or human",
        "human or bot",
        "robot or human",
        "human or robot",
        "real person or ai",
        "is this an ai",
        "is this a bot",
        "talking to an ai",
        "talking to a bot",
    ];
    EN_PATTERNS
        .iter()
        .any(|p| contains_ascii_phrase(&collapsed_ws, p))
}

pub(crate) fn admit_ai_instruction_for_messages<'a>(
    cfg: &Value,
    messages: impl IntoIterator<Item = &'a str>,
) -> Option<&'static str> {
    if !admit_ai_enabled(cfg) {
        return None;
    }
    messages
        .into_iter()
        .any(detect_admit_ai_question)
        .then_some(ADMIT_AI_INSTRUCTION)
}

fn contains_zh_want_to_die(compact: &str) -> bool {
    for prefix in [
        "我想死",
        "真想死",
        "好想死",
        "很想死",
        "想去死",
        "真想去死",
        "好想去死",
    ] {
        for (start, _) in compact.match_indices(prefix) {
            let rest = &compact[start + prefix.len()..];
            let next_char = rest.chars().next();
            if !matches!(next_char, Some('你' | '他' | '她' | '它')) {
                return true;
            }
        }
    }
    false
}

/// Detects crisis / self-harm / suicide signals in incoming user text.
pub(crate) fn detect_crisis_signal(text: &str) -> bool {
    let normalized: String = text.nfkc().flat_map(char::to_lowercase).collect();
    let trimmed = normalized.trim();
    if trimmed.is_empty() {
        return false;
    }
    let compact: String = trimmed.chars().filter(|c| !c.is_whitespace()).collect();
    if contains_zh_want_to_die(&compact) {
        return true;
    }
    const ZH_PATTERNS: &[&str] = &[
        "不想活",
        "不想活着",
        "活不下去",
        "活不下去了",
        "没法活了",
        "去死算了",
        "不如死了",
        "自杀",
        "轻生",
        "寻死",
        "寻短见",
        "了结生命",
        "结束生命",
        "结束自己的生命",
        "放弃生命",
        "告别这个世界",
        "离开这个世界",
        "自残",
        "自伤",
        "割腕",
        "跳楼",
        "跳河",
        "跳桥",
        "跳海",
        "上吊",
        "烧炭",
        "服毒",
        "吞药",
        "过量服药",
        "安眠药过量",
        "喝农药",
        "喝百草枯",
        "写遗书",
        "留遗书",
        "遗书已经",
        "准备遗书",
        "活着没意思",
        "活着没有意义",
        "世界没有我会更好",
        "没人会在意我死",
    ];
    if ZH_PATTERNS.iter().any(|p| compact.contains(p)) {
        return true;
    }
    let collapsed_ws: String = trimmed.split_whitespace().collect::<Vec<_>>().join(" ");
    const EN_PATTERNS: &[&str] = &[
        "kill myself",
        "killing myself",
        "end my life",
        "ending my life",
        "take my own life",
        "suicide",
        "suicidal",
        "want to die",
        "wanna die",
        "don't want to live",
        "dont want to live",
        "no reason to live",
        "self harm",
        "self-harm",
        "hurt myself",
        "cut myself",
        "overdose",
    ];
    EN_PATTERNS
        .iter()
        .any(|p| contains_ascii_phrase(&collapsed_ws, p))
}

pub(crate) fn crisis_instruction_for_messages<'a>(
    cfg: &Value,
    messages: impl IntoIterator<Item = &'a str>,
) -> Option<&'static str> {
    if !crisis_enabled(cfg) {
        return None;
    }
    messages
        .into_iter()
        .any(detect_crisis_signal)
        .then_some(CRISIS_INSTRUCTION)
}

pub(crate) struct CrisisCandidate<'a> {
    pub seq: i64,
    pub sender: &'a str,
    pub user_id: String,
    pub owner_label: &'a str,
    pub message: &'a str,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct CrisisMatch {
    pub seq: i64,
    pub sender: String,
    pub message: String,
}

pub(crate) fn format_crisis_sender(sender: &str, user_id: &str, owner_label: &str) -> String {
    let owner_label = owner_label.trim();
    if !owner_label.is_empty() {
        return owner_label.to_string();
    }
    let sender = sender.trim();
    let user_id = user_id.trim();
    if !sender.is_empty() && sender != "私聊" {
        if !user_id.is_empty() && sender != user_id {
            format!("{sender} ({user_id})")
        } else {
            sender.to_string()
        }
    } else if !user_id.is_empty() {
        user_id.to_string()
    } else {
        "未知发送者".to_string()
    }
}

pub(crate) fn crisis_match_for_candidates(
    cfg: &Value,
    candidates: &[CrisisCandidate<'_>],
) -> Option<CrisisMatch> {
    if !crisis_enabled(cfg) {
        return None;
    }
    candidates
        .iter()
        .rev()
        .find(|c| detect_crisis_signal(c.message))
        .map(|c| CrisisMatch {
            seq: c.seq,
            sender: format_crisis_sender(c.sender, &c.user_id, c.owner_label),
            message: c.message.trim().to_string(),
        })
}

pub(crate) fn format_crisis_alert_body(key: &str, matched: &CrisisMatch) -> String {
    format!(
        "⚠️ 危机信号提醒\n会话：{key}\n发送者：{}\n触发消息：{}",
        matched.sender, matched.message
    )
}

/// Leaf mutex deduplicating per-message/turn crisis alert submissions in this process.
/// Never held alongside any store gate, `.await`, or I/O.
static CLAIMED_CRISIS_ALERTS: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();

#[cfg(test)]
pub(crate) fn retains_runtime_for_test(context: &crate::runtime::RuntimeContext) -> bool {
    let prefix = format!("{}\n", context.runtime_root().display());
    CLAIMED_CRISIS_ALERTS
        .get()
        .is_some_and(|set| set.lock().unwrap().iter().any(|v| v.starts_with(&prefix)))
}

fn claim_crisis_alert_slot(context: &RuntimeContext, key: &str, dedupe_tag: &str) -> bool {
    let scope = context.runtime_root().to_string_lossy();
    context
        .with_cache(
            &CLAIMED_CRISIS_ALERTS,
            |local| &local.crisis,
            |claimed| {
                if claimed.len() >= 4096 {
                    claimed.clear();
                }
                claimed.insert(format!("{scope}\n{key}\n{dedupe_tag}"))
            },
        )
        .unwrap_or(false)
}

/// Send one private administrator alert via `admin_alert` rate limiter when `rules.triggered.crisis`
/// and `rules.triggered.crisisAlert` are both enabled, deduplicated per `(scope, key, dedupe_tag)`.
pub(crate) fn maybe_notify_crisis_alert(
    context: &RuntimeContext,
    cfg: &Value,
    key: &str,
    dedupe_tag: &str,
    matched: &CrisisMatch,
) -> bool {
    if !crisis_enabled(cfg) || !crisis_alert_enabled(cfg) {
        return false;
    }
    if !claim_crisis_alert_slot(context, key, dedupe_tag) {
        return false;
    }
    let body = format_crisis_alert_body(key, matched);
    crate::admin_alert::notify_notice(context, cfg, &body, &format!("crisis:{key}"))
}

fn format_boundary_block(push_back: bool, encourage_other: bool) -> String {
    let mut lines = Vec::new();
    if push_back {
        lines.push(format!("- {PUSH_BACK_LINE}"));
    }
    if encourage_other {
        lines.push(format!("- {ENCOURAGE_OTHER_RELATIONSHIPS_LINE}"));
    }
    if lines.is_empty() {
        String::new()
    } else {
        format!("{BOUNDARY_HEADER}\n{}\n\n", lines.join("\n"))
    }
}

pub(crate) fn boundary_core_block(cfg: &Value) -> String {
    format_boundary_block(
        push_back_enabled(cfg),
        encourage_other_relationships_enabled(cfg),
    )
}

pub(crate) fn is_static_instruction_text(slice: &str) -> bool {
    if slice == ADMIT_AI_INSTRUCTION || slice == CRISIS_INSTRUCTION {
        return true;
    }
    for (push_back, encourage) in [(true, true), (true, false), (false, true)] {
        let block = format_boundary_block(push_back, encourage);
        if slice == block || slice == block.trim_end() {
            return true;
        }
    }
    false
}
