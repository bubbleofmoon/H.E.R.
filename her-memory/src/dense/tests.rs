use crate::{
    recall, DenseModel, FileStamp, MemoryMigrator, MemoryStore, ModelResources, SemanticQuery,
    VerifiedMessage,
};
use rusqlite::Connection;
use std::{
    path::Path,
    sync::{
        atomic::{AtomicUsize, Ordering},
        Arc,
    },
};

#[derive(Default)]
struct Absent(AtomicUsize);

impl ModelResources for Absent {
    fn resources_dir(&self) -> &Path {
        self.0.fetch_add(1, Ordering::Relaxed);
        Path::new("absent")
    }
    fn read_model_file(&self, _: &str) -> Option<Vec<u8>> {
        self.0.fetch_add(1, Ordering::Relaxed);
        None
    }
    fn model_file_stamp(&self, _: &str) -> Option<FileStamp> {
        self.0.fetch_add(1, Ordering::Relaxed);
        None
    }
}

fn store_with_fact(text: &str) -> MemoryStore {
    store_with_message(text, Some("private:7001".into()))
}

fn store_with_message(text: &str, owner: Option<String>) -> MemoryStore {
    let store = MemoryStore::open_prepared(Connection::open_in_memory().unwrap(), owner).unwrap();
    store
        .for_reader("private:7001")
        .write_message(
            VerifiedMessage {
                id: "fact",
                text,
                author_id: "7001",
                position: (10, 0),
            },
            None,
        )
        .unwrap()
        .unwrap();
    store
}

#[test]
fn model_loading_rejects_every_bad_pin_and_revision_before_inference() {
    use crate::MULTILINGUAL_E5_SMALL;
    use fastembed::{AutoDevicePolicy, Pooling, QuantizationMode};

    struct Bundle {
        metadata: Option<&'static str>,
        corrupt: Option<&'static str>,
    }
    impl ModelResources for Bundle {
        fn resources_dir(&self) -> &Path {
            Path::new("fixture")
        }
        fn read_model_file(&self, relative: &str) -> Option<Vec<u8>> {
            let name = relative.strip_prefix("recall/multilingual-e5-small/")?;
            if name == "revision" {
                return self.metadata.map(|v| v.as_bytes().to_vec());
            }
            Some(
                if Some(name) == self.corrupt {
                    b"bad"
                } else {
                    b"abc"
                }
                .to_vec(),
            )
        }
        fn model_file_stamp(&self, _: &str) -> Option<FileStamp> {
            None
        }
    }
    let mut spec = MULTILINGUAL_E5_SMALL;
    let options = spec.options();
    assert_eq!(options.intra_threads, Some(2));
    assert_eq!(options.max_length, 512);
    assert_eq!(options.auto_device, Some(AutoDevicePolicy::PreferCPU));
    assert_eq!(spec.inference_budget, std::time::Duration::from_millis(250));
    assert_eq!(spec.max_distance, 0.18);
    let mut bundle = Bundle {
        metadata: Some("761b726dd34fb83930e26aab4e9ac3899aa1fa78\r\n"),
        corrupt: None,
    };
    // Independent SHA-256 test vector for the three bytes "abc".
    for (_, digest) in &mut spec.artifacts {
        *digest = "ungWv48Bz+pBQUDeXa4iI7ADYaOWF3qctBD/YfIAFa0=";
    }
    let model = spec.verified_model(&bundle).expect("all pins match");
    assert_eq!(model.pooling, Some(Pooling::Mean));
    assert_eq!(model.quantization, QuantizationMode::Dynamic);
    let mut accepted = Vec::new();
    for (name, _) in spec.artifacts {
        bundle.corrupt = Some(name);
        if spec.verified_model(&bundle).is_some() {
            accepted.push(name);
        }
    }
    bundle.corrupt = None;
    for metadata in [
        None,
        Some(""),
        Some("different"),
        Some("761b726dd34fb83930e26aab4e9ac3899aa1fa78\n\n"),
    ] {
        bundle.metadata = metadata;
        if spec.verified_model(&bundle).is_some() {
            accepted.push("revision");
        }
    }
    assert!(
        accepted.is_empty(),
        "accepted invalid model files: {accepted:?}"
    );
}

