//! konter-relay: the server's Matrix relay (docs/server.md).
//!
//! Two commands, which share a lock so that only one of them works in the
//! clone at a time:
//!
//! - `konter-relay daily`, run by a timer: fetches and builds the books (with
//!   the `daily` command from the config), then leaves the digest in the
//!   outbox. It never talks to Matrix.
//! - `konter-relay run`, a service: posts what's in the outbox to the room,
//!   and hands the owner's replies to Claude in the clone, posting its answers.
//!
//! A conversation with Claude starts on the first reply after a digest, so
//! Claude only runs when the owner answers, and each new digest starts a new
//! conversation.
//!
//! What the relay does goes in its log (`logging`), never what the messages,
//! the digests or the commands it runs said: those can quote the books.

// Everything is said through the log, which goes to stderr too.
#![warn(clippy::print_stderr)]

mod logging;

use std::fs::File;
use std::io::{Read as _, Write as _};
use std::net::{TcpStream, ToSocketAddrs as _};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitCode, Stdio};
use std::time::{Duration, Instant};

use anyhow::{Context, Result, anyhow};
use clap::{Parser, Subcommand};
use konter_repo::fetch::{expand_home, write_private};
use matrix_sdk::authentication::matrix::MatrixSession;
use matrix_sdk::config::SyncSettings;
use matrix_sdk::ruma::events::room::member::StrippedRoomMemberEvent;
use matrix_sdk::ruma::events::room::message::{MessageType, OriginalSyncRoomMessageEvent, RoomMessageEventContent};
use matrix_sdk::ruma::{OwnedRoomId, OwnedUserId};
use matrix_sdk::{Client, Room};
use serde::de::DeserializeOwned;
use serde::{Deserialize, Serialize};
use tokio::sync::mpsc;
use tracing::{Instrument as _, Span, error, info, info_span, warn};

#[derive(Parser)]
#[command(version, about = "Posts konter's daily digest to Matrix and hands replies to Claude")]
struct Cli {
    /// The config file (default: relay.toml in konter's config folder).
    #[arg(long, global = true)]
    config: Option<PathBuf>,
    #[command(subcommand)]
    command: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Fetch and build the books, then leave the digest in the outbox for `run` to post.
    Daily,
    /// Stay connected: post the outbox, and answer the owner's messages through Claude.
    Run,
}

/// `relay.toml`.
#[derive(Debug, Deserialize)]
#[serde(deny_unknown_fields)]
struct Config {
    /// The bot's homeserver, e.g. `https://matrix.example.org`.
    homeserver: String,
    /// The bot's Matrix ID.
    user: OwnedUserId,
    /// The bot's password. Only used to log in the first time; the session is
    /// kept in the state folder after that, so it can be removed then.
    password: Option<String>,
    /// The one person the bot listens to.
    owner: OwnedUserId,
    /// The room it posts in and listens to: an encrypted room with the owner.
    room: OwnedRoomId,
    /// The server's clone of konter, with the books in it.
    clone: PathBuf,
    /// The daily run, in the clone.
    #[serde(default = "default_daily")]
    daily: String,
    /// Prints the digest, in the clone; the relay adds --json for the details.
    #[serde(default = "default_digest")]
    digest: String,
    /// The Claude Code command.
    #[serde(default = "default_claude")]
    claude: String,
    /// What the daily run waits to reach (host:port) before it starts, so a
    /// machine that has just woken up doesn't report a failed fetch. Empty:
    /// don't wait.
    #[serde(default = "default_wait_for")]
    wait_for: Vec<String>,
    /// Where the relay keeps its session, store, outbox, lock and log (default:
    /// $XDG_STATE_HOME/konter-relay, or ~/.local/state/konter-relay).
    state: Option<PathBuf>,
}

fn default_daily() -> String {
    "just pinned more daily".into()
}

fn default_digest() -> String {
    "just pinned more konter digest".into()
}

fn default_claude() -> String {
    "claude".into()
}

fn default_wait_for() -> Vec<String> {
    vec!["api.enablebanking.com:443".into()]
}

