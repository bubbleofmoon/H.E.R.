//! Link against the same revision's default her_voice rlib. Only the engine is a stand-in.
use her_voice::engine::{EngineError, SttEngine};
use her_voice::server::{parse_loopback_listen, run_blocking, ServerConfig};
use std::{net::TcpListener, process::ExitCode, sync::Arc};

struct RefuseTranscription;

impl SttEngine for RefuseTranscription {
    fn is_ready(&self) -> bool {
        true
    }

    fn transcribe(&self, _: &[f32]) -> Result<String, EngineError> {
        Err(EngineError::NotReady)
    }
}

fn main() -> ExitCode {
    let args: Vec<_> = std::env::args().collect();
    if args.len() != 3 || args[1] != "--listen" {
        return ExitCode::from(2);
    }
    let Ok(addr) = parse_loopback_listen(&args[2]) else {
        return ExitCode::from(2);
    };
    let listener = match TcpListener::bind(addr) {
        Ok(listener) => listener,
        Err(err) => {
            eprintln!("[her-voice] bind failed: {}", err.kind());
            return ExitCode::from(2);
        }
    };
    eprintln!("[voice-fixture] listening on {addr}");
    match run_blocking(
        listener,
        ServerConfig::default(),
        Arc::new(RefuseTranscription),
        None,
    ) {
        Ok(()) => ExitCode::SUCCESS,
        Err(_) => ExitCode::FAILURE,
    }
}