#[test]
fn resources_without_model_never_trigger_discovery_during_migration_or_recall() {
    let store = store_with_fact("blueberries in autumn");
    let reader = store.for_reader("private:7001");
    let resources = Arc::new(Absent::default());
    let status = MemoryMigrator::new(reader.conn)
        .unwrap()
        .with_model_resources(resources.clone())
        .run_to_completion()
        .unwrap();
    assert!(status.complete);
    let after_migration = resources.0.load(Ordering::Relaxed);
    let hits = recall(
        &reader,
        "blueberries",
        Some(SemanticQuery {
            query: "autumn fruit",
            resources: resources.clone(),
            model: None,
        }),
        5,
        &[],
    )
    .unwrap();
    assert_eq!(hits[0].message_id.as_deref(), Some("fact"));
    assert_eq!(
        (after_migration, resources.0.load(Ordering::Relaxed)),
        (0, 0),
        "disabled migration and recall must not inspect local model files"
    );
}

fn dense_hits(store: &MemoryStore, model: &DenseModel) -> usize {
    recall(
        &store.for_reader("private:7001"),
        "autumn fruit",
        Some(SemanticQuery {
            query: "autumn fruit",
            model: Some(model),
            resources: Arc::new(Absent::default()),
        }),
        5,
        &[],
    )
    .unwrap()
    .len()
}

#[test]
fn attributed_evidence_keeps_its_source_for_search_without_automatic_delivery() {
    let store = store_with_message("blueberries in autumn", None);
    let reader = store.for_reader("private:7001");
    let explicit = reader.search("blueberries", &[], 5).unwrap();
    assert_eq!(explicit.len(), 1);
    assert_eq!(explicit[0].kind, "inference");
    assert_eq!(explicit[0].message_id.as_deref(), Some("fact"));
    assert_eq!(explicit[0].attributed_to.as_deref(), Some("7001"));
    assert_eq!(explicit[0].content, "7001说：blueberries in autumn");
    assert!(recall(&reader, "blueberries", None, 5, &[])
        .unwrap()
        .is_empty());
    let model = DenseModel::with_loader(|_| Some(Box::new(|_| Some(vec![vec![1.0; 384]]))));
    assert_eq!(dense_hits(&store, &model), 0);
    assert!(reader
        .visible_hits_by_ids(&[explicit[0].id], 0)
        .unwrap()
        .is_empty());
}

#[test]
fn warm_recall_repairs_corrupt_width_and_refuses_legacy_probe_hits() {
    let store = store_with_fact("蓝莓");
    let reader = store.for_reader("private:7001");
    let model = DenseModel::with_loader(|_| Some(Box::new(|_| Some(vec![vec![1.0; 384]]))));
    assert_eq!(dense_hits(&store, &model), 1);
    let current = crate::MULTILINGUAL_E5_SMALL.fingerprint();
    reader
        .conn
        .execute(
            "UPDATE memory_embedding_cache SET model=?1, embedding=zeroblob(8)",
            [current],
        )
        .unwrap();
    let repaired = dense_hits(&store, &model);
    let probe = vec![1.0f32; 384];
    let bytes = probe
        .iter()
        .flat_map(|v| v.to_ne_bytes())
        .collect::<Vec<_>>();
    reader
        .conn
        .execute(
            "UPDATE memory_embedding_cache SET model=?1, embedding=?2",
            rusqlite::params![[42u8; 32], bytes],
        )
        .unwrap();
    let probe = crate::DenseProbe::new(&crate::MULTILINGUAL_E5_SMALL, probe).unwrap();
    let evaluate = || {
        crate::recall_with_config(
            &reader,
            "autumn fruit",
            None,
            Some(&probe),
            5,
            &[],
            &crate::RecallConfig::default(),
        )
        .unwrap()
        .len()
    };
    let stale = evaluate();
    reader
        .conn
        .execute("UPDATE memory_embedding_cache SET model=?1", [current])
        .unwrap();
    assert_eq!(
        (repaired, stale, evaluate()),
        (1, 0, 1),
        "repair wrong widths and only rank matching probe artifacts"
    );
}

fn ready_for_embedding<'a>(
    store: &'a MemoryStore,
    model: &'a DenseModel,
    recheck: bool,
) -> MemoryMigrator<'a> {
    let mut migrator = store.migrator().unwrap();
    if recheck {
        assert!(migrator.run_to_completion().unwrap().complete);
    } else {
        while migrator.status().unwrap().provenance.status != crate::migrate::STATUS_COMPLETED {
            migrator.step().unwrap();
        }
    }
    migrator
        .with_model_resources(Arc::new(Absent::default()))
        .with_dense_model(Some(model))
}