impl Config {
    fn load(path: Option<PathBuf>) -> Result<Config> {
        let path = match path {
            Some(path) => path,
            None => konter_repo::fetch::config_dir()?.join("relay.toml"),
        };
        let text = std::fs::read_to_string(&path).with_context(|| format!("reading {}", path.display()))?;
        let mut config: Config = toml::from_str(&text).map_err(|e| {
            // Not toml's own account of it, which shows the line it's about:
            // the file can hold the password, and this is printed.
            let line =
                e.span().and_then(|span| text.get(..span.start)).map_or(0, |before| before.matches('\n').count() + 1);
            anyhow!("parsing {}: line {line}: {}", path.display(), e.message())
        })?;
        config.clone = expand_home(&config.clone);
        config.state = Some(match config.state.take() {
            Some(dir) => expand_home(&dir),
            None => state_home()?.join("konter-relay"),
        });
        Ok(config)
    }

    fn state(&self) -> &Path {
        self.state.as_deref().expect("set by load")
    }

    fn outbox(&self) -> PathBuf {
        self.state().join("outbox")
    }
}

fn state_home() -> Result<PathBuf> {
    if let Some(dir) = std::env::var_os("XDG_STATE_HOME") {
        return Ok(PathBuf::from(dir));
    }
    let home = std::env::var_os("HOME").context("HOME is not set")?;
    Ok(PathBuf::from(home).join(".local/state"))
}

/// A digest waiting in the outbox, and then the one the conversation is about.
#[derive(Debug, Clone, Serialize, Deserialize)]
struct Digest {
    /// When the daily run made it (RFC 3339).
    made: String,
    /// The message to post.
    text: String,
    /// `konter digest --json`, which says which transaction each number is.
    json: Option<serde_json::Value>,
}

/// The conversation with Claude: the digest it's about and Claude's session.
#[derive(Debug, Default, Serialize, Deserialize)]
struct Conversation {
    digest: Option<Digest>,
    /// None until the first reply to the digest.
    session: Option<String>,
}

impl Conversation {
    fn path(config: &Config) -> PathBuf {
        config.state().join("conversation.json")
    }

    fn load(config: &Config) -> Result<Conversation> {
        let path = Conversation::path(config);
        if !path.exists() {
            return Ok(Conversation::default());
        }
        read_json(&path)
    }

    fn save(&self, config: &Config) -> Result<()> {
        write_private(&Conversation::path(config), &serde_json::to_vec_pretty(self)?)
    }
}

/// Held while working in the clone, by the daily run and by Claude.
fn lock(config: &Config) -> Result<File> {
    std::fs::create_dir_all(config.state())?;
    let file = File::create(config.state().join("lock"))?;
    file.lock()?;
    Ok(file)
}

/// Reads a JSON file of the relay's own. They hold secrets or quote the
/// books, and serde's account of what's wrong can quote what it stumbled on,
/// so the error says only where that was.
fn read_json<T: DeserializeOwned>(path: &Path) -> Result<T> {
    let bytes = std::fs::read(path).with_context(|| format!("reading {}", path.display()))?;
    serde_json::from_slice(&bytes)
        .map_err(|e| anyhow!("{} isn't what the relay wrote: line {}, column {}", path.display(), e.line(), e.column()))
}

fn now() -> String {
    jiff::Timestamp::now().to_string()
}

fn main() -> ExitCode {
    let cli = Cli::parse();
    let command = match cli.command {
        Cmd::Daily => "daily",
        Cmd::Run => "run",
    };
    let started = Config::load(cli.config).and_then(|config| {
        logging::start(config.state(), command)?;
        Ok(config)
    });
    let config = match started {
        Ok(config) => config,
        Err(e) => return fail_without_a_log(&e),
    };
    info!(version = env!("CARGO_PKG_VERSION"), "konter-relay {command} starts.");
    let done = match cli.command {
        Cmd::Daily => daily(&config),
        Cmd::Run => tokio::runtime::Runtime::new().map_err(Into::into).and_then(|tokio| tokio.block_on(run(config))),
    };
    match done {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            error!("{e:#}");
            ExitCode::FAILURE
        }
    }
}

