//! A turn owns one deadline, including normalization and construction of the final parts.
use super::{admit_source, parts_for, Budget, Item, Limits, Prepared};
use crate::runtime::RuntimeContext;
use serde_json::Value;
use futures_util::FutureExt;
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
    cutoff: impl std::future::Future<Output = ()>,
) -> Result<Vec<Value>, tokio::task::JoinError> {
    let started = Instant::now();
    let deadline = turn_end.min(started + PREPARATION_LIMIT);

    // Only the isolated parity build compares policies. Normal turns remain serial.
    #[cfg(feature = "parity-clock")]
    let trial = std::env::var("HER_TEST_MEDIA_WINDOW").ok();
    #[cfg(feature = "parity-clock")]
    let paired = trial.as_deref() == Some("2");
    #[cfg(not(feature = "parity-clock"))]
    let paired = false;
    let limits = Limits::from_config(cfg);
    let ob = crate::console::media_onebot(&context, cfg).ok();
    let cfg = cfg.clone();
    let items = media
        .iter()
        .enumerate()
        .map(|(i, m)| Item::new(i, m, limits))
        .collect();
    let result = prepare(
        items,
        limits,
        deadline,
        cancel,
        cutoff,
        |extra| match (extra, paired) {
            (false, _) => admit_source(),
            (true, true) => super::source_slot(&super::SOURCE_GATE, true),
            (true, false) => None,
        },
        move |index, item, budget| {
            item.prepare(&context, &cfg, ob.as_ref(), &media[index], limits, budget)
        },
    )
    .await;
    #[cfg(feature = "parity-clock")]
    if matches!(trial.as_deref(), Some("1" | "2")) {
        eprintln!("[media-fixture] prep_us={}", started.elapsed().as_micros());
    }
    result
}

fn stopped(cancel: &watch::Receiver<bool>) -> bool {
    *cancel.borrow() || cancel.has_changed().is_err()
}

