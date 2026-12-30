//! Conversation-bound Schedule tools. The caller releases the configuration gate before notifying.

use crate::runtime::RuntimeContext;
use crate::schedule::{
    optional_time, Creator, ItemChange, NewItem, PendingApproval, PendingApprovalRequest,
    ScheduleStore, StoreError,
};
use serde_json::{json, Value};

pub(super) const CREATE: &str = "reminder_create";
pub(super) const LIST: &str = "reminder_list";
pub(super) const CHANGE: &str = "reminder_change";
pub(super) const CANCEL: &str = "reminder_cancel";
pub(super) const NAMES: &[&str] = &[CREATE, LIST, CHANGE, CANCEL];

const PAGE_SIZE: usize = 5;

pub(super) fn definitions() -> [Value; 4] {
    let id = json!({"type":"string", "minLength":1, "description":"编号来自 reminder_list 或 reminder_create。"});
    let fields = json!({
        "text": {"type":"string", "description":"提醒内容，最多 500 字。"},
        "at": {"type":"integer", "description":"UTC Unix 毫秒时间戳，与 localAt 二选一。"},
        "localAt": {"type":"string", "description":"使用当前时区的 YYYY-MM-DDTHH:MM，与 at 二选一。"},
        "targetUserId": {"type":["string","integer","null"], "description":"群聊提醒对象的 QQ 号（仅群聊可用，到期时用于 @ 对方）。"},
        "targetName": {"type":["string","null"], "description":"提醒对象称呼，可选。"},
        "repeat": {
            "type":"object", "description":"once 为单次，every 使用 minutes，daily 使用本地 hour 和 minute。",
            "properties": {
                "kind": {"type":"string", "enum":["once","every","daily"]},
                "minutes": {"type":"integer", "minimum":1, "maximum":u32::MAX},
                "hour": {"type":"integer", "minimum":0, "maximum":23},
                "minute": {"type":"integer", "minimum":0, "maximum":59}
            },
            "required":["kind"]
        }
    });
    let mut change = fields.clone();
    change["id"] = id.clone();
    let def = |name, description, properties, required| {
        json!({
            "name": name, "description": description,
            "inputSchema": {"type":"object", "properties":properties, "required":required}
        })
    };
    [
        def(CREATE, "为当前会话创建提醒。私聊直接生效；群聊创建会向管理员发送审批请求，批准后生效。必须提供 at 或 localAt，省略 repeat 时只提醒一次。遇到拒绝时，用自己的语气说明原因。", fields, json!(["text"])),
        def(LIST, "列出自己在当前会话中有效或已暂停的提醒。用 nextOffset 继续查看。", json!({"offset":{"type":"integer","minimum":0}}), json!([])),
        def(CHANGE, "修改当前会话中自己的提醒。私聊直接生效；群聊修改会向管理员发送审批请求，批准后生效。只提供要修改的字段。遇到拒绝时，用自己的语气说明原因。", change, json!(["id"])),
        def(CANCEL, "取消当前会话中自己的提醒。", json!({"id":id}), json!(["id"])),
    ]
}

pub(super) fn dispatch(
    context: &RuntimeContext,
    selection: &crate::social_state::ModeStamp,
    cfg: &Value,
    conversation: &str,
    name: &str,
    args: &Value,
) -> (Value, Option<PendingApproval>) {
    match run(context, selection, cfg, conversation, name, args) {
        Ok((payload, pending)) => (super::tools::text(&payload.to_string(), false), pending),
        Err(StoreError::Unavailable(_)) => (
            super::tools::error("暂时无法读取或保存提醒，请稍后再试"),
            None,
        ),
        Err(error) => (super::tools::error(&error.message()), None),
    }
}