#[expect(
    clippy::print_stderr,
    reason = "the config or the log's folder is what failed, so there is no log to say it in"
)]
fn fail_without_a_log(error: &anyhow::Error) -> ExitCode {
    eprintln!("error: {error:#}");
    ExitCode::FAILURE
}

/// A shell command in the clone: whether it succeeded, stdout, and stderr.
/// The log gets how it went, not what it printed.
fn shell(config: &Config, command: &str) -> Result<(bool, String, String)> {
    let started = Instant::now();
    let out = Command::new("sh")
        .arg("-c")
        .arg(command)
        .current_dir(&config.clone)
        .stdin(Stdio::null())
        .output()
        .with_context(|| format!("running {command}"))?;
    let seconds = started.elapsed().as_secs();
    if out.status.success() {
        info!(command, seconds, "A command in the clone finished.");
    } else {
        warn!(command, seconds, status = %out.status, "A command in the clone failed.");
    }
    Ok((
        out.status.success(),
        String::from_utf8_lossy(&out.stdout).into_owned(),
        String::from_utf8_lossy(&out.stderr).into_owned(),
    ))
}

fn last_lines(text: &str, n: usize) -> String {
    let lines: Vec<&str> = text.trim_end().lines().collect();
    lines[lines.len().saturating_sub(n)..].join("\n")
}

/// How long the daily run waits for the network before running anyway.
const WAIT_ONLINE: Duration = Duration::from_secs(30 * 60);

/// Wait until every address takes a connection, for at most `limit`. Returns
/// whether they all did.
fn wait_online(addrs: &[String], limit: Duration) -> bool {
    let start = Instant::now();
    let mut said = false;
    loop {
        let offline: Vec<&String> = addrs.iter().filter(|addr| !reachable(addr)).collect();
        if offline.is_empty() {
            return true;
        }
        if start.elapsed() >= limit {
            return false;
        }
        if !said {
            let offline: Vec<&str> = offline.iter().map(|addr| addr.as_str()).collect();
            info!(addresses = offline.join(", "), "Waiting for the network.");
            said = true;
        }
        std::thread::sleep(Duration::from_secs(15));
    }
}

/// Whether `addr` (host:port) resolves and takes a TCP connection.
fn reachable(addr: &str) -> bool {
    addr.to_socket_addrs()
        .map(|mut found| found.any(|addr| TcpStream::connect_timeout(&addr, Duration::from_secs(10)).is_ok()))
        .unwrap_or(false)
}

fn daily(config: &Config) -> Result<()> {
    // Before the lock, so the relay can answer while this waits.
    if !wait_online(&config.wait_for, WAIT_ONLINE) {
        warn!(minutes = WAIT_ONLINE.as_secs() / 60, "Still offline; running anyway.");
    }
    let _lock = lock(config)?;
    let mut text = String::new();
    let (ok, out, err) = shell(config, &config.daily)?;
    if !ok {
        // The fetch's own error; the digest only notices a failing bank once
        // its data is old.
        text.push_str(&format!(
            "The daily run failed (`{}`):\n\n{}\n\n",
            config.daily,
            last_lines(&format!("{out}{err}"), 30)
        ));
    }
    let (ok, digest, err) = shell(config, &config.digest)?;
    if ok {
        text.push_str(&digest);
    } else {
        text.push_str(&format!("`{}` failed:\n\n{}\n", config.digest, last_lines(&err, 30)));
    }
    let (ok, json, _) = shell(config, &format!("{} --json", config.digest))?;
    let json = if ok { serde_json::from_str(&json).ok() } else { None };
    if text.trim().is_empty() {
        info!("Nothing to say today.");
        return Ok(());
    }
    let digest = Digest { made: now(), text: text.trim_end().to_string(), json };
    let path = config.outbox().join(format!("{}.json", digest.made.replace(':', "")));
    write_private(&path, &serde_json::to_vec_pretty(&digest)?)?;
    info!(file = %path.display(), lines = digest.text.lines().count(), "Left the digest in the outbox.");
    Ok(())
}

/// What the service's one worker does, in order.
enum Job {
    /// Post whatever is in the outbox.
    Outbox,
    /// A message from the owner.
    Message(String),
}

