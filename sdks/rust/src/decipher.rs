use std::{
    collections::VecDeque,
    fmt,
    net::IpAddr,
    path::{Path, PathBuf},
    sync::{Arc, Mutex, OnceLock},
    time::{Duration, Instant},
};

use futures_util::StreamExt;
use rquickjs::{Context, Exception, Runtime, context::EvalOptions};
use sha2::{Digest, Sha256};
use tokio::{fs, time::timeout};
use url::Url;

use crate::{ClientConfig, Result, YtdlmError, unix_time_ms};

const MAX_PLAYER_BYTES: usize = 16 * 1024 * 1024;
const QUICKJS_MEMORY_LIMIT: usize = 96 * 1024 * 1024;
const QUICKJS_STACK_LIMIT: usize = 1024 * 1024;
const QUICKJS_TIME_LIMIT: Duration = Duration::from_secs(8);
const FALLBACK_SIGNATURE_TIMESTAMP: u32 = 20_732;
const FALLBACK_PLAYER_HASH: &str = "5203c085";
const PLAYER_CONTEXT_TTL: Duration = Duration::from_secs(6 * 60 * 60);
const PLAYER_USER_AGENT: &str = "Mozilla/5.0 (Windows NT 10.0; Win64; x64) AppleWebKit/537.36 (KHTML, like Gecko) Chrome/131.0.0.0 Safari/537.36";

#[derive(Debug, Clone)]
pub struct PlayerContext {
    pub player_js_url: Url,
    pub signature_timestamp: u32,
}

/// A cached YouTube player program. The JavaScript source is intentionally omitted from Debug.
#[derive(Clone)]
pub struct PlayerProgram {
    source: Arc<str>,
    pub signature_timestamp: u32,
    player_hash: String,
    engine: Arc<OnceLock<std::result::Result<Arc<Mutex<QuickJsEngine>>, String>>>,
}

impl fmt::Debug for PlayerProgram {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PlayerProgram")
            .field("signature_timestamp", &self.signature_timestamp)
            .field("player_hash", &self.player_hash)
            .field("source", &"[REDACTED]")
            .finish()
    }
}

/// Fetches and executes YouTube's `base.js` in a resource-limited QuickJS sandbox.
///
/// The supplied client is retained in the constructor signature for SDK consistency; player
/// downloads use a dedicated client with redirects disabled so a player URL cannot redirect the
/// request to an unrelated host.
pub struct PlayerDecipher {
    http: Option<reqwest::Client>,
    config: ClientConfig,
    cache_dir: PathBuf,
    youtube_base_url: Url,
    memory_cache: Arc<Mutex<VecDeque<(String, Arc<PlayerProgram>)>>>,
    cache_miss_lock: Arc<tokio::sync::Mutex<()>>,
    player_context: Arc<tokio::sync::Mutex<Option<(Instant, PlayerContext)>>>,
    player_context_lock: Arc<tokio::sync::Mutex<()>>,
}

impl Clone for PlayerDecipher {
    fn clone(&self) -> Self {
        Self {
            http: self.http.clone(),
            config: self.config.clone(),
            cache_dir: self.cache_dir.clone(),
            youtube_base_url: self.youtube_base_url.clone(),
            memory_cache: Arc::clone(&self.memory_cache),
            cache_miss_lock: Arc::clone(&self.cache_miss_lock),
            player_context: Arc::clone(&self.player_context),
            player_context_lock: Arc::clone(&self.player_context_lock),
        }
    }
}

impl fmt::Debug for PlayerDecipher {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.debug_struct("PlayerDecipher")
            .field("cache_capacity", &self.config.player_cache_capacity)
            .field("cache_dir", &self.cache_dir)
            .finish_non_exhaustive()
    }
}

impl PlayerDecipher {
    pub fn new(_http: reqwest::Client, config: ClientConfig) -> Self {
        crate::ensure_crypto_provider();
        let http = reqwest::Client::builder()
            .timeout(config.request_timeout)
            .redirect(reqwest::redirect::Policy::none())
            .user_agent(PLAYER_USER_AGENT)
            .build()
            .ok();
        let cache_dir = config
            .cache_dir
            .clone()
            .or_else(|| std::env::var_os("YTDLM_CACHE_DIR").map(PathBuf::from))
            .unwrap_or_else(default_player_cache_dir);
        Self {
            http,
            config,
            cache_dir,
            youtube_base_url: Url::parse("https://www.youtube.com/")
                .expect("constant YouTube base URL is valid"),
            memory_cache: Arc::new(Mutex::new(VecDeque::new())),
            cache_miss_lock: Arc::new(tokio::sync::Mutex::new(())),
            player_context: Arc::new(tokio::sync::Mutex::new(None)),
            player_context_lock: Arc::new(tokio::sync::Mutex::new(())),
        }
    }

    pub fn with_cache_dir(mut self, path: impl AsRef<Path>) -> Self {
        self.cache_dir = path.as_ref().to_path_buf();
        self
    }

    pub(crate) fn with_base_url(mut self, base_url: Url) -> Self {
        self.youtube_base_url = base_url;
        self
    }

    pub fn request_timeout(&self) -> Duration {
        self.config.request_timeout
    }