fn unit_embedding() -> Vec<u8> {
    let mut bytes = vec![0; 384 * 4];
    bytes[..4].copy_from_slice(&1f32.to_ne_bytes());
    bytes
}

#[test]
fn detached_embedding_rechecks_each_rows_owner_and_scope_before_advancing() {
    let model = DenseModel::with_loader(|_| Some(Box::new(|_| Some(vec![vec![1.0; 384]]))));
    for recheck in [false, true] {
        for change in [
            "UPDATE memory SET owner_id='private:7002'",
            "UPDATE memory SET owner_type='person'",
            "UPDATE memory SET scope='group'",
        ] {
            let store = store_with_fact("blueberries");
            let mut migrator = ready_for_embedding(&store, &model, recheck);
            let batch = migrator.select_embedding_batch().unwrap().unwrap();
            assert_eq!(store.conn().execute(change, []).unwrap(), 1);
            assert_eq!(
                migrator
                    .publish_embedding_batch(
                        &batch,
                        model.spec().fingerprint(),
                        vec![unit_embedding()]
                    )
                    .unwrap(),
                crate::StepOutcome::Progressed {
                    phase: crate::MigrationPhase::Embeddings,
                    processed: 0,
                    last_id: 0,
                },
                "published a stale vector after {change}, recheck={recheck}"
            );
            assert!(MemoryMigrator::embeddings_pending_readonly(store.conn(), &model).unwrap());
            assert!(migrator.run_to_completion().unwrap().complete);
            assert!(!MemoryMigrator::embeddings_pending_readonly(store.conn(), &model).unwrap());
        }
    }
}

#[test]
fn detached_embedding_rejects_wrong_contract_or_vectors_before_any_write() {
    let store = store_with_fact("blueberries");
    store
        .for_reader("private:7001")
        .write_message(
            VerifiedMessage {
                id: "second",
                text: "peaches",
                author_id: "7001",
                position: (11, 0),
            },
            None,
        )
        .unwrap()
        .unwrap();
    let model = DenseModel::with_loader(|_| None);
    let other = model.with_spec(crate::DenseModelSpec {
        passage_prefix: "other: ",
        ..crate::MULTILINGUAL_E5_SMALL
    });
    let migrator = ready_for_embedding(&store, &model, false);
    let batch = migrator.select_embedding_batch().unwrap().unwrap();
    let before = migrator.status().unwrap().embeddings;
    let current = model.spec().fingerprint();
    let changed = other.spec().fingerprint();
    let pair = |last| vec![unit_embedding(), last];
    let invalid = |value: f32| {
        let mut bytes = unit_embedding();
        bytes[..4].copy_from_slice(&value.to_ne_bytes());
        pair(bytes)
    };
    for (case, publisher, fingerprint, vectors) in [
        ("changed selection", &other, changed, pair(unit_embedding())),
        ("wrong encoder", &model, changed, pair(unit_embedding())),
        ("wrong publisher", &other, current, pair(unit_embedding())),
        ("missing", &model, current, vec![unit_embedding()]),
        ("extra", &model, current, vec![unit_embedding(); 3]),
        ("width", &model, current, pair(vec![1; 8])),
        ("zero", &model, current, invalid(0.0)),
        ("infinite", &model, current, invalid(f32::INFINITY)),
        ("nan", &model, current, invalid(f32::NAN)),
        ("unnormalized", &model, current, invalid(2.0)),
    ] {
        let result = store
            .migrator()
            .unwrap()
            .with_dense_model(Some(publisher))
            .publish_embedding_batch(&batch, fingerprint, vectors);
        assert!(result.is_err(), "accepted {case}: {result:?}");
        assert_eq!(migrator.status().unwrap().embeddings, before);
        assert!(store
            .for_reader("private:7001")
            .cached_probes(model.spec(), 2)
            .unwrap()
            .is_empty());
    }
    // A per-row failure marker still lets the next row make progress.
    migrator
        .publish_embedding_batch(&batch, current, vec![Vec::new(), unit_embedding()])
        .unwrap();
    assert!(!MemoryMigrator::embeddings_pending_readonly(store.conn(), &model).unwrap());
    let empty = migrator.select_embedding_batch().unwrap().unwrap();
    let before = migrator.status().unwrap().embeddings;
    for (fingerprint, vectors) in [(changed, vec![]), (current, vec![unit_embedding()])] {
        assert!(migrator
            .publish_embedding_batch(&empty, fingerprint, vectors)
            .is_err());
        assert_eq!(migrator.status().unwrap().embeddings, before);
    }
}