async fn run(config: Config) -> Result<()> {
    let client = login(&config).await?;
    // Sync once before listening, so messages from before the start aren't
    // answered again.
    let response = client.sync_once(SyncSettings::default()).await?;
    // An invite from before the start isn't an event any more, so the handler
    // below never sees it.
    for room in client.invited_rooms() {
        if room.room_id() == config.room && room.invite_details().await?.inviter_id == config.owner {
            room.join().await?;
        }
    }
    let (jobs, mut queue) = mpsc::unbounded_channel();

    let owner = config.owner.clone();
    let room_id = config.room.clone();
    let messages = jobs.clone();
    client.add_event_handler(move |event: OriginalSyncRoomMessageEvent, room: Room| {
        let (owner, room_id, messages) = (owner.clone(), room_id.clone(), messages.clone());
        async move {
            if room.room_id() != room_id || event.sender != owner {
                return;
            }
            if let MessageType::Text(text) = event.content.msgtype {
                let _ = messages.send(Job::Message(text.body));
            }
        }
    });
    let owner = config.owner.clone();
    let room_id = config.room.clone();
    client.add_event_handler(move |event: StrippedRoomMemberEvent, room: Room, client: Client| {
        let (owner, room_id) = (owner.clone(), room_id.clone());
        async move {
            let invited_me = client.user_id().is_some_and(|me| event.state_key == me);
            if invited_me
                && event.sender == owner
                && room.room_id() == room_id
                && let Err(e) = room.join().await
            {
                warn!(room = %room_id, error = %e, "Couldn't join the room.");
            }
        }
    });

    let ticker = jobs.clone();
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(Duration::from_secs(60));
        loop {
            interval.tick().await;
            if ticker.send(Job::Outbox).is_err() {
                break;
            }
        }
    });

    let worker_client = client.clone();
    let config = std::sync::Arc::new(config);
    let worker_config = config.clone();
    tokio::spawn(async move {
        while let Some(job) = queue.recv().await {
            if let Err(e) = work(&worker_client, &worker_config, job).await {
                error!(error = format!("{e:#}"), "A job failed.");
                if let Some(room) = worker_client.get_room(&worker_config.room) {
                    let _ = room.send(RoomMessageEventContent::text_plain(format!("Relay error: {e:#}"))).await;
                }
            }
        }
    });

    info!(room = %config.room, owner = %config.owner, "Listening.");
    client.sync(SyncSettings::default().token(response.next_batch)).await?;
    Ok(())
}

async fn work(client: &Client, config: &std::sync::Arc<Config>, job: Job) -> Result<()> {
    let room = client
        .get_room(&config.room)
        .with_context(|| format!("the bot isn't in {}: invite it from {}", config.room, config.owner))?;
    match job {
        Job::Outbox => {
            for path in outbox(config)? {
                let digest: Digest = read_json(&path)?;
                room.send(RoomMessageEventContent::text_plain(&digest.text)).await?;
                info!(made = digest.made, "Posted a digest.");
                // A new digest, a new conversation.
                Conversation { digest: Some(digest), session: None }.save(config)?;
                std::fs::remove_file(&path)?;
            }
        }
        Job::Message(text) => reply(&room, config, text).instrument(info_span!("message")).await?,
    }
    Ok(())
}

/// Hands a message from the owner to Claude, and posts what it answers.
async fn reply(room: &Room, config: &std::sync::Arc<Config>, text: String) -> Result<()> {
    info!(chars = text.chars().count(), "A message from the owner.");
    let started = Instant::now();
    let (worker, span) = (config.clone(), Span::current());
    let mut answering = tokio::task::spawn_blocking(move || span.in_scope(|| answer(&worker, &text)));
    // A typing notice lasts 4 seconds (matrix-sdk's TYPING_NOTICE_TIMEOUT), so
    // it's sent again until Claude answers: the owner sees the bot typing the
    // whole time. A notice that doesn't go through only costs the indicator.
    let mut typing = tokio::time::interval(Duration::from_secs(2));
    let answer = loop {
        tokio::select! {
            answer = &mut answering => break answer?,
            _ = typing.tick() => {
                if let Err(e) = room.typing_notice(true).await {
                    warn!(error = %e, "Couldn't show the bot as typing.");
                }
            }
        }
    };
    room.typing_notice(false).await?;
    let seconds = started.elapsed().as_secs();
    let answer = match answer {
        Ok(answer) => {
            info!(seconds, chars = answer.chars().count(), "Claude answered.");
            answer
        }
        Err(unanswered) => {
            warn!(seconds, why = unanswered.for_the_log(), "Claude didn't answer.");
            format!("Claude didn't answer: {}", unanswered.for_the_owner())
        }
    };
    room.send(RoomMessageEventContent::text_markdown(answer)).await?;
    Ok(())
}

