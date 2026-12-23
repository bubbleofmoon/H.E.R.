//! A turn owns one deadline, including normalization and construction of the final parts.
use super::{admit_source, parts_for, Budget, Item, Limits, Prepared};
use crate::runtime::RuntimeContext;
use serde_json::Value;
use std::sync::Arc;
use std::time::{Duration, Instant};
use tokio::sync::watch;

const PREPARATION_LIMIT: Duration = Duration::from_secs(8);

pub(crate) async fn model_parts(
    context: RuntimeContext,
    cfg: &Value,
    media: Vec<Value>,
    turn_end: Instant,
    cancel: watch::Receiver<bool>,
) -> Result<Vec<Value>, tokio::task::JoinError> {
    let deadline = turn_end.min(Instant::now() + PREPARATION_LIMIT);
    let limits = Limits::from_config(cfg);
    let ob = crate::console::media_onebot(&context, cfg).ok();
    let cfg = cfg.clone();
    let items = media
        .iter()
        .enumerate()
        .map(|(i, m)| Item::new(i, m, limits))
        .collect();
    prepare(
        items,
        limits,
        deadline,
        cancel,
        admit_source,
        move |index, item, budget| {
            item.prepare(&context, &cfg, ob.as_ref(), &media[index], limits, budget)
        },
    )
    .await
}