#[test]
fn detached_embedding_cannot_skip_progress_for_another_model() {
    let store = store_with_fact("blueberries");
    let model = DenseModel::with_loader(|_| None);
    let other = model.with_spec(crate::DenseModelSpec {
        revision: "different",
        ..crate::MULTILINGUAL_E5_SMALL
    });
    let migrator = ready_for_embedding(&store, &model, false);
    let batch = migrator.select_embedding_batch().unwrap().unwrap();
    let before = migrator.status().unwrap().embeddings;
    let result = store
        .migrator()
        .unwrap()
        .with_dense_model(Some(&other))
        .mark_embeddings_unavailable_for_batch(&batch);
    assert!(result.is_err(), "skipped another model's rows: {result:?}");
    assert_eq!(migrator.status().unwrap().embeddings, before);
}

#[test]
fn scoped_embedding_rechecks_source_even_when_reader_retains_access() {
    for (name, change) in [
        ("owner", "UPDATE memory SET owner_id='group:3'"),
        ("scope", "UPDATE memory SET scope='private'"),
        ("grant", "DELETE FROM memory_acl WHERE reader_id='group:2'"),
    ] {
        let uri = format!("file:embedding-{name}?mode=memory&cache=shared");
        let store = MemoryStore::open_prepared(
            Connection::open(&uri).unwrap(),
            Some("private:7001".into()),
        )
        .unwrap();
        store
            .conn()
            .execute_batch(
                "INSERT INTO memory(owner_type,owner_id,scope,kind,content,source,created_at)
             VALUES('session','group:1','group','fact','blueberries','fixture',1);",
            )
            .unwrap();
        store
            .admin()
            .grant(
                "session", "group:2", "session", "group:1", "read", "fixture",
            )
            .unwrap();
        let (tx, rx) = std::sync::mpsc::channel();
        let model = DenseModel::with_loader(move |_| {
            let tx = tx.clone();
            let uri = uri.clone();
            Some(Box::new(move |texts| {
                if texts[0].starts_with("passage: ") {
                    let other = Connection::open(&uri).unwrap();
                    tx.send(other.execute(change, []).unwrap()).unwrap();
                }
                Some(vec![vec![1.0; 384]])
            }))
        });
        // The owner can see either version. A delegated reader loses its grant.
        let reader = store.for_reader(if name == "grant" {
            "group:2"
        } else {
            "private:7001"
        });
        let hits = recall(
            &reader,
            "autumn fruit",
            Some(SemanticQuery {
                query: "autumn fruit",
                model: Some(&model),
                resources: Arc::new(Absent::default()),
            }),
            5,
            &[],
        )
        .unwrap();
        assert_eq!(rx.try_recv().unwrap(), 1);
        assert!(hits.is_empty(), "used a stale vector after {name} changed");
        assert!(MemoryMigrator::embeddings_pending_readonly(store.conn(), &model).unwrap());
    }
}

#[test]
fn activating_after_sparse_migration_repairs_stale_rows_and_later_imports() {
    // Migration must still backfill attributed rows for deliberate searches.
    let store = store_with_message("蓝莓", None);
    let reader = store.for_reader("private:7001");
    let add = |id, text| {
        reader
            .write_message(
                VerifiedMessage {
                    id,
                    text,
                    author_id: "7001",
                    position: (20, 1),
                },
                None,
            )
            .unwrap()
            .unwrap()
            .id
    };
    let legacy = add("wide", "旧模型");
    let stale = add("stale", "同宽不同版本");
    let corrupt = add("short", "错误维度");
    let matching = add("good", "有效向量");
    let spec = crate::MULTILINGUAL_E5_SMALL;
    let current = spec.fingerprint();
    for (id, key, dims) in [
        (legacy, [1u8; 32], 512),
        (stale, [2u8; 32], 384),
        (corrupt, current, 8),
        (matching, current, 384),
    ] {
        let mut blob = vec![0u8; 4 * dims];
        blob[..4].copy_from_slice(&1f32.to_ne_bytes());
        reader
            .conn
            .execute(
                "INSERT INTO memory_embedding_cache VALUES(?1, ?2, ?3)",
                rusqlite::params![id, key, blob],
            )
            .unwrap();
    }
    let initial = store.migrator().unwrap().run_to_completion().unwrap();
    assert!(initial.complete);
    let (tx, rx) = std::sync::mpsc::channel();
    let model = DenseModel::with_loader(move |_| {
        let tx = tx.clone();
        Some(Box::new(move |texts| {
            tx.send(texts[0].clone()).unwrap();
            Some(vec![vec![1.0; 384]])
        }))
    });
    let activate = || {
        store
            .migrator()
            .unwrap()
            .with_model_resources(Arc::new(Absent::default()))
            .with_dense_model(Some(&model))
            .with_embedding_batch_size(2)
            .run_to_completion()
            .unwrap()
    };
    let first = activate();
    let calls: Vec<_> = rx.try_iter().collect();
    add("imported", "后来导入");
    let second = activate();
    let later: Vec<_> = rx.try_iter().collect();
    assert_eq!(
        calls,
        [
            "passage: \n7001说：蓝莓",
            "passage: \n7001说：旧模型",
            "passage: \n7001说：同宽不同版本",
            "passage: \n7001说：错误维度",
        ],
        "repair every missing or incompatible row and leave matching rows untouched"
    );
    assert_eq!(later, ["passage: \n7001说：后来导入"]);
    assert_eq!(first.embeddings.status, crate::migrate::STATUS_COMPLETED);
    assert_eq!(second.embeddings.status, crate::migrate::STATUS_COMPLETED);
    assert_eq!(reader.conn.query_row("SELECT COUNT(*) FROM memory_embedding_cache WHERE model=?1 AND length(embedding)=1536", [current], |r| r.get::<_, i64>(0)).unwrap(), 6);
    assert!(activate().complete);
    assert!(rx.try_iter().next().is_none());
}