/// Why Claude gave no answer. What Claude says about it can quote the books,
/// so the owner is told all of it and the log only what kind of thing it was.
#[derive(Debug)]
enum Unanswered {
    /// The relay couldn't run Claude, or keep the conversation.
    Relay(anyhow::Error),
    /// Claude ran but printed no result. `stderr`: the end of what it wrote there.
    NoResult { claude: String, stderr: String },
    /// Claude's own account of an error.
    Claude(String),
}

impl Unanswered {
    fn for_the_owner(&self) -> String {
        match self {
            Unanswered::Relay(e) => format!("{e:#}"),
            Unanswered::NoResult { claude, stderr } => format!("{claude} printed no result: {stderr}"),
            Unanswered::Claude(said) => said.clone(),
        }
    }

    fn for_the_log(&self) -> String {
        match self {
            Unanswered::Relay(e) => format!("{e:#}"),
            Unanswered::NoResult { claude, .. } => format!("{claude} printed no result"),
            Unanswered::Claude(_) => "Claude reported an error".into(),
        }
    }
}

impl From<anyhow::Error> for Unanswered {
    fn from(e: anyhow::Error) -> Unanswered {
        Unanswered::Relay(e)
    }
}

impl From<std::io::Error> for Unanswered {
    fn from(e: std::io::Error) -> Unanswered {
        Unanswered::Relay(e.into())
    }
}

/// The outbox's digests, oldest first.
fn outbox(config: &Config) -> Result<Vec<PathBuf>> {
    let dir = config.outbox();
    if !dir.exists() {
        return Ok(Vec::new());
    }
    let mut paths: Vec<PathBuf> = std::fs::read_dir(&dir)?.map(|e| e.map(|e| e.path())).collect::<Result<_, _>>()?;
    paths.retain(|p| p.extension().is_some_and(|e| e == "json"));
    paths.sort();
    Ok(paths)
}

/// The first message about a digest carries the digest, so that "3" means
/// the third transaction in it.
fn prompt(conversation: &Conversation, message: &str) -> String {
    if conversation.session.is_some() {
        return message.to_string();
    }
    let mut prompt = format!(
        "A message from the owner of the books, sent over Matrix through konter-relay \
         (docs/server.md):\n\n{message}\n"
    );
    match &conversation.digest {
        Some(digest) => {
            prompt.push_str(&format!(
                "\nIt answers the digest posted at {}, if it refers to one:\n\n{}\n",
                digest.made, digest.text
            ));
            if let Some(json) = &digest.json {
                prompt.push_str(&format!(
                    "\nThe digest's details, with the transaction ID behind each number:\n\n{}\n",
                    serde_json::to_string_pretty(json).unwrap_or_default()
                ));
            }
        }
        None => prompt.push_str(
            "\nThere's no digest in this conversation. Answer what the message says: a greeting \
             needs no looking into, a question about the books or the server does.\n",
        ),
    }
    prompt
}