    pub(crate) fn http_client(&self) -> Option<reqwest::Client> {
        self.http.clone()
    }

    /// Discovers or returns the cached YouTube player URL and signature timestamp.
    pub async fn player_context(&self) -> Result<PlayerContext> {
        let started = Instant::now();
        if let Some(context) = self.cached_player_context().await {
            crate::perf_trace(format_args!(
                "player context memory cache {:?}",
                started.elapsed()
            ));
            return Ok(context);
        }
        let _guard = self.player_context_lock.lock().await;
        if let Some(context) = self.cached_player_context().await {
            crate::perf_trace(format_args!(
                "player context concurrent cache {:?}",
                started.elapsed()
            ));
            return Ok(context);
        }

        if let Some((created, context)) = self.cached_player_context_from_disk().await {
            *self.player_context.lock().await = Some((created, context.clone()));
            crate::perf_trace(format_args!(
                "player context disk cache {:?}",
                started.elapsed()
            ));
            return Ok(context);
        }

        let discover_started = Instant::now();
        let player_hash = self
            .discover_player_hash()
            .await
            .unwrap_or_else(|| FALLBACK_PLAYER_HASH.to_owned());
        crate::perf_trace(format_args!(
            "player hash discovery {:?}",
            discover_started.elapsed()
        ));
        let player_path = format!("s/player/{player_hash}/player_ias.vflset/en_US/base.js");
        let player_js_url = self.youtube_base_url.join(&player_path)?;
        let program_started = Instant::now();
        let program = self.cached_player(&player_js_url).await?;
        crate::perf_trace(format_args!(
            "player script load {:?}",
            program_started.elapsed()
        ));
        let context = PlayerContext {
            player_js_url,
            signature_timestamp: program.signature_timestamp,
        };
        self.write_player_context_to_disk(&context).await;
        *self.player_context.lock().await = Some((Instant::now(), context.clone()));
        Ok(context)
    }

    /// Rediscovers YouTube's player and fetches a fresh player program, bypassing both caches.
    pub async fn refresh_player_context(&self) -> Result<PlayerContext> {
        let _guard = self.player_context_lock.lock().await;
        let player_hash = self
            .discover_player_hash()
            .await
            .unwrap_or_else(|| FALLBACK_PLAYER_HASH.to_owned());
        let player_path = format!("s/player/{player_hash}/player_ias.vflset/en_US/base.js");
        let player_js_url = self.youtube_base_url.join(&player_path)?;
        let program = self
            .cached_player_with_refresh(&player_js_url, true)
            .await?;
        let context = PlayerContext {
            player_js_url,
            signature_timestamp: program.signature_timestamp,
        };
        self.write_player_context_to_disk(&context).await;
        *self.player_context.lock().await = Some((Instant::now(), context.clone()));
        Ok(context)
    }

    async fn cached_player_context(&self) -> Option<PlayerContext> {
        let mut cache = self.player_context.lock().await;
        if let Some((created, context)) = cache.as_ref() {
            if created.elapsed() < PLAYER_CONTEXT_TTL {
                return Some(context.clone());
            }
        }
        *cache = None;
        None
    }

    async fn discover_player_hash(&self) -> Option<String> {
        let http = self.http.as_ref()?;
        let endpoint = self.youtube_base_url.join("iframe_api").ok()?;
        let response = tokio::time::timeout(self.config.request_timeout, http.get(endpoint).send())
            .await
            .ok()?
            .ok()?;
        if !response.status().is_success() {
            return None;
        }
        let mut stream = response.bytes_stream();
        let mut bytes = Vec::new();
        while let Some(chunk) = stream.next().await {
            let chunk = chunk.ok()?;
            if bytes.len().saturating_add(chunk.len()) > 1024 * 1024 {
                return None;
            }
            bytes.extend_from_slice(&chunk);
        }
        let text = String::from_utf8(bytes).ok()?;
        static PLAYER_HASH: OnceLock<regex::Regex> = OnceLock::new();
        PLAYER_HASH
            .get_or_init(|| {
                regex::Regex::new(r"player[\\/]+([a-zA-Z0-9_-]{8})[\\/]")
                    .expect("static player hash regex is valid")
            })
            .captures(&text)
            .and_then(|capture| capture.get(1))
            .map(|value| value.as_str().to_owned())
    }

    /// Gets a player program from the bounded memory cache, disk cache, or YouTube.
    pub async fn cached_player(&self, player_url: &Url) -> Result<Arc<PlayerProgram>> {
        self.cached_player_with_refresh(player_url, false).await
    }

