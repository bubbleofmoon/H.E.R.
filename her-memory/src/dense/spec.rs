use std::time::Duration;

use super::ModelResources;
use base64::{engine::general_purpose::STANDARD, Engine};
use fastembed::{
    AutoDevicePolicy, InitOptionsUserDefined, Pooling, QuantizationMode, TokenizerFiles,
    UserDefinedEmbeddingModel,
};
use sha2::{Digest, Sha256};

/// The embedding contract of one local CPU model. A preset must be selected explicitly.
#[derive(Debug, Clone, PartialEq)]
pub struct DenseModelSpec {
    pub id: &'static str,
    pub directory: &'static str,
    pub revision: &'static str,
    /// In order: graph, tokenizer, config, special tokens map, tokenizer config.
    pub artifacts: [(&'static str, &'static str); 5],
    pub quantization: QuantizationMode,
    pub dimensions: usize,
    pub pooling: Pooling,
    pub normalize: bool,
    pub query_prefix: &'static str,
    pub passage_prefix: &'static str,
    pub passage_chars: usize,
    pub intra_threads: usize,
    pub max_length: usize,
    pub inference_budget: Duration,
    pub max_distance: f64,
}

pub const MULTILINGUAL_E5_SMALL: DenseModelSpec = DenseModelSpec {
    id: "Xenova/multilingual-e5-small",
    directory: "recall/multilingual-e5-small",
    revision: "761b726dd34fb83930e26aab4e9ac3899aa1fa78",
    artifacts: [
        (
            "onnx/model_quantized.onnx",
            "+AEC0/KhIp84fTyBkJmQ2JRVE+NHsOqwSffePG+YwZM=",
        ),
        (
            "tokenizer.json",
            "C0Sp17UcPGJiZkDNoOLC9w/azcJbu9aAODadFOvfTDk=",
        ),
        (
            "config.json",
            "y5lFUohnU0XhpPQRQ41dCtu6X706Z+pPsDwBVDO5lsE=",
        ),
        (
            "special_tokens_map.json",
            "0FSX8dpSxeCVVMDNh0A3oIPh3Buc/UgDTRxxfxr8B6c=",
        ),
        (
            "tokenizer_config.json",
            "oda8hzSm9jXcFYUIvvAA+OLlp1nH2S+YSyyG5f9TQls=",
        ),
    ],
    quantization: QuantizationMode::Dynamic,
    dimensions: 384,
    pooling: Pooling::Mean,
    normalize: true,
    query_prefix: "query: ",
    passage_prefix: "passage: ",
    passage_chars: 2_000,
    intra_threads: 2,
    max_length: 512,
    inference_budget: Duration::from_millis(250),
    // Provisional until the recall promotion gates pass.
    max_distance: 0.18,
};

impl DenseModelSpec {
    pub(crate) fn vector_bytes(&self) -> i64 {
        (self.dimensions * std::mem::size_of::<f32>()) as i64
    }

    /// Stable identity of the bytes in SQLite. Scheduling, ranking and storage location
    /// do not change embeddings. Version the input format and independent INT8 runs here.
    pub fn fingerprint(&self) -> [u8; 32] {
        let mut hash = Sha256::new();
        hash.update(b"her-dense-v1:single-text:subject-lf-content:f32");
        hash.update(1u32.to_ne_bytes());
        for value in [
            self.id,
            self.revision,
            self.query_prefix,
            self.passage_prefix,
        ]
        .into_iter()
        .chain(
            self.artifacts
                .into_iter()
                .flat_map(|(name, digest)| [name, digest]),
        ) {
            hash.update((value.len() as u64).to_le_bytes());
            hash.update(value);
        }
        for limit in [self.dimensions, self.max_length, self.passage_chars] {
            hash.update((limit as u64).to_le_bytes());
        }
        hash.update([
            match self.pooling {
                Pooling::Cls => 0,
                Pooling::Mean => 1,
            },
            u8::from(self.normalize),
            match self.quantization {
                QuantizationMode::None => 0,
                QuantizationMode::Static => 1,
                QuantizationMode::Dynamic => 2,
            },
        ]);
        hash.finalize().into()
    }

    pub(super) fn options(&self) -> InitOptionsUserDefined {
        InitOptionsUserDefined::new()
            .with_auto_device(AutoDevicePolicy::PreferCPU)
            .with_intra_threads(self.intra_threads)
            .with_max_length(self.max_length)
    }

    pub(super) fn path(&self, file: &str) -> String {
        format!("{}/{file}", self.directory)
    }

    pub(super) fn verified_model(
        &self,
        resources: &dyn ModelResources,
    ) -> Option<UserDefinedEmbeddingModel> {
        let metadata = resources.read_model_file(&self.path("revision"))?;
        let revision = std::str::from_utf8(&metadata).ok()?;
        let revision = revision
            .strip_suffix("\r\n")
            .or_else(|| revision.strip_suffix('\n'))
            .unwrap_or(revision);
        if revision != self.revision {
            return None;
        }
        let read = |(name, digest)| {
            let bytes = resources.read_model_file(&self.path(name))?;
            (STANDARD.encode(Sha256::digest(&bytes)) == digest).then_some(bytes)
        };
        let [onnx, tokenizer_file, config_file, special_tokens_map_file, tokenizer_config_file] =
            self.artifacts;
        let tokenizer = TokenizerFiles {
            tokenizer_file: read(tokenizer_file)?,
            config_file: read(config_file)?,
            special_tokens_map_file: read(special_tokens_map_file)?,
            tokenizer_config_file: read(tokenizer_config_file)?,
        };
        Some(
            UserDefinedEmbeddingModel::new(read(onnx)?, tokenizer)
                .with_pooling(self.pooling.clone())
                .with_quantization(self.quantization),
        )
    }

    pub(crate) fn passage(&self, subject: Option<&str>, content: &str) -> String {
        // Bound work before tokenization, including the prefix in the character budget.
        self.passage_prefix
            .chars()
            .chain(subject.unwrap_or("").chars())
            .chain(['\n'])
            .chain(content.chars())
            .take(self.passage_chars)
            .collect()
    }
}
