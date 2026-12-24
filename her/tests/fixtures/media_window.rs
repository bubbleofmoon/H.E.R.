//! Controlled local bridge trial. Keep fixture scheduling out of the live product.
use super::*;
use base64::Engine;

#[test]
fn ordered_media_window_has_one_reply_and_reconciles_every_source() {
    for width in [1, 2] {
        sample(width, 1);
    }
}

#[test]
#[ignore = "paired media latency rehearsal with synthetic gateway and model peers"]
fn paired_media_first_reply_rehearsal() {
    // Alternate order and use fresh runtimes to avoid attributing warmup to one arm.
    for round in 0..4 {
        let order = if round % 2 == 0 { [1, 2] } else { [2, 1] };
        for width in order {
            sample(width, 6);
        }
    }
}

fn sample(width: usize, count: usize) {
    let mut rig = Rig::new(
        "media-window",
        Seed {
            config: json!({"ackMessage":""}),
            ..Seed::default()
        },
    );
    let durations = [155, 45, 100, 60];
    let pictures: Vec<_> = (0..durations.len())
        .map(|i| {
            let bytes = media_fixtures::still(image::ImageFormat::Png, 40 + i as u32, 24, false);
            base64::engine::general_purpose::STANDARD.encode(bytes)
        })
        .collect();
    let active = Arc::new(AtomicUsize::new(0));
    let peak = Arc::new(AtomicUsize::new(0));
    let finished = Arc::new(Mutex::new(Vec::new()));
    let runs = Arc::new(Mutex::new(Vec::new()));
    let (reply, receive) = std::sync::mpsc::channel();
    lock(&rig.gateway).before_send = Some(Arc::new(move |_| {
        let _ = reply.send(Instant::now());
    }));
    lock(&rig.gateway).intercept = Some(Arc::new({
        let (active, peak, finished, runs) =
            (active.clone(), peak.clone(), finished.clone(), runs.clone());
        move |action, body| {
            if action != "get_image" {
                return None;
            }
            let file = body["file"].as_str()?.strip_suffix(".png")?;
            let (trial, index) = file.split_once('-')?;
            let trial: usize = trial.parse().ok()?;
            let index: usize = index.parse().ok()?;
            lock(&runs).push((trial, index));
            let current = active.fetch_add(1, Ordering::SeqCst) + 1;
            peak.fetch_max(current, Ordering::SeqCst);
            if count == 1 && width == 2 && index < 2 {
                // Force reversed completion for correctness. Measured trials
                // use only the scripted delays.
                assert!(wait_for(LONG, || peak.load(Ordering::SeqCst) == 2));
                if index == 0 {
                    assert!(wait_for(LONG, || lock(&finished).contains(&(trial, 1))));
                }
            }
            thread::sleep(Duration::from_millis(durations[(index + trial) % 4]));
            lock(&finished).push((trial, index));
            active.fetch_sub(1, Ordering::SeqCst);
            if trial % 3 == 2 && index == 2 {
                return Some(json!({"status":"failed","retcode":1404}));
            }
            Some(json!({"status":"ok","retcode":0,"data":{"base64":pictures[index]}}))
        }
    }));
    rig.start_candidate(None, Some(width));
    let pid = rig.candidate.as_ref().unwrap().id();
    println!("MEDIA_BEGIN {width} {pid} {count}");
    let mut timings = Vec::new();
    for trial in 0..count {
        let mut segments = vec![text_seg("ordered media")];
        for index in 0..4 {
            segments.push(json!({"type":"image","data":{"file":format!("{trial}-{index}.png")}}));
        }
        let start = Instant::now();
        rig.push(group_event(
            73701 + trial as i64,
            1001,
            "tester",
            "",
            segments,
        ));
        let sent = receive.recv_timeout(LONG).expect("first gateway effect");
        let elapsed = sent.duration_since(start);
        assert_eq!(active.load(Ordering::SeqCst), 0);
        let prompts = rig.model.prompts();
        assert_eq!(prompts.len(), trial + 1);
        let prompt = &prompts[trial];
        let expected_missing = trial % 3 == 2;
        let labels: Vec<_> = (1..=4)
            .map(|i| prompt.text.find(&format!("[图片{i}]")).unwrap())
            .collect();
        assert!(labels.windows(2).all(|w| w[0] < w[1]));
        assert_eq!(
            prompt.text.matches("获取失败").count(),
            usize::from(expected_missing)
        );
        assert_eq!(
            prompt.text.contains("[图片3]（图片获取失败）"),
            expected_missing
        );
        let observed: Vec<_> = prompt
            .images
            .iter()
            .map(|uri| {
                let (_, data) = uri.split_once(',').unwrap();
                let decoded = base64::engine::general_purpose::STANDARD
                    .decode(data)
                    .unwrap();
                image::load_from_memory(&decoded).unwrap().width()
            })
            .collect();
        let expected: Vec<_> = (40..44).filter(|w| *w != 42 || !expected_missing).collect();
        assert_eq!(observed, expected);
        let completed = wait_for(LONG, || {
            rig.ledger()
                .iter()
                .filter(|r| r["k"] == "ended" && r["outcome"] == "completed")
                .count()
                == trial + 1
        });
        assert!(completed);
        let cleanup = sent.elapsed();
        timings.push((elapsed, cleanup, observed.len()));
    }
    let mut expected = Vec::new();
    for trial in 0..count {
        for index in 0..4 {
            expected.push((trial, index));
        }
    }
    let mut actual = lock(&runs).clone();
    actual.sort_unstable();
    assert_eq!(actual, expected);
    let mut completed = lock(&finished).clone();
    if count == 1 && width == 2 {
        assert_eq!(completed[0], (0, 1));
    }
    completed.sort_unstable();
    assert_eq!(completed, expected);
    assert_eq!(rig.model.prompts().len(), count);
    assert_eq!(rig.texts_to(GROUP_KEY), vec!["synthetic reply"; count]);
    assert_eq!(
        rig.data_lines("send-outbox.jsonl")
            .iter()
            .filter(|r| r["k"] == "confirmed")
            .count(),
        count
    );
    assert_eq!(active.load(Ordering::SeqCst), 0);
    let high = peak.load(Ordering::SeqCst);
    assert_eq!(high, width);
    let log = fs::read_to_string(rig.root.join("candidate-err.log")).unwrap();
    let prep: Vec<u128> = log
        .lines()
        .filter_map(|line| {
            line.strip_prefix("[media-fixture] prep_us=")
                .map(|v| v.parse().unwrap())
        })
        .collect();
    assert_eq!(prep.len(), count);
    for (trial, (elapsed, cleanup, kept)) in timings.into_iter().enumerate() {
        println!(
            "MEDIA_RESULT {}",
            json!({
                "width":width, "trial":trial, "pid":pid,
                "prep_us":prep[trial],"reply_us":elapsed.as_micros(),"cleanup_us":cleanup.as_micros(),
                "kept":kept,"sources":4,"failed":usize::from(trial % 3 == 2),
                "active":active.load(Ordering::SeqCst),"peak":high,
            })
        );
    }
}