/// Where Claude is and who it's talking to. It goes in the system prompt of
/// every call, resumed ones too, since nothing in the clone says it on its own
/// as plainly: without it, Claude takes the owner to be at the terminal.
const SITUATION: &str = "You are answering a message from the owner of the books, sent over Matrix \
    and passed to you by konter-relay (docs/server.md). Your answer is posted back to the same chat. \
    The owner is not at this machine: they read on their phone, can't see your tool calls, and can't \
    approve anything. So never tell them to run a command, as if they were at the terminal. Anything \
    the server's permissions don't let you run, you can't find out; say so in a line, and that it \
    would take someone logged in to the server. The daily run fetches, builds and pushes the books \
    every morning on its own timer, and the relay posts its digest to this chat when it's done. \
    To see how they're doing: `systemctl --user status`, `systemctl --user list-timers` and \
    `journalctl --user -u`, each followed by one of konter-relay, konter-daily.timer or \
    konter-daily, and any options after that. Run each as a command of its own, without `;`, `&&` \
    or pipes: nothing else is allowed. \
    Answer briefly, for a phone: what you changed, a line each, and what you need from the owner. \
    Leave out what went as expected, such as the books building without new errors or the push \
    going through, and totals or recaps of what's still open that weren't asked for. Say it only \
    when something went wrong. \
    Date a transaction by when it was bought, not when the bank booked it: that's the digest's \
    date, `purchased` in its details and in `konter explain`. Give the booking date only when asked \
    for it, or when there's no purchase date. \
    Transactions marked later are set aside: don't mention them unless the owner asks about them, \
    and leave them out of what's left to map. `konter gaps` counts them in its totals, so for how \
    much is left use `konter unmatched`, which leaves them out: count its transactions and add up \
    the amounts in its `#` lines.";

/// Claude's answer to a message, in the clone, continuing the conversation.
fn answer(config: &Config, message: &str) -> Result<String, Unanswered> {
    let _lock = lock(config)?;
    let mut conversation = Conversation::load(config)?;
    info!(resumed = conversation.session.is_some(), "Asking Claude.");
    let mut command = Command::new(&config.claude);
    command.args(["-p", "--output-format", "json", "--append-system-prompt", SITUATION]);
    if let Some(session) = &conversation.session {
        command.args(["--resume", session]);
    }
    let mut child = command
        .current_dir(&config.clone)
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .with_context(|| format!("starting {}", config.claude))?;
    // Dropped once written, so Claude sees the end of the prompt.
    child.stdin.take().expect("stdin is piped, just above").write_all(prompt(&conversation, message).as_bytes())?;
    let out = child.wait_with_output()?;
    let Ok(result) = serde_json::from_slice::<ClaudeResult>(&out.stdout) else {
        let stderr = last_lines(&String::from_utf8_lossy(&out.stderr), 10);
        return Err(Unanswered::NoResult { claude: config.claude.clone(), stderr });
    };
    if let Some(session) = result.session_id {
        conversation.session = Some(session);
        conversation.save(config)?;
    }
    if result.is_error {
        return Err(Unanswered::Claude(result.result.unwrap_or_else(|| "an error, without a message".into())));
    }
    Ok(result.result.unwrap_or_default())
}

/// What `claude -p --output-format json` prints.
#[derive(Debug, Deserialize)]
struct ClaudeResult {
    #[serde(default)]
    is_error: bool,
    result: Option<String>,
    session_id: Option<String>,
}

/// The bot's login, kept in the state folder with the store's passphrase.
#[derive(Serialize, Deserialize)]
struct Saved {
    passphrase: String,
    session: Option<MatrixSession>,
}

async fn login(config: &Config) -> Result<Client> {
    let path = config.state().join("session.json");
    let mut saved: Saved =
        if path.exists() { read_json(&path)? } else { Saved { passphrase: random_hex()?, session: None } };
    let client = Client::builder()
        .homeserver_url(&config.homeserver)
        .sqlite_store(config.state().join("store"), Some(&saved.passphrase))
        .build()
        .await?;
    match saved.session.clone() {
        Some(session) => client.restore_session(session).await?,
        None => {
            let password = config.password.as_deref().context("no password in relay.toml for the first login")?;
            client
                .matrix_auth()
                .login_username(&config.user, password)
                .initial_device_display_name("konter-relay")
                .await?;
            saved.session = client.matrix_auth().session();
            write_private(&path, &serde_json::to_vec_pretty(&saved)?)?;
            info!(user = %config.user, "Logged in. The password can go from relay.toml now.");
        }
    }
    Ok(client)
}

