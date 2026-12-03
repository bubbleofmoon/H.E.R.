use her_voice::server::{CliAction, CliConfig};
use std::process::ExitCode;

#[cfg(feature = "sherpa")]
fn run_with_config(cfg: CliConfig) -> ExitCode {
    use her_voice::server::ServerConfig;
    use std::net::TcpListener;

    let engine =
        match her_voice::sherpa::SherpaEngine::load(&cfg.model_dir, cfg.threads, cfg.max_seconds) {
            Ok(engine) => std::sync::Arc::new(engine),
            Err(err) => {
                eprintln!("[her-voice] model init failed: {err}");
                return ExitCode::from(2);
            }
        };
    let listener = match TcpListener::bind(cfg.listen) {
        Ok(listener) => listener,
        Err(err) => {
            eprintln!("[her-voice] bind failed: {}", err.kind());
            return ExitCode::from(2);
        }
    };
    eprintln!(
        "[her-voice] listening on {} (threads={}, max_seconds={}, max_bytes={}, vad={})",
        cfg.listen,
        cfg.threads,
        cfg.max_seconds,
        cfg.max_bytes,
        engine.has_vad()
    );
    let server_cfg = ServerConfig {
        max_seconds: cfg.max_seconds,
        max_bytes: cfg.max_bytes,
        ..ServerConfig::default()
    };
    if let Err(err) = her_voice::server::run_blocking(listener, server_cfg, engine, None) {
        eprintln!("[her-voice] server stopped: {}", err.kind());
        return ExitCode::from(1);
    }
    ExitCode::SUCCESS
}

#[cfg(not(feature = "sherpa"))]
fn run_with_config(_cfg: CliConfig) -> ExitCode {
    eprintln!(
        "[her-voice] runtime engine not enabled in this build (compile with --features sherpa)"
    );
    ExitCode::from(2)
}

fn main() -> ExitCode {
    let args: Vec<String> = std::env::args().collect();
    match CliConfig::from_args(&args) {
        Ok(CliAction::Help) => {
            println!(
                "Usage: her-voice --listen <loopback_ip:port> --model-dir <dir> [--threads {}] [--max-seconds {}] [--max-bytes {}]",
                her_voice::server::DEFAULT_THREADS,
                her_voice::server::DEFAULT_MAX_SECONDS,
                her_voice::server::DEFAULT_MAX_BYTES,
            );
            ExitCode::SUCCESS
        }
        Ok(CliAction::Run(cfg)) => run_with_config(cfg),
        Err(err) => {
            eprintln!("[her-voice] invalid config: {err}");
            ExitCode::from(2)
        }
    }
}