fn run(
    context: &RuntimeContext,
    selection: &crate::social_state::ModeStamp,
    cfg: &Value,
    conversation: &str,
    name: &str,
    args: &Value,
) -> Result<(Value, Option<PendingApproval>), StoreError> {
    let store = ScheduleStore::new(context);
    let now = crate::parity_clock::now_ms();
    let id = || {
        args["id"]
            .as_str()
            .ok_or_else(|| StoreError::Invalid("提醒编号无效".into()))
    };
    let is_group = conversation.starts_with("group:");
    let item = match name {
        LIST => {
            let offset = match args.get("offset") {
                None | Some(Value::Null) => 0,
                Some(value) => value
                    .as_u64()
                    .and_then(|offset| usize::try_from(offset).ok())
                    .ok_or_else(|| StoreError::Invalid("列表起点无效".into()))?,
            };
            let items = store.list_her(conversation)?;
            let end = offset.saturating_add(PAGE_SIZE).min(items.len());
            let page = items.get(offset..end).unwrap_or_default();
            let next = (end < items.len()).then_some(end);
            return Ok((json!({"items":page, "nextOffset":next}), None));
        }
        CANCEL => store.cancel_for(selection, id()?, now, Some(conversation))?,
        CREATE | CHANGE => {
            let fields = args
                .as_object()
                .ok_or_else(|| StoreError::Invalid("提醒参数无效".into()))?;
            let at = optional_time(fields, cfg)?;
            let text = fields
                .get("text")
                .and_then(Value::as_str)
                .map(str::to_owned);
            let repeat = fields
                .get("repeat")
                .filter(|value| !value.is_null())
                .map(|value| {
                    serde_json::from_value(value.clone())
                        .map_err(|_| StoreError::Invalid("重复设置无效".into()))
                })
                .transpose()?;
            let target_user_id = parse_optional_target_user_id(fields)?;
            let target_name = parse_optional_target_name(fields)?;
            if is_group {
                let req = if name == CREATE {
                    let at = at.ok_or_else(|| StoreError::Invalid("请提供提醒时间".into()))?;
                    let text = text.ok_or_else(|| StoreError::Invalid("请提供提醒内容".into()))?;
                    let repeat = repeat.unwrap_or(crate::schedule::Repeat::Once);
                    PendingApprovalRequest::Create(NewItem {
                        creator: Creator::Her,
                        conversation: conversation.into(),
                        text,
                        at,
                        repeat,
                        target_user_id: target_user_id.flatten(),
                        target_name: target_name.flatten(),
                    })
                } else {
                    PendingApprovalRequest::Change {
                        conversation: conversation.into(),
                        item_id: id()?.to_string(),
                        change: ItemChange {
                            text,
                            at,
                            repeat,
                            target_user_id,
                            target_name,
                        },
                    }
                };
                let approval = store.request_group_approval_in(selection, cfg, req, now)?;
                let payload = json!({
                    "pending": true,
                    "requestId": approval.id,
                    "approval": approval
                });
                return Ok((payload, Some(approval)));
            }
            if name == CREATE {
                let at = at.ok_or_else(|| StoreError::Invalid("请提供提醒时间".into()))?;
                let text = text.ok_or_else(|| StoreError::Invalid("请提供提醒内容".into()))?;
                let repeat = repeat.unwrap_or(crate::schedule::Repeat::Once);
                store.create_in(
                    selection,
                    cfg,
                    NewItem {
                        creator: Creator::Her,
                        conversation: conversation.into(),
                        text,
                        at,
                        repeat,
                        target_user_id: target_user_id.flatten(),
                        target_name: target_name.flatten(),
                    },
                    now,
                )?
            } else {
                let change = ItemChange { text, at, repeat, target_user_id, target_name };
                store.update_item_for(selection, id()?, change, now, Some((conversation, cfg)))?
            }
        }
        _ => return Err(StoreError::Invalid("提醒操作无效".into())),
    };
    Ok((json!({"item":item}), None))
}

pub(super) fn notify_owner_group_approval(
    context: &RuntimeContext,
    selection: &crate::social_state::ModeStamp,
    cfg: &Value,
    approval: &PendingApproval,
) {
    let Ok(notice) = approval.notice(selection) else {
        crate::safe_eprintln!("[schedule] reminder notice unavailable");
        return;
    };
    let summary = crate::schedule::format_pending_approval_summary(cfg, approval);
    let body = format!(
        "回复 /approve {} 或 /deny {}\n{summary}",
        approval.id, approval.id
    );
    crate::admin_alert::send_owner_approval_notice(context, cfg, &body, notice);
}

fn parse_optional_target_user_id(
    fields: &serde_json::Map<String, Value>,
) -> Result<Option<Option<String>>, StoreError> {
    match fields.get("targetUserId") {
        None => Ok(None),
        Some(Value::Null) => Ok(Some(None)),
        Some(Value::String(s)) => {
            let trimmed = s.trim();
            Ok(Some((!trimmed.is_empty()).then(|| trimmed.to_string())))
        }
        Some(Value::Number(n)) => match n.as_u64() {
            Some(id) if id > 0 => Ok(Some(Some(id.to_string()))),
            _ => Err(StoreError::Invalid("targetUserId 须为正整数账号".into())),
        },
        Some(_) => Err(StoreError::Invalid("targetUserId 须为正整数账号".into())),
    }
}

fn parse_optional_target_name(
    fields: &serde_json::Map<String, Value>,
) -> Result<Option<Option<String>>, StoreError> {
    match fields.get("targetName") {
        None => Ok(None),
        Some(Value::Null) => Ok(Some(None)),
        Some(Value::String(s)) => {
            let trimmed = s.trim();
            Ok(Some((!trimmed.is_empty()).then(|| trimmed.to_string())))
        }
        Some(_) => Err(StoreError::Invalid("targetName 必须是文字".into())),
    }
}