fn random_hex() -> Result<String> {
    let mut bytes = [0u8; 32];
    File::open("/dev/urandom")?.read_exact(&mut bytes)?;
    Ok(bytes.iter().map(|b| format!("{b:02x}")).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_first_message_carries_the_digest() {
        let digest = Digest {
            made: "2026-11-16T06:00:00Z".into(),
            text: "1. 2026-11-14 Bakery -45.00".into(),
            json: Some(serde_json::json!({"new": [{"n": 1, "id": "abc"}]})),
        };
        let mut conversation = Conversation { digest: Some(digest), session: None };
        let first = prompt(&conversation, "1 is eating out");
        assert!(first.contains("1 is eating out"));
        assert!(first.contains("Bakery"));
        assert!(first.contains("\"abc\""));
        conversation.session = Some("s".into());
        assert_eq!(prompt(&conversation, "and 2 later"), "and 2 later");
    }

    #[test]
    fn config_has_defaults() {
        let config: Config = toml::from_str(
            r#"
            homeserver = "https://matrix.example.org"
            user = "@bot:example.org"
            owner = "@me:example.org"
            room = "!room:example.org"
            clone = "/srv/konter"
            "#,
        )
        .expect("the config parses");
        assert_eq!(config.daily, "just pinned more daily");
        assert_eq!(config.digest, "just pinned more konter digest");
        assert!(config.password.is_none());
        assert_eq!(config.wait_for, ["api.enablebanking.com:443"]);
    }

    #[test]
    fn waits_for_the_network() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("a local port can be listened on");
        let open = listener.local_addr().expect("the listener has an address").to_string();
        assert!(wait_online(std::slice::from_ref(&open), Duration::ZERO));
        assert!(wait_online(&[], Duration::ZERO));
        drop(listener);
        // Nothing listens there now, and a zero limit gives up at once.
        assert!(!wait_online(&[open], Duration::ZERO));
        assert!(!wait_online(&["no-such-host.invalid:443".into()], Duration::ZERO));
    }

    #[test]
    fn the_log_gets_the_kind_of_failure_and_the_owner_what_was_said() {
        let said = "the Bakery transaction of 45.00 doesn't match";
        let claude = Unanswered::Claude(said.into());
        assert_eq!(claude.for_the_owner(), said);
        assert_eq!(claude.for_the_log(), "Claude reported an error");
        let silent = Unanswered::NoResult { claude: "claude".into(), stderr: said.into() };
        assert!(silent.for_the_owner().contains(said));
        assert_eq!(silent.for_the_log(), "claude printed no result");
        // What the relay itself couldn't do quotes nothing, and helps in the log.
        let relay = Unanswered::from(anyhow!("starting claude: not found"));
        assert_eq!(relay.for_the_log(), relay.for_the_owner());
    }

    fn scratch(name: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("konter-relay-{name}-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&dir);
        std::fs::create_dir_all(&dir).expect("the scratch folder is made");
        dir
    }

    #[test]
    fn an_error_in_the_relays_files_doesnt_quote_them() {
        let dir = scratch("json");
        let path = dir.join("conversation.json");
        // A string where the digest should be: serde would quote it.
        std::fs::write(&path, r#"{"digest": "1. 2026-11-14 Bakery -45.00"}"#).expect("the file is written");
        let error = format!("{:#}", read_json::<Conversation>(&path).expect_err("that's no conversation"));
        assert!(error.contains("conversation.json isn't what the relay wrote: line 1"), "{error}");
        assert!(!error.contains("Bakery"), "{error}");
        std::fs::remove_dir_all(&dir).expect("the scratch folder is removed");
    }

    #[test]
    fn an_error_in_the_config_doesnt_show_the_line() {
        let dir = scratch("config");
        let path = dir.join("relay.toml");
        std::fs::write(&path, "homeserver = \"https://matrix.example.org\"\npassword = \"not-so-secret\n")
            .expect("the file is written");
        let error = format!("{:#}", Config::load(Some(path)).expect_err("the string isn't closed"));
        assert!(error.contains("relay.toml: line 2: "), "{error}");
        assert!(!error.contains("not-so-secret"), "{error}");
        std::fs::remove_dir_all(&dir).expect("the scratch folder is removed");
    }

    #[test]
    fn keeps_the_last_lines() {
        assert_eq!(last_lines("a\nb\nc\n", 2), "b\nc");
        assert_eq!(last_lines("a", 5), "a");
    }
}