#[test]
fn failed_load_only_suppresses_retries_for_the_same_spec_at_that_root() {
    let store = store_with_fact("蓝莓");
    let loads = Arc::new(AtomicUsize::new(0));
    let n = loads.clone();
    let model = DenseModel::with_loader(move |_| {
        if n.fetch_add(1, Ordering::Relaxed) == 0 {
            return None;
        }
        Some(Box::new(|_| Some(vec![vec![1.0; 384]])))
    });
    assert_eq!(dense_hits(&store, &model), 0);
    assert_eq!(dense_hits(&store, &model), 0);
    assert_eq!(loads.load(Ordering::Relaxed), 1);
    let replacement = model.with_spec(crate::DenseModelSpec {
        revision: "different",
        ..crate::MULTILINGUAL_E5_SMALL
    });
    assert_eq!(
        dense_hits(&store, &replacement),
        1,
        "a valid revision must get its own load attempt"
    );
    assert_eq!(dense_hits(&store, &model), 0);
    assert_eq!(loads.load(Ordering::Relaxed), 2);
}

#[test]
fn same_root_reuses_matching_rows_and_isolates_each_embedding_contract() {
    use crate::{DenseModelSpec, MULTILINGUAL_E5_SMALL as E5};
    use fastembed::{Pooling, QuantizationMode};

    let mut changed_weights = E5;
    changed_weights.artifacts[0].1 = "other weights";
    let variants = [
        changed_weights,
        DenseModelSpec {
            revision: "other",
            ..E5
        },
        DenseModelSpec {
            pooling: Pooling::Cls,
            ..E5
        },
        DenseModelSpec {
            normalize: false,
            ..E5
        },
        DenseModelSpec {
            query_prefix: "find: ",
            ..E5
        },
        DenseModelSpec {
            passage_prefix: "document: ",
            ..E5
        },
        DenseModelSpec {
            max_length: 256,
            ..E5
        },
        DenseModelSpec {
            passage_chars: 512,
            ..E5
        },
        DenseModelSpec {
            quantization: QuantizationMode::Static,
            ..E5
        },
        DenseModelSpec {
            dimensions: 512,
            ..E5
        },
    ];
    let mut stale_hits = Vec::new();
    for (i, spec) in variants.into_iter().enumerate() {
        let store = store_with_fact("蓝莓");
        let loads = Arc::new(AtomicUsize::new(0));
        let n = loads.clone();
        let width = spec.dimensions;
        let model = DenseModel::with_loader(move |_| {
            let original = n.fetch_add(1, Ordering::Relaxed) == 0;
            let mut written = false;
            Some(Box::new(move |texts| {
                if texts[0].contains("蓝莓") {
                    if !original || written {
                        return None;
                    }
                    written = true;
                }
                Some(vec![vec![1.0; if original { 384 } else { width }]])
            }))
        });
        assert_eq!(dense_hits(&store, &model), 1);
        assert_eq!(
            dense_hits(&store, &model),
            1,
            "matching rows must remain reusable"
        );
        assert_eq!(loads.load(Ordering::Relaxed), 1);
        if dense_hits(&store, &model.with_spec(spec)) != 0 || loads.load(Ordering::Relaxed) != 2 {
            stale_hits.push(i);
        }
    }
    assert!(
        stale_hits.is_empty(),
        "stale model or vectors reused for variant indices {stale_hits:?}"
    );
}