    async fn cached_player_with_refresh(
        &self,
        player_url: &Url,
        force_refresh: bool,
    ) -> Result<Arc<PlayerProgram>> {
        validate_player_url(player_url)?;
        let key = player_url.as_str().to_owned();
        if !force_refresh {
            if let Some(program) = self.memory_get(&key) {
                return Ok(program);
            }
        }

        let _cache_miss = self.cache_miss_lock.lock().await;
        if !force_refresh {
            if let Some(program) = self.memory_get(&key) {
                return Ok(program);
            }
        }

        let cache_file = self.disk_cache_path(&key);
        if !force_refresh && let Ok(metadata) = fs::metadata(&cache_file).await {
            let cached_source = if metadata.len() > 0 && metadata.len() <= MAX_PLAYER_BYTES as u64 {
                fs::read(&cache_file)
                    .await
                    .ok()
                    .and_then(|bytes| String::from_utf8(bytes).ok())
            } else {
                None
            };
            if let Some(source) =
                cached_source.filter(|source| player_source_is_valid(source, player_url))
            {
                let program = Arc::new(make_program(source));
                self.memory_insert(key, Arc::clone(&program));
                return Ok(program);
            }
            let _ = fs::remove_file(&cache_file).await;
        }

        let http = self.http.as_ref().ok_or_else(|| {
            YtdlmError::Decipher("could not initialize the restricted player HTTP client".into())
        })?;
        let response = timeout(self.config.request_timeout, async {
            let response = http.get(player_url.clone()).send().await?;
            if !response.status().is_success() {
                return Err(YtdlmError::Decipher(format!(
                    "player JavaScript request returned HTTP {}",
                    response.status().as_u16()
                )));
            }
            if !same_allowed_player_origin(player_url, response.url()) {
                return Err(YtdlmError::Decipher(
                    "player JavaScript request changed to an untrusted origin".into(),
                ));
            }

            let mut stream = response.bytes_stream();
            let mut bytes = Vec::new();
            while let Some(chunk) = stream.next().await {
                let chunk = chunk?;
                if bytes.len().saturating_add(chunk.len()) > MAX_PLAYER_BYTES {
                    return Err(YtdlmError::Decipher(
                        "player JavaScript exceeds the 16 MiB size limit".into(),
                    ));
                }
                bytes.extend_from_slice(&chunk);
            }
            String::from_utf8(bytes)
                .map_err(|_| YtdlmError::Decipher("player JavaScript is not valid UTF-8".into()))
        })
        .await
        .map_err(|_| YtdlmError::Decipher("player JavaScript request timed out".into()))??;

        if !player_source_is_valid(&response, player_url) {
            return Err(YtdlmError::Decipher(
                "player JavaScript is empty or shorter than the expected YouTube player build"
                    .into(),
            ));
        }
        let program = Arc::new(make_program(response));
        if force_refresh {
            let _ = fs::remove_file(&cache_file).await;
        }
        self.write_disk_cache(&cache_file, &program.source).await;
        self.memory_insert(key, Arc::clone(&program));
        Ok(program)
    }

    /// Initializes the player JavaScript engine for operations that need the `n` transform.
    pub(crate) async fn prepare_player_program(&self, player_url: &Url) -> Result<()> {
        let program = self.cached_player(player_url).await?;
        tokio::task::spawn_blocking(move || program.ensure_executable())
            .await
            .map_err(|_| YtdlmError::Decipher("player validation worker failed".into()))?
    }

    /// Applies the player `n` transform to a SABR URL.
    pub async fn decipher_sabr_url(&self, url: &Url, player_js_url: &Url) -> Result<Url> {
        validate_sabr_url(url)?;
        let has_challenge = url.query_pairs().any(|(key, _)| key == "n");
        if !has_challenge {
            return Ok(url.clone());
        }

        let program = self.cached_player(player_js_url).await?;
        let program = Arc::clone(&program);
        let raw_url = url.as_str().to_owned();
        let deciphered = tokio::task::spawn_blocking(move || program.transform(&raw_url))
            .await
            .map_err(|_| YtdlmError::Decipher("player sandbox task failed".into()))??;

        let Some(deciphered) = deciphered else {
            return Ok(url.clone());
        };
        let result = Url::parse(&deciphered)
            .map_err(|_| YtdlmError::Decipher("player returned an invalid URL".into()))?;
        validate_sabr_url(&result)?;
        if result.scheme() != url.scheme()
            || result.host_str() != url.host_str()
            || result.path() != url.path()
            || result.query_pairs().all(|(key, value)| {
                key != "n"
                    || url
                        .query_pairs()
                        .any(|(old_key, old_value)| old_key == "n" && old_value == value)
            })
        {
            return Err(YtdlmError::Decipher(
                "player returned an unexpected SABR URL".into(),
            ));
        }
        let before = url
            .query_pairs()
            .find(|(key, _)| key == "n")
            .map(|(_, value)| value.into_owned());
        let after = result
            .query_pairs()
            .find(|(key, _)| key == "n")
            .map(|(_, value)| value.into_owned());
        if before.is_some() && before == after {
            return Err(YtdlmError::Decipher(
                "player did not change the n challenge".into(),
            ));
        }
        Ok(result)
    }

    /// Discovers the current player context and applies its `n` transform to a SABR URL.
    pub async fn decipher_sabr_url_auto(&self, url: &Url) -> Result<Url> {
        validate_sabr_url(url)?;
        if !url.query_pairs().any(|(key, _)| key == "n") {
            return Ok(url.clone());
        }
        let player = self.player_context().await?;
        self.decipher_sabr_url(url, &player.player_js_url).await
    }

