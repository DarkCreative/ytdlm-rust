use std::process::ExitCode;

use ytdlm_cli::{
    args::parse_cli,
    commands::{run, safe_cli_error},
};
use ytdlm_rs::YtdlmError;

#[tokio::main]
async fn main() -> ExitCode {
    match run(parse_cli()).await {
        Ok(code) => code,
        Err(error) => {
            if let Some(engine_error) = error.downcast_ref::<YtdlmError>() {
                eprintln!("ytdlm: {}", safe_cli_error(engine_error));
            } else {
                eprintln!("ytdlm: {error}");
            }
            ExitCode::FAILURE
        }
    }
}