#[test]
fn bilingual_recall_prefixes_before_truncation_and_caches_normalized_vectors() {
    let store = store_with_fact(&format!("7001说：{}", "莓".repeat(2_100)));
    let reader = store.for_reader("private:7001");
    let (tx, rx) = std::sync::mpsc::channel();
    let model = DenseModel::with_loader(move |_| {
        let tx = tx.clone();
        Some(Box::new(move |texts| {
            tx.send(texts.to_vec()).unwrap();
            let mut v = vec![0.0; 384];
            v[..2].copy_from_slice(&[3.0, 4.0]);
            Some(vec![v])
        }))
    });
    let hits = recall(
        &reader,
        "autumn fruit",
        Some(SemanticQuery {
            query: "autumn fruit",
            resources: Arc::new(Absent::default()),
            model: Some(&model),
        }),
        5,
        &[],
    )
    .unwrap();
    let inputs = rx.try_iter().collect::<Vec<_>>();
    assert_eq!(inputs[0], ["query: autumn fruit"]);
    assert_eq!(inputs.len(), 2);
    let prefix = "passage: \n7001说：";
    assert_eq!(
        inputs[1],
        [format!(
            "{prefix}{}",
            "莓".repeat(2_000 - prefix.chars().count())
        )]
    );
    assert_eq!(hits[0].message_id.as_deref(), Some("fact"));
    let bytes: Vec<u8> = reader
        .conn
        .query_row("SELECT embedding FROM memory_embedding_cache", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(bytes.len(), 1_536);
    assert_eq!(
        &bytes[..8],
        &[0.6f32.to_ne_bytes(), 0.8f32.to_ne_bytes()].concat()
    );
}

pub(super) fn e5_bundle() -> impl ModelResources {
    struct Bundle(std::path::PathBuf);
    impl Bundle {
        fn file(&self, relative: &str) -> Option<std::path::PathBuf> {
            let name = relative
                .strip_prefix(super::MULTILINGUAL_E5_SMALL.directory)?
                .strip_prefix('/')?;
            let path = name.split('/').fold(self.0.clone(), |p, part| p.join(part));
            (path.canonicalize().ok()? == path && path.is_file()).then_some(path)
        }
    }
    impl ModelResources for Bundle {
        fn resources_dir(&self) -> &Path {
            &self.0
        }
        fn read_model_file(&self, relative: &str) -> Option<Vec<u8>> {
            std::fs::read(self.file(relative)?).ok()
        }
        fn model_file_stamp(&self, relative: &str) -> Option<FileStamp> {
            Some(FileStamp::from_metadata(
                &std::fs::metadata(self.file(relative)?).ok()?,
            ))
        }
    }
    Bundle(
        std::path::PathBuf::from(
            std::env::var_os("HER_E5_DIR")
                .expect("set HER_E5_DIR to the pinned local model directory"),
        )
        .canonicalize()
        .unwrap(),
    )
}

#[test]
#[ignore = "requires a staged E5 INT8 bundle and a trusted local CPU ONNX Runtime"]
fn offline_multilingual_e5_cpu_embeddings_are_independent_of_batch_position() {
    let bundle = e5_bundle();
    let model = DenseModel::shared();
    let text = "passage: 日落时分，湖边有一艘小船。".to_string();
    let (_, single) = model
        .encode_batch(&bundle, std::slice::from_ref(&text))
        .expect("the verified E5 CPU model must load from the local bundle");
    assert_eq!(single[0].len(), 1_536);
    let norm = single[0]
        .as_chunks::<4>()
        .0
        .iter()
        .map(|bytes| f32::from_ne_bytes(*bytes).powi(2))
        .sum::<f32>();
    assert!((norm - 1.0).abs() < 1e-5);
    let others = [
        "passage: tree".into(),
        text.clone(),
        "passage: 素描".into(),
        "passage: rain ".repeat(600),
        "passage: yellow".into(),
        text,
    ];
    let (_, vectors) = model.encode_batch(&bundle, &others).unwrap();
    assert!(vectors.iter().all(|v| v.len() == 1_536));
    assert_eq!(single[0], vectors[1]);
    assert_eq!(single[0], vectors[5]);
    assert_ne!(single[0], vectors[0]);
}

#[test]
fn w2_bounded_worker_retains_permit_across_timeout_and_interrupts_batch() {
    use crate::{
        complete_hybrid_from_snapshot, db_incarnation, prepare_sparse_snapshot,
        record_hits_idempotent, rotate_incarnation, BatchEncodeResult, DenseFallbackReason,
        DenseUnavailableReason, MemoryMigrator, RecallConfig, StepOutcome,
    };
    use std::sync::{atomic::AtomicBool, mpsc};
    use std::time::{Duration, Instant};

    let (enter_tx, enter_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let release_rx = Arc::new(std::sync::Mutex::new(release_rx));
    let release_rx_clone = Arc::clone(&release_rx);
    let model = DenseModel::with_loader(move |_| {
        let enter_tx = enter_tx.clone();
        let release_rx = Arc::clone(&release_rx_clone);
        Some(Box::new(move |texts| {
            if texts[0].contains("stall") {
                let _ = enter_tx.send(());
                let _ = release_rx.lock().unwrap().recv();
            }
            Some(vec![vec![1.0; 384]])
        }))
    });
    let resources: Arc<dyn ModelResources> = Arc::new(Absent::default());

    let pending = model
        .try_start_query(
            Arc::clone(&resources),
            "stall".into(),
            Instant::now() + Duration::from_secs(5),
        )
        .unwrap();
    enter_rx
        .recv_timeout(Duration::from_secs(5))
        .expect("worker must enter native encoder");
    assert!(model.is_busy());
    let poll_deadline = Instant::now() + Duration::from_millis(30);
    assert_eq!(
        pending.recv_before(poll_deadline),
        Err(DenseUnavailableReason::DeadlineExceeded)
    );
    // Timeout must NOT release the worker permit while native inference is still running.
    assert!(model.is_busy());
    assert!(matches!(
        model.try_start_query(
            Arc::clone(&resources),
            "concurrent".into(),
            Instant::now() + Duration::from_millis(50)
        ),
        Err(DenseUnavailableReason::Busy)
    ));
    // Batch migration also defers immediately without marking unavailable while busy.
    let stop = AtomicBool::new(false);
    assert_eq!(
        model.encode_batch_interruptible(resources.as_ref(), &["passage: a".into()], &stop),
        BatchEncodeResult::DeferredBusy
    );

    release_tx.send(()).unwrap();
    let deadline = Instant::now() + Duration::from_secs(2);
    while model.is_busy() && Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(5));
    }
    assert!(!model.is_busy());
    let ok_pending = model
        .try_start_query(
            Arc::clone(&resources),
            "recover".into(),
            Instant::now() + Duration::from_secs(1),
        )
        .unwrap();
    assert!(ok_pending
        .recv_before(Instant::now() + Duration::from_secs(1))
        .is_ok());

    // DB incarnation rotation invalidates detached snapshot hybrid completion and hit recording.
    let store = store_with_fact("蓝莓蛋糕配茶");
    let reader = store.for_reader("private:7001");
    let snap = prepare_sparse_snapshot(
        &reader,
        "蓝莓蛋糕配茶",
        5,
        &[],
        &RecallConfig::default(),
        true,
    )
    .unwrap();
    let old_inc = snap.incarnation.clone();
    let new_inc = rotate_incarnation(reader.conn).unwrap();
    assert_ne!(old_inc, new_inc);
    assert_eq!(db_incarnation(reader.conn).unwrap(), new_inc);

    let qvec = unit_embedding();
    let fp = crate::MULTILINGUAL_E5_SMALL.fingerprint();
    assert!(matches!(
        complete_hybrid_from_snapshot(&reader, &snap, &qvec, &fp, 5, &RecallConfig::default(),)
            .unwrap(),
        Err(DenseFallbackReason::SnapshotChanged)
    ));

    // Idempotent hit recording: wrong incarnation refuses, right incarnation applies once only.
    assert!(!record_hits_idempotent(reader.conn, "r-1", Some(&old_inc), &[1]).unwrap());
    assert!(record_hits_idempotent(reader.conn, "r-1", Some(&new_inc), &[1]).unwrap());
    assert!(record_hits_idempotent(reader.conn, "r-1", Some(&new_inc), &[1]).unwrap());
    let hits_count: i64 = reader
        .conn
        .query_row("SELECT hits FROM memory WHERE id = 1", [], |r| r.get(0))
        .unwrap();
    assert_eq!(hits_count, 1);

    // 3-phase migration refuses stale incarnation on publish without overwriting cache.
    let mut mut_migrator = MemoryMigrator::new(reader.conn)
        .unwrap()
        .with_model_resources(Arc::clone(&resources))
        .with_dense_model(Some(&model));
    while !crate::migrate::status_readonly(reader.conn)
        .unwrap()
        .provenance
        .status
        .eq(crate::migrate::STATUS_COMPLETED)
    {
        assert!(matches!(
            mut_migrator.step().unwrap(),
            StepOutcome::Progressed { .. } | StepOutcome::PhaseCompleted { .. }
        ));
    }
    let batch = mut_migrator.select_embedding_batch().unwrap().unwrap();
    let old_inc_batch = batch.incarnation.clone();
    rotate_incarnation(reader.conn).unwrap();
    assert_eq!(
        mut_migrator
            .publish_embedding_batch(&batch, fp, vec![qvec.clone()])
            .unwrap(),
        StepOutcome::IncarnationMismatch
    );
    assert_eq!(
        mut_migrator
            .mark_embeddings_unavailable_for_batch(&batch)
            .unwrap(),
        StepOutcome::IncarnationMismatch
    );
    let fresh_batch = crate::PendingEmbeddingBatch {
        incarnation: db_incarnation(reader.conn).unwrap(),
        recheck: true,
        ..batch.clone()
    };
    assert!(old_inc_batch != fresh_batch.incarnation);
    assert_eq!(
        mut_migrator
            .mark_embeddings_unavailable_for_batch(&fresh_batch)
            .unwrap(),
        StepOutcome::Completed
    );

    // Empty batches (both recheck and initial) must return IncarnationMismatch when incarnation changed.
    let empty_initial = crate::PendingEmbeddingBatch {
        rows: Vec::new(),
        ..batch
    };
    let empty_recheck = crate::PendingEmbeddingBatch {
        recheck: true,
        ..empty_initial.clone()
    };
    assert_eq!(
        mut_migrator
            .publish_embedding_batch(&empty_initial, fp, Vec::new())
            .unwrap(),
        StepOutcome::IncarnationMismatch
    );
    assert_eq!(
        mut_migrator
            .publish_embedding_batch(&empty_recheck, fp, Vec::new())
            .unwrap(),
        StepOutcome::IncarnationMismatch
    );

    // Expired deadline interrupts complete_hybrid_from_snapshot_within with DeadlineExceeded.
    let expired = Instant::now() - Duration::from_millis(1);
    let snap_after =
        prepare_sparse_snapshot(&reader, "alpha", 5, &[], &RecallConfig::default(), false).unwrap();
    assert!(matches!(
        crate::complete_hybrid_from_snapshot_within(
            &reader,
            &snap_after,
            &qvec,
            &fp,
            5,
            &RecallConfig::default(),
            Some(expired),
        )
        .unwrap(),
        Err(DenseFallbackReason::DeadlineExceeded)
    ));
}