    fn disk_cache_path(&self, key: &str) -> PathBuf {
        let digest = Sha256::digest(key.as_bytes());
        let mut name = String::with_capacity(64 + 3);
        for byte in digest {
            use std::fmt::Write as _;
            let _ = write!(name, "{byte:02x}");
        }
        self.cache_dir.join(format!("{name}.js"))
    }

    fn player_context_disk_cache_path(&self) -> PathBuf {
        self.disk_cache_path(&format!("player-context:{}", self.youtube_base_url))
            .with_extension("context")
    }

    async fn cached_player_context_from_disk(&self) -> Option<(Instant, PlayerContext)> {
        let path = self.player_context_disk_cache_path();
        let contents = fs::read_to_string(&path).await.ok()?;
        let mut lines = contents.lines();
        if lines.next()? != "ytdlm-player-context-v1" {
            return None;
        }
        let created_at = lines.next()?.parse::<u64>().ok()?;
        let signature_timestamp = lines.next()?.parse::<u32>().ok()?;
        let player_js_url = Url::parse(lines.next()?).ok()?;
        let age_ms = unix_time_ms().checked_sub(created_at)?;
        if age_ms > PLAYER_CONTEXT_TTL.as_millis() as u64
            || signature_timestamp == 0
            || validate_player_url(&player_js_url).is_err()
            || !player_js_url.path().starts_with("/s/player/")
            || player_js_url.query().is_some()
        {
            let _ = fs::remove_file(path).await;
            return None;
        }
        let created = Instant::now().checked_sub(Duration::from_millis(age_ms))?;
        Some((
            created,
            PlayerContext {
                player_js_url,
                signature_timestamp,
            },
        ))
    }

    async fn write_player_context_to_disk(&self, context: &PlayerContext) {
        let path = self.player_context_disk_cache_path();
        let contents = format!(
            "ytdlm-player-context-v1\n{}\n{}\n{}\n",
            unix_time_ms(),
            context.signature_timestamp,
            context.player_js_url
        );
        self.write_disk_cache(&path, &contents).await;
    }

    fn memory_get(&self, key: &str) -> Option<Arc<PlayerProgram>> {
        let mut cache = self
            .memory_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        let index = cache.iter().position(|(entry, _)| entry == key)?;
        let item = cache.remove(index)?;
        let program = Arc::clone(&item.1);
        cache.push_front(item);
        Some(program)
    }

    fn memory_insert(&self, key: String, program: Arc<PlayerProgram>) {
        let capacity = self.config.player_cache_capacity;
        if capacity == 0 {
            return;
        }
        let mut cache = self
            .memory_cache
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        cache.retain(|(entry, _)| entry != &key);
        cache.push_front((key, program));
        cache.truncate(capacity);
    }

    async fn write_disk_cache(&self, path: &Path, source: &str) {
        if fs::create_dir_all(&self.cache_dir).await.is_err() {
            return;
        }
        let temp_path = path.with_extension(format!("{}.tmp", uuid::Uuid::new_v4()));
        if fs::write(&temp_path, source.as_bytes()).await.is_ok() {
            if fs::rename(&temp_path, path).await.is_err() && fs::remove_file(path).await.is_ok() {
                let _ = fs::rename(&temp_path, path).await;
            }
        }
        let _ = fs::remove_file(temp_path).await;
    }

    fn guest_visitor_path(&self) -> PathBuf {
        self.cache_dir.join("guest-visitor")
    }