async fn prepare<P: Send + 'static>(
    items: Vec<Item>,
    limits: Limits,
    deadline: Instant,
    mut cancel: watch::Receiver<bool>,
    admit: impl Fn() -> Option<P>,
    load: impl Fn(usize, &Item, &Budget<'_>) -> Prepared + Send + Sync + 'static,
) -> Result<Vec<Value>, tokio::task::JoinError> {
    let items = Arc::new(items);
    let load = Arc::new(load);
    // Closing this sender also stops a detached worker when the caller drops this future.
    let (_owner, lifetime) = watch::channel(());
    let mut parts = Vec::new();
    let mut total = 0;
    for (index, item) in items.iter().enumerate() {
        if *cancel.borrow() || cancel.has_changed().is_err() {
            // The caller checks the durable turn cancellation before dispatch.
            return Ok(Vec::new());
        }
        if index >= limits.count {
            parts.extend(parts_for(vec![item.base.clone()]));
            continue;
        }
        if Instant::now() >= deadline {
            parts.extend(parts_for(item.failure("preparation_timeout").entries));
            continue;
        }
        let Some(permit) = admit() else {
            parts.extend(parts_for(item.failure("source_gate_busy").entries));
            continue;
        };
        let worker = {
            let (items, load) = (items.clone(), load.clone());
            let (stop, lifetime) = (cancel.clone(), lifetime.clone());
            tokio::task::spawn_blocking(move || {
                let budget = Budget {
                    deadline: Some(deadline),
                    cancelled: &|| {
                        *stop.borrow()
                            || stop.has_changed().is_err()
                            || lifetime.has_changed().is_err()
                    },
                    reduced: std::cell::Cell::new(false),
                };
                budget.check().ok()?;
                let prepared = load(index, &items[index], &budget);
                budget.check().ok()?;
                Some((prepared, permit))
            })
        };
        let ready = tokio::select! {
            biased;
            _ = cancel.wait_for(|stopped| *stopped) => return Ok(Vec::new()),
            _ = tokio::time::sleep_until(deadline.into()) => None,
            result = worker => result?,
        };
        if let Some((prepared, _permit)) = ready {
            let output = parts_for(item.accept(prepared, &mut total, limits));
            if Instant::now() < deadline {
                parts.extend(output);
                continue;
            }
        }
        parts.extend(parts_for(item.failure("preparation_timeout").entries));
    }
    Ok(parts)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;
    use std::sync::{mpsc, Mutex};
    use tokio::sync::{Notify, Semaphore};

    const LIMITS: Limits = Limits {
        count: 5,
        bytes: 100,
        pixels: 256,
    };

    fn items() -> Vec<Item> {
        [
            json!({}),
            json!({"kind":"sticker"}),
            json!({"kind":"face","faceId":3}),
            json!({}),
            json!({}),
            json!({}),
        ]
        .iter()
        .enumerate()
        .map(|(i, media)| Item::new(i, media, LIMITS))
        .collect()
    }

    fn image(item: &Item, raw: usize) -> Prepared {
        let mut entry = item.base.clone();
        entry["text"] = json!("");
        entry["data"] = json!("AA==");
        entry["mimeType"] = json!("image/jpeg");
        Prepared {
            entries: vec![entry],
            raw,
        }
    }

    #[tokio::test]
    async fn expired_or_busy_sources_preserve_positions_without_starting_io() {
        for end in [Instant::now(), Instant::now() + Duration::from_secs(30)] {
            let (_control, rx) = watch::channel(false);
            let parts = prepare(
                items(),
                LIMITS,
                end,
                rx,
                || None::<()>,
                |_, _, _| panic!("unadmitted work started"),
            )
            .await
            .unwrap();
            assert_eq!(parts.len(), 6);
            assert_eq!(parts[0]["text"], "[图片1]（图片获取失败）");
            assert_eq!(parts[1]["text"], "[图片2]（表情获取失败）");
            assert_eq!(parts[2]["text"], "[表情3][表情#3]");
            assert_eq!(parts[5]["text"], "[图片6]（超过单条上限 5，已跳过）");
        }
    }

    #[tokio::test]
    async fn a_blocked_decoder_keeps_its_permit_when_a_turn_is_cancelled_or_dropped() {
        for drop_turn in [false, true] {
            let sem = Arc::new(Semaphore::new(1));
            let slots = sem.clone();
            let (stop, rx) = watch::channel(false);
            let started = Arc::new(Notify::new());
            let worker = started.clone();
            let (release, hold) = mpsc::channel();
            let hold = Mutex::new(hold);
            let (report, stopped) = tokio::sync::oneshot::channel();
            let report = Mutex::new(Some(report));
            let task = tokio::spawn(prepare(
                items(),
                LIMITS,
                Instant::now() + Duration::from_secs(30),
                rx,
                move || slots.clone().try_acquire_owned().ok(),
                move |i, item, budget| {
                    assert_eq!(i, 0);
                    worker.notify_one();
                    hold.lock()
                        .unwrap()
                        .recv_timeout(Duration::from_secs(8))
                        .unwrap();
                    report
                        .lock()
                        .unwrap()
                        .take()
                        .unwrap()
                        .send(budget.check().is_err())
                        .unwrap();
                    image(item, 1)
                },
            ));
            tokio::time::timeout(Duration::from_secs(3), started.notified())
                .await
                .unwrap();
            if drop_turn {
                task.abort();
                assert!(task.await.unwrap_err().is_cancelled());
            } else {
                stop.send(true).unwrap();
                let output = tokio::time::timeout(Duration::from_secs(2), task)
                    .await
                    .unwrap()
                    .unwrap()
                    .unwrap();
                assert!(output.is_empty());
            }
            assert_eq!(sem.available_permits(), 0);
            release.send(()).unwrap();
            assert!(stopped.await.unwrap());
            let _slot = tokio::time::timeout(Duration::from_secs(2), sem.acquire())
                .await
                .unwrap()
                .unwrap();
        }
    }

    #[tokio::test]
    async fn one_cutoff_preserves_already_assembled_output_and_raw_byte_selection() {
        let sem = Arc::new(Semaphore::new(1));
        let slots = sem.clone();
        let (_control, rx) = watch::channel(false);
        let (release, hold) = mpsc::channel();
        let hold = Mutex::new(hold);
        let end = Instant::now() + Duration::from_secs(1);
        let parts = prepare(
            items(),
            LIMITS,
            end,
            rx,
            move || slots.clone().try_acquire_owned().ok(),
            move |index, item, budget| {
                assert_eq!(budget.deadline, Some(end));
                match index {
                    0 => image(item, 70),
                    1 => image(item, 31),
                    2 => image(item, 30),
                    3 => {
                        hold.lock()
                            .unwrap()
                            .recv_timeout(Duration::from_secs(6))
                            .unwrap();
                        image(item, 0)
                    }
                    _ => panic!("started a source after the cutoff"),
                }
            },
        )
        .await
        .unwrap();
        assert_eq!(sem.available_permits(), 0);
        release.send(()).unwrap();
        let _slot = tokio::time::timeout(Duration::from_secs(2), sem.acquire())
            .await
            .unwrap()
            .unwrap();
        assert_eq!(parts.len(), 8);
        assert_eq!(parts[1]["name"], "qq-image-1.jpeg");
        assert_eq!(parts[2]["text"], "[图片2]（表情体积超过上限，已略过）");
        assert_eq!(parts[4]["name"], "qq-image-3.jpeg");
        assert_eq!(parts[5]["text"], "[图片4]（图片获取失败）");
        assert_eq!(parts[6]["text"], "[图片5]（图片获取失败）");
        assert_eq!(parts[7]["text"], "[图片6]（超过单条上限 5，已跳过）");
    }
}