#[test]
fn w2_sql_deadline_guard_interrupts_slow_query_and_detects_post_query_expiry() {
    use std::time::{Duration, Instant};

    let conn = Connection::open_in_memory().unwrap();
    assert!(
        crate::SqlDeadlineGuard::arm(&conn, Instant::now() - Duration::from_millis(1)).is_err(),
        "arming an already-expired deadline must fail closed immediately"
    );

    let guard = crate::SqlDeadlineGuard::arm(&conn, Instant::now() + Duration::from_millis(25))
        .expect("future deadline arms");
    let slow = conn.query_row(
        "WITH RECURSIVE cnt(x) AS (SELECT 1 UNION ALL SELECT x+1 FROM cnt WHERE x < 1000 * 1000 * 200) SELECT max(x) FROM cnt",
        [],
        |r| r.get::<_, i64>(0),
    );
    assert!(
        slow.is_err(),
        "long recursive query must be interrupted at SQLite level"
    );
    assert!(guard.finish(), "interrupted guard must report timed out");

    // Fast query completing right after a tiny deadline must still be flagged by finish().
    let tiny = crate::SqlDeadlineGuard::arm(&conn, Instant::now() + Duration::from_millis(5))
        .expect("arm short future deadline");
    std::thread::sleep(Duration::from_millis(12));
    let fast: i64 = conn.query_row("SELECT 42", [], |r| r.get(0)).unwrap();
    assert_eq!(fast, 42);
    assert!(
        tiny.finish(),
        "completion past deadline must report timed out on finish"
    );
}