    pub(crate) async fn read_guest_visitor(&self) -> Option<String> {
        use tokio::io::AsyncReadExt;

        let file = fs::File::open(self.guest_visitor_path()).await.ok()?;
        if file
            .metadata()
            .await
            .ok()?
            .modified()
            .ok()?
            .elapsed()
            .ok()?
            >= Duration::from_secs(600)
        {
            return None;
        }
        let mut value = String::new();
        file.take(4097).read_to_string(&mut value).await.ok()?;
        (value.len() <= 4096
            && (value.starts_with("Cgs") || value.starts_with("Cgt"))
            && value.len() > 3
            && value
                .bytes()
                .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-')))
        .then_some(value)
    }

    pub(crate) async fn write_guest_visitor(&self, value: &str) {
        self.write_disk_cache(&self.guest_visitor_path(), value)
            .await;
    }

    pub(crate) async fn invalidate_guest_visitor(&self) {
        let _ = fs::remove_file(self.guest_visitor_path()).await;
    }
}

fn make_program(source: String) -> PlayerProgram {
    let signature_timestamp = source
        .find("signatureTimestamp")
        .and_then(|at| {
            let suffix = &source[at + "signatureTimestamp".len()..];
            let digits_start = suffix.find(|c: char| c.is_ascii_digit())?;
            let digits = suffix[digits_start..]
                .chars()
                .take_while(char::is_ascii_digit)
                .collect::<String>();
            digits.parse().ok()
        })
        .unwrap_or(FALLBACK_SIGNATURE_TIMESTAMP);
    let player_hash = Sha256::digest(source.as_bytes())
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect::<String>();
    PlayerProgram {
        source: Arc::from(source),
        signature_timestamp,
        player_hash,
        engine: Arc::default(),
    }
}

fn default_player_cache_dir() -> PathBuf {
    directories::ProjectDirs::from("org", "yt-dlm", "ytdlm")
        .map(|dirs| dirs.cache_dir().join("players"))
        .unwrap_or_else(|| std::env::temp_dir().join("ytdlm-player-cache"))
}

fn validate_player_url(url: &Url) -> Result<()> {
    let host = url.host_str().unwrap_or_default();
    let secure_youtube = url.scheme() == "https"
        && (host == "youtube.com" || host.ends_with(".youtube.com"))
        && url.port_or_known_default() == Some(443);
    let loopback_fixture = url.scheme() == "http"
        && url
            .host()
            .and_then(|host| match host {
                url::Host::Ipv4(ip) => Some(IpAddr::V4(ip).is_loopback()),
                url::Host::Ipv6(ip) => Some(IpAddr::V6(ip).is_loopback()),
                url::Host::Domain(_) => None,
            })
            .unwrap_or(false);
    if (!secure_youtube && !loopback_fixture)
        || !url.username().is_empty()
        || url.password().is_some()
        || url.fragment().is_some()
    {
        return Err(YtdlmError::Decipher(
            "player URL is outside the allowed YouTube origin".into(),
        ));
    }
    Ok(())
}

fn same_allowed_player_origin(original: &Url, final_url: &Url) -> bool {
    original.scheme() == final_url.scheme()
        && original.host_str() == final_url.host_str()
        && original.port_or_known_default() == final_url.port_or_known_default()
}

fn player_source_is_valid(source: &str, player_url: &Url) -> bool {
    if source.is_empty() || source.len() > MAX_PLAYER_BYTES || source.contains('\0') {
        return false;
    }
    let host = player_url.host_str().unwrap_or_default();
    let is_youtube = host == "youtube.com" || host.ends_with(".youtube.com");
    !is_youtube || source.len() >= 100_000
}

fn validate_sabr_url(url: &Url) -> Result<()> {
    let host = url.host_str().unwrap_or_default();
    if url.scheme() != "https"
        || !(host == "googlevideo.com" || host.ends_with(".googlevideo.com"))
        || !url.username().is_empty()
        || url.password().is_some()
        || url.fragment().is_some()
    {
        return Err(YtdlmError::Decipher(
            "SABR URL is outside the allowed HTTPS googlevideo origin".into(),
        ));
    }
    Ok(())
}

impl PlayerProgram {
    fn ensure_executable(&self) -> Result<()> {
        self.engine
            .get_or_init(|| {
                QuickJsEngine::new(&self.source).map(|engine| Arc::new(Mutex::new(engine)))
            })
            .as_ref()
            .map(|_| ())
            .map_err(|message| YtdlmError::Decipher(message.clone()))
    }

    fn transform(&self, raw_url: &str) -> Result<Option<String>> {
        let cached_engine = self.engine.get_or_init(|| {
            QuickJsEngine::new(&self.source).map(|engine| Arc::new(Mutex::new(engine)))
        });
        let engine = cached_engine
            .as_ref()
            .map_err(|message| YtdlmError::Decipher(message.clone()))?
            .clone();
        let mut engine = engine
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner);
        engine.transform(raw_url)
    }
}

struct QuickJsEngine {
    runtime: Runtime,
    context: Context,
    deadline: Arc<Mutex<Instant>>,
}

impl QuickJsEngine {
    fn new(source: &str) -> std::result::Result<Self, String> {
        let runtime = Runtime::new()
            .map_err(|error| format!("QuickJS runtime initialization failed: {error}"))?;
        runtime.set_memory_limit(QUICKJS_MEMORY_LIMIT);
        runtime.set_max_stack_size(QUICKJS_STACK_LIMIT);
        let deadline = Arc::new(Mutex::new(Instant::now() + QUICKJS_TIME_LIMIT));
        let interrupt_deadline = Arc::clone(&deadline);
        runtime.set_interrupt_handler(Some(Box::new(move || {
            let deadline = interrupt_deadline
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            Instant::now() >= *deadline
        })));
        let context = Context::full(&runtime)
            .map_err(|error| format!("QuickJS context initialization failed: {error}"))?;
        let source = format!("{SANDBOX_BOOTSTRAP}\n{source}");
        // YouTube's player is a classic browser script and relies on non-strict IIFE `this` binding.
        let evaluation = context.with(|ctx| {
            let mut eval_options = EvalOptions::default();
            eval_options.strict = false;
            match ctx.eval_with_options::<(), _>(source, eval_options) {
                Ok(()) => Ok(()),
                Err(error) => {
                    let message = if matches!(error, rquickjs::Error::Exception) {
                        ctx.catch()
                            .into_object()
                            .and_then(Exception::from_object)
                            .and_then(|exception| exception.message())
                            .unwrap_or_else(|| "JavaScript exception without a message".into())
                    } else {
                        error.to_string()
                    };
                    Err(message)
                }
            }
        });
        if let Err(message) = evaluation {
            let transforms_ready = context
                .with(|ctx| {
                    ctx.eval::<bool, _>(
                        "Object.values(globalThis._yt_player||{}).some(fn=>typeof fn==='function'&&fn.prototype&&typeof fn.prototype.set==='function'&&typeof fn.prototype.get==='function')",
                    )
                })
                .unwrap_or(false);
            if !transforms_ready {
                return Err(format!("player JavaScript evaluation failed: {message}"));
            }
        }
        Ok(Self {
            runtime,
            context,
            deadline,
        })
    }