async fn prepare<P: Send + 'static>(
    items: Vec<Item>,
    limits: Limits,
    deadline: Instant,
    mut cancel: watch::Receiver<bool>,
    cutoff: impl std::future::Future<Output = ()>,
    admit: impl Fn(bool) -> Option<P>,
    load: impl Fn(usize, &Item, &Budget<'_>) -> Prepared + Send + Sync + 'static,
) -> Result<Vec<Value>, tokio::task::JoinError> {
    let items = Arc::new(items);
    let load = Arc::new(load);
    // Closing this sender also stops a detached worker when the caller drops this future.
    let (_owner, lifetime) = watch::channel(());
    let mut parts = Vec::new();
    let mut total = 0;
    let mut index = 0;
    tokio::pin!(cutoff);
    let mut interrupted = false;
    while index < items.len() {
        if stopped(&cancel) {
            return Ok(Vec::new());
        }
        if index >= limits.count {
            parts.extend(parts_for(vec![items[index].base.clone()]));
            index += 1;
            continue;
        }
        interrupted = interrupted || cutoff.as_mut().now_or_never().is_some();
        if interrupted || Instant::now() >= deadline {
            parts.extend(parts_for(
                items[index].failure("preparation_timeout").entries,
            ));
            index += 1;
            continue;
        }
        let Some(permit) = admit(false) else {
            parts.extend(parts_for(items[index].failure("source_gate_busy").entries));
            index += 1;
            continue;
        };
        // Reserve before scheduling either item. A busy extra slot leaves the next
        // item for a new primary attempt, without starting another source for this one.
        let extra = if index + 1 < items.len().min(limits.count)
            && Instant::now() < deadline
            && !stopped(&cancel)
        {
            admit(true)
        } else {
            None
        };
        let mut pending = tokio::task::JoinSet::new();
        for (slot, permit) in std::iter::once(permit).chain(extra).enumerate() {
            let source = index + slot;
            let (items, load) = (items.clone(), load.clone());
            let (stop, lifetime) = (cancel.clone(), lifetime.clone());
            pending.spawn_blocking(move || {
                let _permit = permit;
                let budget = Budget {
                    deadline: Some(deadline),
                    cancelled: &|| stopped(&stop) || lifetime.has_changed().is_err(),
                    reduced: std::cell::Cell::new(false),
                };
                budget.check().ok()?;
                let prepared = load(source, &items[source], &budget);
                budget.check().ok()?;
                let output = parts_for(prepared.entries);
                budget.check().ok()?;
                Some((slot, prepared.raw, output))
            });
        }
        let width = pending.len();
        let mut ready = [None, None];
        while !pending.is_empty() {
            tokio::select! {
                biased;
                _ = cancel.wait_for(|stopped| *stopped) => return Ok(Vec::new()),
                Some(result) = pending.join_next() => {
                    if let Some((slot, raw, output)) = result? {
                        ready[slot] = Some((raw, output));
                    }
                }
                _ = &mut cutoff => {
                    interrupted = true;
                    break;
                }
                _ = tokio::time::sleep_until(deadline.into()) => break,
            }
        }
        // The worker has built all frame parts before the cutoff. Charge raw bytes
        // once per source in original order, even when the later item finished first.
        for outcome in ready.into_iter().take(width) {
            let item = &items[index];
            match outcome {
                Some((raw, output)) => match item.charge(raw, &mut total, limits) {
                    Ok(()) => parts.extend(output),
                    Err(label) => parts.extend(parts_for(vec![label])),
                },
                None => parts.extend(parts_for(item.failure("preparation_timeout").entries)),
            }
            index += 1;
        }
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
    async fn ordered_window_charges_multiframe_sources_in_input_order() {
        let mut serial = Vec::new();
        for paired in [false, true] {
            let (_control, rx) = watch::channel(false);
            let (sent, wait) = mpsc::channel();
            let wait = Mutex::new(wait);
            let done = Arc::new(Mutex::new(Vec::new()));
            let order = done.clone();
            let parts = prepare(
                items(),
                LIMITS,
                Instant::now() + Duration::from_secs(12),
                rx,
                std::future::pending(),
                move |extra| (!extra || paired).then_some(()),
                move |i, item, _| {
                    if i == 0 && paired {
                        wait.lock()
                            .unwrap()
                            .recv_timeout(Duration::from_secs(3))
                            .unwrap();
                    }
                    order.lock().unwrap().push(i);
                    if i == 1 && paired {
                        sent.send(()).unwrap();
                    }
                    let mut prepared = image(item, [70, 31, 30, 1, 80][i]);
                    if i == 0 {
                        let mut second = prepared.entries[0].clone();
                        second["data"] = json!("AQ==");
                        prepared.entries.push(second);
                    }
                    prepared
                },
            )
            .await
            .unwrap();
            if !paired {
                serial = parts;
                assert_eq!(serial[1]["data"], "AA==");
                assert_eq!(serial[3]["data"], "AQ==");
                assert_eq!(serial[4]["text"], "[图片2]（表情体积超过上限，已略过）");
                assert_eq!(serial[6]["name"], "qq-image-3.jpeg");
                assert_eq!(serial[9]["text"], "[图片6]（超过单条上限 5，已跳过）");
            } else {
                assert_eq!(parts, serial);
                assert_eq!(done.lock().unwrap()[0], 1);
            }
            let mut started = done.lock().unwrap().clone();
            started.sort_unstable();
            assert_eq!(started, [0, 1, 2, 3, 4]);
        }
    }

    #[tokio::test]
    async fn ordered_window_keeps_a_ready_second_image_when_the_first_misses_cutoff() {
        let sem = Arc::new(Semaphore::new(4));
        let slots = sem.clone();
        let (_control, rx) = watch::channel(false);
        let (release, hold) = mpsc::channel();
        let hold = Mutex::new(hold);
        let parts = prepare(
            items(),
            LIMITS,
            Instant::now() + Duration::from_secs(1),
            rx,
            std::future::pending(),
            move |_| slots.clone().try_acquire_owned().ok(),
            move |i, item, _| {
                if i == 0 {
                    hold.lock()
                        .unwrap()
                        .recv_timeout(Duration::from_secs(5))
                        .unwrap();
                }
                assert!(i < 2, "a stalled first slot accumulated unbounded work");
                image(item, 75)
            },
        )
        .await
        .unwrap();
        let available = sem.available_permits();
        release.send(()).unwrap();
        let _all = tokio::time::timeout(Duration::from_secs(2), sem.acquire_many(4))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(available, 3);
        assert_eq!(parts[0]["text"], "[图片1]（图片获取失败）");
        assert_eq!(parts[1]["text"], "[图片2]");
        assert_eq!(parts[2]["name"], "qq-image-2.jpeg");
        assert_eq!(parts[3]["text"], "[表情3][表情#3]");
        assert_eq!(parts.len(), 7);
    }

    #[tokio::test]
    async fn borrowed_workers_preserve_foreground_admission_until_they_really_exit() {
        // Same capacity and admission rules, isolated from unrelated parallel tests.
        static GATE: Semaphore = Semaphore::const_new(4);
        let admit = |extra| super::super::source_slot(&GATE, extra);
        let (cancel, rx) = watch::channel(false);
        let (began, mut started) = tokio::sync::mpsc::unbounded_channel();
        let (first, wait_first) = mpsc::channel();
        let (second, wait_second) = mpsc::channel();
        let holds = [Mutex::new(wait_first), Mutex::new(wait_second)];
        let end = Instant::now() + Duration::from_secs(20);
        let background = tokio::spawn(prepare(
            items(),
            LIMITS,
            end,
            rx,
            std::future::pending(),
            admit,
            move |i, item, _| {
                began.send(i).unwrap();
                holds[i]
                    .lock()
                    .unwrap()
                    .recv_timeout(Duration::from_secs(10))
                    .unwrap();
                image(item, 1)
            },
        ));
        let mut running = vec![];
        for _ in 0..2 {
            running.push(
                tokio::time::timeout(Duration::from_secs(4), started.recv())
                    .await
                    .unwrap()
                    .unwrap(),
            );
        }
        running.sort_unstable();
        assert_eq!(running, [0, 1]);
        assert_eq!(GATE.available_permits(), 2);

        // A competing turn obtains its primary slot. Its second item may not
        // borrow the last permit, which remains usable by a fourth foreground call.
        let (_live, rx) = watch::channel(false);
        let foreground = prepare(
            items().into_iter().take(2).collect(),
            LIMITS,
            end,
            rx,
            std::future::pending(),
            admit,
            |i, item, _| {
                let _last = super::super::source_slot(&GATE, false).unwrap();
                assert!(super::super::source_slot(&GATE, false).is_none());
                image(item, if i == 0 { 70 } else { usize::MAX })
            },
        )
        .await
        .unwrap();
        assert_eq!(foreground[1]["name"], "qq-image-1.jpeg");
        assert_eq!(foreground[2]["text"], "[图片2]（表情体积超过上限，已略过）");
        cancel.send(true).unwrap();
        assert!(tokio::time::timeout(Duration::from_secs(2), background)
            .await
            .unwrap()
            .unwrap()
            .unwrap()
            .is_empty());
        assert_eq!(GATE.available_permits(), 2);
        first.send(()).unwrap();
        second.send(()).unwrap();
        let _all = tokio::time::timeout(Duration::from_secs(2), GATE.acquire_many(4))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(started.recv().await, None);
    }

    #[tokio::test]
    async fn media_lookup_keeps_all_four_permits_until_physical_dns_release() {
        static SLOTS: Semaphore = Semaphore::const_new(4);
        let (began, mut observed) = tokio::sync::mpsc::unbounded_channel();
        let latch = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
        let alternates = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let (_live, rx) = watch::channel(false);
        let mut turns = Vec::new();
        for _ in 0..2 {
            let (latch, began, alternates) = (latch.clone(), began.clone(), alternates.clone());
            turns.push(tokio::spawn(prepare(
                items().into_iter().take(2).collect(),
                LIMITS,
                Instant::now() + Duration::from_secs(2),
                rx.clone(),
                std::future::pending(),
                |_| SLOTS.try_acquire().ok(),
                move |_, item, budget| {
                    let (hold, began) = (latch.clone(), began.clone());
                    let result = crate::guarded_fetch::media_lookup_within(
                        "held.example.test",
                        Duration::from_millis(100),
                        move || {
                            began.send(()).unwrap();
                            let lock = hold.0.lock().unwrap();
                            let (_released, timeout) = hold
                                .1
                                .wait_timeout_while(lock, Duration::from_secs(10), |released| {
                                    !*released
                                })
                                .unwrap();
                            assert!(!timeout.timed_out());
                            Ok(Vec::new())
                        },
                    );
                    assert!(result.is_err());
                    if budget.check().is_ok() {
                        alternates.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    }
                    item.failure("fetch_timeout")
                },
            )));
        }
        for _ in 0..4 {
            tokio::time::timeout(Duration::from_secs(3), observed.recv())
                .await
                .unwrap()
                .unwrap();
        }
        for turn in turns {
            let parts = tokio::time::timeout(Duration::from_secs(4), turn)
                .await
                .unwrap()
                .unwrap()
                .unwrap();
            assert_eq!(parts.len(), 2);
        }
        let free = SLOTS.available_permits();
        *latch.0.lock().unwrap() = true;
        latch.1.notify_all();
        let _all = tokio::time::timeout(Duration::from_secs(2), SLOTS.acquire_many(4))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(free, 0);
        assert_eq!(alternates.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn expired_or_busy_sources_preserve_positions_without_starting_io() {
        for (end, expected) in [
            (Instant::now(), 0),
            (Instant::now() + Duration::from_secs(30), LIMITS.count),
        ] {
            let calls = std::cell::Cell::new(0);
            let (_control, rx) = watch::channel(false);
            let parts = prepare(
                items(),
                LIMITS,
                end,
                rx,
                std::future::pending(),
                |_| {
                    calls.set(calls.get() + 1);
                    None::<()>
                },
                |_, _, _| panic!("unadmitted work started"),
            )
            .await
            .unwrap();
            assert_eq!(calls.get(), expected);
            assert_eq!(parts.len(), 6);
            assert_eq!(parts[0]["text"], "[图片1]（图片获取失败）");
            assert_eq!(parts[1]["text"], "[图片2]（表情获取失败）");
            assert_eq!(parts[2]["text"], "[表情3][表情#3]");
            assert_eq!(parts[5]["text"], "[图片6]（超过单条上限 5，已跳过）");
        }
    }

    #[tokio::test]
    async fn cancelled_waiters_keep_source_slots_and_skip_the_real_decoder() {
        use crate::media_normalize::{normalize_while, NormalizeError};
        static SLOTS: Semaphore = Semaphore::const_new(4);
        let mut png = Vec::new();
        image::DynamicImage::new_rgb8(16, 16)
            .write_to(&mut std::io::Cursor::new(&mut png), image::ImageFormat::Png)
            .unwrap();
        let limits = Limits {
            bytes: png.len(),
            ..LIMITS
        };
        let bound = Duration::from_secs(5);
        let (entered, held) = tokio::sync::oneshot::channel();
        let (release, wait) = mpsc::channel();
        let gate = tokio::task::spawn_blocking(move || {
            normalize_while(&[], 256, || {
                entered.send(()).unwrap();
                wait.recv_timeout(Duration::from_secs(15)).unwrap();
                false
            })
        });
        tokio::time::timeout(bound, held).await.unwrap().unwrap();

        let (ready, mut waiting) = tokio::sync::mpsc::unbounded_channel();
        let (observed, mut decoded) = tokio::sync::mpsc::unbounded_channel();
        let run = |count, rx| {
            let (source, ready, observed) = (png.clone(), ready.clone(), observed.clone());
            tokio::spawn(prepare(
                items().into_iter().take(count).collect(),
                limits,
                Instant::now() + Duration::from_secs(30),
                rx,
                std::future::pending(),
                |extra| super::super::source_slot(&SLOTS, extra),
                move |_, item, budget| {
                    let raw = source.clone();
                    // Report the actual production admission check. Even if the
                    // test cancels immediately, this first check has already passed.
                    let entered = std::cell::Cell::new(false);
                    let worker = Budget {
                        deadline: budget.deadline,
                        cancelled: &|| {
                            let stopped = (budget.cancelled)();
                            if !entered.replace(true) {
                                ready.send(source.len()).unwrap();
                            }
                            stopped
                        },
                        reduced: std::cell::Cell::new(false),
                    };
                    match super::super::accepted_diagnosed(raw, limits, &worker) {
                        Ok((img, size)) => {
                            observed.send((count, true)).unwrap();
                            Prepared {
                                entries: item.success_entries(&img, ""),
                                raw: size,
                            }
                        }
                        Err(reason) if reason == "normalize:preparation_stopped" => {
                            observed.send((count, false)).unwrap();
                            item.failure("preparation_stopped")
                        }
                        Err(e) => panic!("unexpected decoder result {e:?}"),
                    }
                },
            ))
        };
        let (cancel, bg_rx) = watch::channel(false);
        let (_live, fg_rx) = watch::channel(false);
        let background = run(2, bg_rx);
        for _ in 0..2 {
            assert_eq!(
                tokio::time::timeout(bound, waiting.recv()).await.unwrap(),
                Some(png.len())
            );
        }
        let foreground = run(1, fg_rx);
        assert_eq!(
            tokio::time::timeout(bound, waiting.recv()).await.unwrap(),
            Some(png.len())
        );
        assert_eq!(SLOTS.available_permits(), 1);
        cancel.send(true).unwrap();
        assert!(tokio::time::timeout(bound, background)
            .await
            .unwrap()
            .unwrap()
            .unwrap()
            .is_empty());
        assert_eq!(SLOTS.available_permits(), 1);
        assert!(decoded.try_recv().is_err());
        assert!(!foreground.is_finished());
        release.send(()).unwrap();
        assert_eq!(gate.await.unwrap().unwrap_err(), NormalizeError::Stopped);
        let output = tokio::time::timeout(bound, foreground)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert!(output[1]["data"].as_str().is_some_and(|b| !b.is_empty()));
        let _all = tokio::time::timeout(bound, SLOTS.acquire_many(4))
            .await
            .unwrap()
            .unwrap();
        let mut outcomes = Vec::new();
        while let Ok(outcome) = decoded.try_recv() {
            outcomes.push(outcome);
        }
        outcomes.sort_unstable();
        assert_eq!(outcomes, [(1, true), (2, false), (2, false)]);
        println!("held source bytes {}", png.len() * 3);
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
                std::future::pending(),
                move |_| slots.clone().try_acquire_owned().ok(),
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
            std::future::pending(),
            move |_| slots.clone().try_acquire_owned().ok(),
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
