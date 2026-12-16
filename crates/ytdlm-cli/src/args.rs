use clap::{ArgAction, Parser, Subcommand, ValueEnum};

#[derive(Debug, Clone, Copy, ValueEnum)]
pub enum SpeedModeArg {
    Auto,
    Ffmpeg,
    Container,
}

#[derive(Debug, Parser)]
#[command(
    name = "ytdlm",
    version = env!("CARGO_PKG_VERSION"),
    disable_version_flag = true,
    about = "Native Rust YouTube SABR/UMP audio streamer and downloader"
)]
pub struct Cli {
    #[command(subcommand)]
    pub command: Option<Commands>,

    /// Target for the implicit download/stream/info command.
    #[arg(value_name = "URL_OR_QUERY")]
    pub target: Option<String>,

    /// Choose audio format: 249, 250, 251, 774, or bestaudio.
    #[arg(
        short = 'f',
        long,
        alias = "itag",
        global = true,
        default_value = "bestaudio"
    )]
    pub format: String,

    /// Output path. Use '-' for standard output.
    #[arg(short = 'o', long, global = true)]
    pub output: Option<String>,

    /// Force anonymous guest playback.
    #[arg(long, global = true, conflicts_with = "no_guest")]
    pub guest: bool,

    /// Disable forced guest mode for formats that support authentication.
    #[arg(long = "no-guest", global = true)]
    pub no_guest: bool,

    /// Seek/start offset in milliseconds.
    #[arg(long, alias = "start-ms", global = true, default_value_t = 0)]
    pub start: u64,

    /// Playback speed from 0.10 to 4.00; comma decimals are accepted.
    #[arg(long, alias = "rate", global = true, default_value = "1.0")]
    pub speed: String,

    /// Speed processing strategy.
    #[arg(long, global = true, value_enum, default_value_t = SpeedModeArg::Auto)]
    pub speed_mode: SpeedModeArg,

    /// Change playback speed without preserving pitch.
    #[arg(long = "no-preserve-pitch", alias = "tape", global = true)]
    pub tape: bool,

    /// Path to the FFmpeg executable used by speed processing.
    #[arg(long = "ffmpeg-path", global = true)]
    pub ffmpeg_path: Option<std::path::PathBuf>,

    /// Loop the current audio stream.
    #[arg(long = "loop", aliases = ["loop-track", "infinite"], global = true)]
    pub loop_track: bool,

    /// Compatibility flag accepted for yt-dlp scripts.
    #[arg(long, global = true)]
    pub no_playlist: bool,

    /// Compatibility flag accepted for yt-dlp scripts.
    #[arg(long = "extract-audio", short = 'x', global = true)]
    pub extract_audio: bool,

    /// Fail instead of falling back when premium 774 audio is unavailable.
    #[arg(long, global = true)]
    pub strict_hq: bool,

    /// Suppress status output.
    #[arg(short = 'q', long, alias = "no-warnings", global = true, action = ArgAction::SetTrue)]
    pub quiet: bool,

    /// Print JSON output for info and search.
    #[arg(short = 'j', long, alias = "dump-json", global = true, action = ArgAction::SetTrue)]
    pub json: bool,

    /// Search result limit.
    #[arg(
        short = 'n',
        long = "limit",
        alias = "max-downloads",
        global = true,
        default_value_t = 5
    )]
    pub limit: usize,

    /// HTTP gateway bind hostname or IP address.
    #[arg(long, env = "YTDLM_HOST", global = true, default_value = "127.0.0.1")]
    pub host: String,

    /// HTTP gateway port.
    #[arg(
        short = 'p',
        long,
        env = "YTDLM_PORT",
        global = true,
        default_value_t = 8787
    )]
    pub port: u16,

    /// Print version and exit.
    #[arg(short = 'v', long = "version", global = true, action = ArgAction::SetTrue)]
    pub show_version: bool,
}

#[derive(Debug, Subcommand)]
pub enum Commands {
    /// Stream live WebM/Opus audio.
    Stream { target: String },
    /// Download a seekable WebM/Opus file.
    Download { target: String },
    /// Resolve and print track metadata.
    Info { target: String },
    /// Search YouTube videos.
    Search { query: Vec<String> },
    /// Start the optional HTTP gateway.
    Serve,
    /// Manage TV Premium device authorization.
    Auth {
        #[command(subcommand)]
        command: Option<AuthCommand>,
    },
}

#[derive(Debug, Clone, Copy, Subcommand)]
pub enum AuthCommand {
    /// Start device-code authorization.
    Login,
    /// Check whether a saved TV token can be used.
    Status,
    /// Remove saved TV authorization.
    #[command(alias = "clear")]
    Logout,
}

pub fn parse_cli() -> Cli {
    Cli::parse()
}