    fn transform(&mut self, raw_url: &str) -> Result<Option<String>> {
        *self
            .deadline
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner) =
            Instant::now() + QUICKJS_TIME_LIMIT;
        let raw_url = serde_json::to_string(raw_url)?;
        let script = format!(
            "(()=>{{\n\
              const raw={raw_url};\n\
              const originalN=new URL(raw).searchParams.get('n');\n\
              const ytp=globalThis._yt_player;\n\
              if(!ytp||typeof ytp!=='object') return null;\n\
              const cached=globalThis.__ytdlmNTransform;\n\
              if(cached&&typeof cached.ctor==='function'&&typeof cached.method==='string'){{\n\
                try{{\n\
                  const instance=new cached.ctor(raw,true);\n\
                  const value=instance[cached.method]();\n\
                  if(typeof value==='string'&&value.startsWith('https://')){{\n\
                    const nextN=new URL(value).searchParams.get('n');\n\
                    if(!originalN||(nextN&&nextN!==originalN)) return value;\n\
                  }}\n\
                }}catch(_){{}}\n\
                globalThis.__ytdlmNTransform=null;\n\
              }}\n\
              for(const fn of Object.values(ytp)){{\n\
                if(typeof fn!=='function'||!fn.prototype||\n\
                   typeof fn.prototype.set!=='function'||typeof fn.prototype.get!=='function') continue;\n\
                try{{\n\
                  const instance=new fn(raw,true);\n\
                  for(const method of Object.getOwnPropertyNames(fn.prototype)){{\n\
                    if(method==='constructor'||typeof instance[method]!=='function'||instance[method].length!==0) continue;\n\
                    try{{\n\
                      const value=instance[method]();\n\
                      if(typeof value==='string'&&value.startsWith('https://')){{\n\
                        const nextN=new URL(value).searchParams.get('n');\n\
                        if(!originalN||(nextN&&nextN!==originalN)){{\n\
                          globalThis.__ytdlmNTransform={{ctor:fn,method}};\n\
                          return value;\n\
                        }}\n\
                      }}\n\
                    }}catch(_){{}}\n\
                  }}\n\
                }}catch(_){{}}\n\
              }}\n\
              return null;\n\
            }})()"
        );
        let result = self
            .context
            .with(|ctx| ctx.eval::<Option<String>, _>(script))
            .map_err(|_| YtdlmError::Decipher("player JavaScript evaluation failed".into()));
        self.runtime.run_gc();
        result
    }
}

#[allow(clippy::needless_raw_string_hashes)]
const SANDBOX_BOOTSTRAP: &str = r#"
(()=>{
  const noop=()=>{};
  const dummy=()=>new Proxy(function(){},{
    get(target,key){
      if(key==='style'||key==='dataset') return {};
      if(key==='classList') return {add:noop,remove:noop,contains:()=>false};
      if(key==='children'||key==='childNodes') return [];
      if(key===Symbol.toStringTag) return 'Element';
      if(key in target) return target[key];
      return (..._args)=>dummy();
    },
    set(target,key,value){target[key]=value;return true;},
    apply(){return dummy();},
    construct(){return dummy();}
  });
  class URLSearchParams {
    constructor(query=''){
      this.items=[];
      for(const part of String(query).replace(/^\?/,'').split('&')){
        if(!part) continue;
        const i=part.indexOf('=');
        const dec=s=>decodeURIComponent(s.replace(/\+/g,' '));
        try{this.items.push([dec(i<0?part:part.slice(0,i)),dec(i<0?'':part.slice(i+1))]);}catch(_){}
      }
    }
    get(key){const item=this.items.find(pair=>pair[0]===String(key));return item?item[1]:null;}
    getAll(key){return this.items.filter(pair=>pair[0]===String(key)).map(pair=>pair[1]);}
    has(key){return this.items.some(pair=>pair[0]===String(key));}
    set(key,value){key=String(key);value=String(value);const i=this.items.findIndex(pair=>pair[0]===key);this.items=this.items.filter(pair=>pair[0]!==key);this.items.splice(i<0?this.items.length:i,0,[key,value]);}
    append(key,value){this.items.push([String(key),String(value)]);}
    delete(key){this.items=this.items.filter(pair=>pair[0]!==String(key));}
    toString(){return this.items.map(([k,v])=>encodeURIComponent(k).replace(/%20/g,'+')+'='+encodeURIComponent(v).replace(/%20/g,'+')).join('&');}
  }
  class URL {
    constructor(value){
      const text=String(value);
      const match=text.match(/^([a-z][a-z0-9+.-]*:)\/\/([^/?#]*)([^?#]*)(?:\?([^#]*))?(#.*)?$/i);
      if(!match) throw new TypeError('Invalid URL');
      this.protocol=match[1].toLowerCase();this.host=match[2];
      this.hostname=this.host.replace(/:\d+$/,'');this.pathname=match[3]||'/';
      this.searchParams=new URLSearchParams(match[4]||'');this.hash=match[5]||'';
    }
    get search(){const query=this.searchParams.toString();return query?'?'+query:'';}
    set search(value){this.searchParams=new URLSearchParams(value);}
    get origin(){return this.protocol+'//'+this.host;}
    toString(){return this.origin+this.pathname+this.search+this.hash;}
  }
  class TextEncoder {
    encode(value=''){
      const binary=unescape(encodeURIComponent(String(value)));
      const bytes=new Uint8Array(binary.length);
      for(let i=0;i<binary.length;i++) bytes[i]=binary.charCodeAt(i);
      return bytes;
    }
    encodeInto(value,destination){
      const bytes=this.encode(value);
      const written=Math.min(bytes.length,destination.length);
      destination.set(bytes.subarray(0,written));
      return {read:String(value).length,written};
    }
  }
  class TextDecoder {
    constructor(_encoding='utf-8',options={}){this.fatal=!!options.fatal;this.ignoreBOM=!!options.ignoreBOM;}
    decode(input=new Uint8Array()){
      const bytes=input instanceof ArrayBuffer?new Uint8Array(input):new Uint8Array(input.buffer||input,input.byteOffset||0,input.byteLength);
      let binary='';for(let i=0;i<bytes.length;i++) binary+=String.fromCharCode(bytes[i]);
      try{return decodeURIComponent(escape(binary));}
      catch(error){if(this.fatal) throw new TypeError('Invalid UTF-8');return binary;}
    }
  }
  const alphabet='ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz0123456789+/';
  const atob=value=>{
    const input=String(value).replace(/[\\t\\n\\f\\r ]/g,'').replace(/=+$/,'');
    if(input.length%4===1) throw new TypeError('Invalid base64');
    let output='',buffer=0,bits=0;
    for(const char of input){const digit=alphabet.indexOf(char);if(digit<0) throw new TypeError('Invalid base64');buffer=(buffer<<6)|digit;bits+=6;if(bits>=8){bits-=8;output+=String.fromCharCode((buffer>>bits)&255);}}
    return output;
  };
  const btoa=value=>{
    const input=String(value);let output='';
    for(let i=0;i<input.length;i+=3){const a=input.charCodeAt(i),hasB=i+1<input.length,hasC=i+2<input.length,b=hasB?input.charCodeAt(i+1):0,c=hasC?input.charCodeAt(i+2):0;
      if(a>255||b>255||c>255) throw new TypeError('Invalid character');
      output+=alphabet[a>>2]+alphabet[((a&3)<<4)|(b>>4)]+(hasB?alphabet[((b&15)<<2)|(c>>6)]:'=')+(hasC?alphabet[c&63]:'=');
    }
    return output;
  };
  const location=new URL('https://www.youtube.com/watch?v=dQw4w9WgXcQ');
  const doc={
    createElement:dummy,createElementNS:dummy,getElementsByTagName:()=>[],
    querySelector:()=>null,querySelectorAll:()=>[],addEventListener:noop,removeEventListener:noop,
    documentElement:dummy(),body:dummy(),head:dummy(),cookie:'',location
  };
  const ytcfg={get:()=>undefined,set:noop,data_:Object.create(null)};
  const sandbox=globalThis;
  Object.assign(sandbox,{
    window:sandbox,self:sandbox,location,navigator:{userAgent:'Mozilla/5.0 (compatible; ytdlm-rs)',mediaCapabilities:{}},
    document:doc,yt:{},_yt_player:{},ytcfg,
    Element:function(){},HTMLElement:function(){},HTMLMediaElement:function(){},HTMLVideoElement:function(){},
    Event:function(){},CustomEvent:function(){},Node:function(){},XMLHttpRequest:function(){},
    fetch:()=>Promise.reject(new Error('network disabled in player sandbox')),
    setTimeout:()=>0,clearTimeout:noop,setInterval:()=>0,clearInterval:noop,
    requestAnimationFrame:()=>0,cancelAnimationFrame:noop,
    performance:{now:()=>Date.now(),mark:noop,measure:noop},screen:{width:1920,height:1080},
    matchMedia:()=>({matches:false,addListener:noop,addEventListener:noop}),CSS:{supports:()=>true},
    URL,URLSearchParams,TextEncoder,TextDecoder,atob,btoa,
    console:{log:noop,warn:noop,error:noop,info:noop}
  });
  for(const ctor of [Element,HTMLElement,HTMLMediaElement,HTMLVideoElement]) ctor.prototype={};
})();
"#;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn validates_only_expected_origins() {
        assert!(
            validate_player_url(&Url::parse("https://www.youtube.com/base.js").unwrap()).is_ok()
        );
        assert!(validate_player_url(&Url::parse("http://127.0.0.1:8080/base.js").unwrap()).is_ok());
        assert!(
            validate_player_url(&Url::parse("https://youtube.com.example.org/base.js").unwrap())
                .is_err()
        );
        assert!(
            validate_sabr_url(
                &Url::parse("https://r1---sn.googlevideo.com/videoplayback").unwrap()
            )
            .is_ok()
        );
        assert!(
            validate_sabr_url(&Url::parse("https://googlevideo.com.evil/videoplayback").unwrap())
                .is_err()
        );
    }

    #[test]
    fn program_debug_hides_javascript() {
        let program = make_program(
            "function secretTransform() { return 'private'; } signatureTimestamp: 1234".into(),
        );
        let debug = format!("{program:?}");
        assert!(debug.contains("1234"));
        assert!(!debug.contains("secretTransform"));
        assert_eq!(program.signature_timestamp, 1234);
    }

    #[test]
    fn executable_validation_keeps_player_exception_detail() {
        let program = make_program("throw new Error('sentinel failure');".into());

        let error = program.ensure_executable().unwrap_err();

        assert!(matches!(
            error,
            YtdlmError::Decipher(message) if message == "player JavaScript evaluation failed: sentinel failure"
        ));
    }

    #[test]
    fn player_script_gets_browser_classic_script_this_binding() {
        let source = r#"
            var _yt_player = {};
            (function(player) {
                var window = this;
                if (!window) throw new Error("classic script this is undefined");
                function Transform(url) { this.url = url; }
                Transform.prototype.set = function() {};
                Transform.prototype.get = function() { return this.url; };
                player.Transform = Transform;
            })(_yt_player);
        "#;

        assert!(QuickJsEngine::new(source).is_ok());
    }

    #[test]
    fn cached_player_transform_skips_method_discovery_on_reuse() {
        let source = r#"
            var _yt_player = {};
            globalThis.__ytdlmCounters = { probes: 0, transforms: 0 };
            function Transform(url) { this.url = url; }
            Transform.prototype.set = function() {};
            Transform.prototype.get = function() {};
            Transform.prototype.probe = function() {
                globalThis.__ytdlmCounters.probes++;
                return this.url;
            };
            Transform.prototype.apply = function() {
                globalThis.__ytdlmCounters.transforms++;
                return this.url.replace('n=old', 'n=new');
            };
            _yt_player.Transform = Transform;
        "#;
        let mut engine = QuickJsEngine::new(source).unwrap();
        let url = "https://r1.googlevideo.com/videoplayback?n=old";

        assert_eq!(
            engine.transform(url).unwrap().as_deref(),
            Some("https://r1.googlevideo.com/videoplayback?n=new")
        );
        assert_eq!(
            engine.transform(url).unwrap().as_deref(),
            Some("https://r1.googlevideo.com/videoplayback?n=new")
        );

        let (probes, transforms) = engine.context.with(|ctx| {
            (
                ctx.eval::<i32, _>("globalThis.__ytdlmCounters.probes")
                    .unwrap(),
                ctx.eval::<i32, _>("globalThis.__ytdlmCounters.transforms")
                    .unwrap(),
            )
        });
        assert_eq!(probes, 1, "the second call should use the cached method");
        assert_eq!(transforms, 2);
    }

    #[tokio::test]
    async fn guest_visitor_cache_replaces_an_existing_file() {
        let cache = tempfile::tempdir().unwrap();
        let decipher = PlayerDecipher::new(reqwest::Client::new(), ClientConfig::default())
            .with_cache_dir(cache.path());

        decipher.write_guest_visitor("Cgsoldvisitor").await;
        decipher.write_guest_visitor("Cgtnewvisitor").await;

        assert_eq!(
            decipher.read_guest_visitor().await.as_deref(),
            Some("Cgtnewvisitor")
        );
    }

    #[tokio::test]
    async fn forced_player_refresh_bypasses_memory_and_disk_caches() {
        use std::sync::atomic::{AtomicUsize, Ordering};

        use axum::{Router, routing::get};

        let requests = Arc::new(AtomicUsize::new(0));
        let request_counter = Arc::clone(&requests);
        let app = Router::new()
            .route("/iframe_api", get(|| async { "player/fresh123/base.js" }))
            .fallback(get(move || {
                let request_counter = Arc::clone(&request_counter);
                async move {
                    let version = request_counter.fetch_add(1, Ordering::Relaxed) + 1;
                    format!("const signatureTimestamp={};", 10_000 + version)
                }
            }));
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            axum::serve(listener, app).await.unwrap();
        });
        let cache = tempfile::tempdir().unwrap();
        let decipher = PlayerDecipher::new(reqwest::Client::new(), ClientConfig::default())
            .with_cache_dir(cache.path())
            .with_base_url(Url::parse(&format!("http://{address}/")).unwrap());

        let first = decipher.player_context().await.unwrap();
        let refreshed = decipher.refresh_player_context().await.unwrap();

        assert_eq!(first.signature_timestamp, 10_001);
        assert_eq!(refreshed.signature_timestamp, 10_002);
        assert_eq!(requests.load(Ordering::Relaxed), 2);

        let reloaded = PlayerDecipher::new(reqwest::Client::new(), ClientConfig::default())
            .with_cache_dir(cache.path())
            .with_base_url(Url::parse(&format!("http://{address}/")).unwrap());
        let persisted = reloaded.player_context().await.unwrap();

        assert_eq!(persisted.signature_timestamp, 10_002);
        assert_eq!(requests.load(Ordering::Relaxed), 2);
        server.abort();
    }
}
