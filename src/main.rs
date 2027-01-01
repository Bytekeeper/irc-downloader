mod dcc;
mod hot;
mod log_entry;
mod server;

use crate::dcc::DccSend;
use crate::hot::{HotLists, TmdbConfig};
use crate::log_entry::{Log, LogEntry};
use crate::server::{ServerConfig, ServerConnection, ServerId};
use anyhow::{bail, Context};
use axum::{
    extract::{Path, Query, State},
    http::StatusCode,
    response::{
        sse::{Event, KeepAlive, Sse},
        Html,
    },
    routing::{delete, get, post},
    Json, Router,
};
use dashmap::{
    mapref::one::{Ref, RefMut},
    DashMap,
};
use futures_util::stream::{AbortHandle, Abortable, Aborted, FuturesUnordered};
use irc::client::prelude::*;
use irc::proto::FormattedStringExt;
use irc::proto::Response::*;
use lazy_static::lazy_static;
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::convert::Infallible;
use std::io::ErrorKind;
use std::net::Ipv4Addr;
use std::num::NonZeroUsize;
use std::path::{Path as FilePath, PathBuf};
use std::sync::{
    atomic::{AtomicUsize, Ordering},
    Arc, Mutex,
};
use tokio::fs;
use tokio::net::TcpListener;
use tokio::sync::mpsc;
use tokio::time::{Duration, Instant};
use tokio_stream::{wrappers::BroadcastStream, StreamExt};

lazy_static! {
    pub static ref REX_SEARCH: Regex = Regex::new(
        r"(?:(?P<gets>\d+)(?i:x)\W*\s\W*)?(?:(?P<size>\d[\d.,]*\s?(?i:[KMGT]i?B?))\W*\s\W*)?(?P<filename>[[:word:][:punct:]]+)\s+(?:.\s+)+(?i)/msg\s+(?P<nick>[^\s]+)\s+(?P<command>xdcc\s+send\s+#?\d+)"
    )
    .expect("Valid regex");
}

#[derive(Deserialize, Serialize)]
pub struct Configuration {
    servers: Vec<ServerConfig>,
    download_folder: PathBuf,
    /// Finished files stay in the download folder if missing.
    finished_folder: Option<PathBuf>,
    port: u16,
    #[serde(default = "default_web_port")]
    web_port: u16,
    /// Looked up online if missing.
    public_ip: Option<Ipv4Addr>,
    tmdb: Option<TmdbConfig>,
}

fn default_web_port() -> u16 {
    4000
}

pub type DownloadId = usize;

#[derive(Serialize, Clone, Debug)]
pub struct DownloadItem {
    pub id: DownloadId,
    pub server: ServerId,
    #[serde(rename = "fileName")]
    pub file_name: String,
    pub nick: String,
    pub status: DownloadStatus,
    #[serde(skip)]
    pub request_command: String,
    #[serde(skip)]
    pub retries: u32,
}

#[derive(Serialize, Clone, Debug)]
pub struct DownloadProgress {
    pub transferred: usize,
    pub file_size: Option<NonZeroUsize>,
    #[serde(skip)]
    pub abort_handle: AbortHandle,
}

#[derive(Serialize, Clone, Debug)]
pub enum DownloadStatus {
    Requested,
    SenderAbsent,
    Delayed {
        #[serde(skip)]
        until: Instant,
        reason: String,
    },
    Progress(DownloadProgress),
    Failed(String),
    Connecting(#[serde(skip)] AbortHandle),
}

impl DownloadStatus {
    /// Only running downloads have one.
    pub fn abort_handle(&self) -> Option<&AbortHandle> {
        match self {
            Self::Connecting(abort_handle) => Some(abort_handle),
            Self::Progress(progress) => Some(&progress.abort_handle),
            _ => None,
        }
    }

    pub fn is_waiting(&self) -> bool {
        matches!(
            self,
            Self::Requested | Self::Delayed { .. } | Self::SenderAbsent
        )
    }
}

#[derive(Deserialize)]
pub struct AbortDownloadRequest {
    pub id: DownloadId,
}

#[derive(Deserialize)]
pub struct DownloadRequest {
    pub server: ServerId,
    #[serde(rename = "fileName")]
    pub file_name: String,
    pub nick: String,
    pub command: String,
}

#[derive(Serialize)]
pub struct ChannelCommands {
    pub server: ServerId,
    pub channel: String,
    pub commands: Vec<String>,
}

#[derive(Deserialize)]
pub struct CommandRequest {
    pub server: ServerId,
    pub channel: String,
    pub command: String,
}

#[derive(Serialize, Default, Clone)]
pub struct SearchResult {
    pub server: ServerId,
    #[serde(rename = "fileName")]
    pub file_name: String,
    pub nick: String,
    pub command: String,
    /// How often the file was downloaded from this sender.
    pub gets: Option<u32>,
    pub size: Option<String>,
}

fn parse_search_result(server: ServerId, notice: &str) -> Option<SearchResult> {
    let captures = REX_SEARCH.captures(notice)?;
    let text = |name| captures.name(name).map(|m| m.as_str().to_string());
    Some(SearchResult {
        server,
        file_name: text("filename")?,
        nick: text("nick")?,
        command: text("command")?,
        gets: text("gets").and_then(|gets| gets.parse().ok()),
        size: text("size").map(|size| without_padding(&size)),
    })
}

/// Some bots pad sizes with zeros, like "001.7G".
fn without_padding(size: &str) -> String {
    let trimmed = size.trim_start_matches('0');
    if trimmed.starts_with(|c: char| c.is_ascii_digit()) {
        trimmed.to_string()
    } else {
        format!("0{trimmed}")
    }
}

#[derive(Serialize, Default, Clone)]
pub struct Search {
    results: Vec<SearchResult>,
    refusals: Vec<Refusal>,
}

/// A channel that did not accept our message, for example because we need voice.
#[derive(Serialize, Clone)]
pub struct Refusal {
    server: ServerId,
    channel: String,
    reason: String,
}

const SEARCH_WAIT: Duration = Duration::from_secs(1);
const MAX_SEARCH_WAIT: Duration = Duration::from_secs(5);

pub struct App {
    search: Mutex<Search>,
    log: Log,
    hot: Mutex<Option<HotLists>>,
    myip: Ipv4Addr,
    servers: DashMap<String, ServerConnection>,
    download_id: AtomicUsize,
}

impl App {
    fn server(&self, server_id: &str) -> Ref<'_, ServerId, ServerConnection> {
        self.servers
            .get(server_id)
            .expect("Servers are never removed")
    }

    fn server_mut(&self, server_id: &str) -> RefMut<'_, ServerId, ServerConnection> {
        self.servers
            .get_mut(server_id)
            .expect("Servers are never removed")
    }

    fn accept_offer(
        &self,
        server_id: &str,
        nick: &str,
        file_name: &str,
        abort_handle: AbortHandle,
    ) -> Option<DownloadId> {
        let file_in_use = self.servers.iter().any(|s| s.is_downloading(file_name));
        self.servers
            .get(server_id)?
            .accept_offer(nick, file_name, file_in_use, abort_handle)
    }

    /// Does nothing if the user has aborted the download in the meantime.
    fn set_status(&self, server_id: &str, id: DownloadId, status: DownloadStatus) {
        if let Some(server) = self.servers.get(server_id) {
            if let Some(mut download) = server.downloads.get_mut(&id) {
                download.status = status;
            }
        }
    }
}

#[tokio::main]
async fn main() -> anyhow::Result<()> {
    simple_logger::init_with_level(log::Level::Info).unwrap();

    let mut configuration: Configuration =
        toml::from_str(std::str::from_utf8(&std::fs::read("config.toml")?)?)?;

    let web_port = configuration.web_port;
    let web_listener = TcpListener::bind((Ipv4Addr::UNSPECIFIED, web_port))
        .await
        .with_context(|| format!("Could not open web port {web_port}"))?;

    let myip = match configuration.public_ip {
        Some(ip) => ip,
        None => reqwest::get("https://api.ipify.org/")
            .await?
            .text()
            .await?
            .parse()
            .expect("Could not retrieve own ip"),
    };
    let servers = DashMap::new();
    let mut streams = Vec::new();
    let mut connections: FuturesUnordered<_> = configuration
        .servers
        .drain(..)
        .map(ServerConnection::new)
        .collect();
    while let Some((server_connection, server_id, stream)) = connections.next().await.transpose()? {
        log::info!("Connected to {}", server_id);
        servers.insert(server_id.clone(), server_connection);
        streams.push((server_id, stream));
    }
    let app_state = Arc::new(App {
        search: Default::default(),
        log: Log::new(),
        hot: Mutex::new(None),
        myip,
        servers,
        download_id: AtomicUsize::new(0),
    });
    tokio::spawn(web_server(web_listener, app_state.clone()));
    if let Some(tmdb) = configuration.tmdb.take() {
        tokio::spawn(hot::run(app_state.clone(), tmdb));
    }

    let (message_sender, mut messages) = mpsc::channel(100);
    for (server_id, stream) in streams {
        tokio::spawn(server::run(
            app_state.clone(),
            server_id,
            stream,
            message_sender.clone(),
        ));
    }
    drop(message_sender);

    while let Some((server_id, message)) = messages.recv().await {
        if let Some(entry) = LogEntry::new(&server_id, &message) {
            app_state.log.add(entry);
        }
        match message.command {
            Command::PRIVMSG(channel, msg) => {
                if !channel.starts_with('#') {
                    eprintln!("GOT {:?}: {:?} - {:?}", message.prefix, channel, msg);
                }
                if let Some(Prefix::Nickname(nick, _, _)) = message.prefix {
                    if let Some((dcc_send, mut receiver)) = DccSend::from_str(&msg) {
                        let (abort_handle, abort_registration) = AbortHandle::new_pair();
                        let Some(download_id) = app_state.accept_offer(
                            &server_id,
                            &nick,
                            &dcc_send.file_name,
                            abort_handle.clone(),
                        ) else {
                            log::warn!("Ignored offer of {} from {}", dcc_send.file_name, nick);
                            continue;
                        };
                        let app_state = app_state.clone();
                        let download_folder = configuration.download_folder.clone();
                        let finished_folder = configuration.finished_folder.clone();
                        tokio::spawn(async move {
                            let sender = app_state.server(&server_id).client.sender();
                            let download = dcc_send.download(
                                sender,
                                nick,
                                app_state.myip,
                                configuration.port,
                                &download_folder,
                            );
                            let download = Abortable::new(download, abort_registration);
                            tokio::pin!(download);
                            loop {
                                tokio::select! {
                                    result = &mut download => {
                                        match result {
                                            Err(Aborted) => log::info!("Aborted {}", dcc_send.file_name),
                                            Ok(Err(error)) => {
                                                log::warn!("Download of {} failed: {}", dcc_send.file_name, error);
                                                app_state.set_status(&server_id, download_id, DownloadStatus::Failed(error.to_string()));
                                            }
                                            Ok(Ok(())) => {
                                                let moved = match &finished_folder {
                                                    Some(folder) => move_file(&dcc_send.file_name, &download_folder, folder).await,
                                                    None => Ok(()),
                                                };
                                                match moved {
                                                    Ok(()) => app_state.server(&server_id).completed(&download_id),
                                                    Err(error) => {
                                                        log::warn!("Could not move {}: {:#}", dcc_send.file_name, error);
                                                        app_state.set_status(&server_id, download_id, DownloadStatus::Failed(format!("Downloaded, but not moved: {error:#}")));
                                                    }
                                                }
                                            }
                                        }
                                        break;
                                    }
                                    Ok(()) = receiver.changed() => {
                                        let transferred = receiver.borrow().transferred_bytes;
                                        app_state.set_status(&server_id, download_id, DownloadStatus::Progress(DownloadProgress {
                                            transferred,
                                            file_size: dcc_send.file_size.and_then(NonZeroUsize::new),
                                            abort_handle: abort_handle.clone(),
                                        }));
                                    }
                                }
                            }
                        });
                    }
                }
            }
            Command::Response(RPL_WELCOME, _) => {
                eprintln!(
                    "Known servers: {:?}",
                    app_state
                        .servers
                        .iter()
                        .map(|m| m.key().clone())
                        .collect::<Vec<_>>()
                );
                eprintln!("Tried server: {}", server_id);
                app_state.server_mut(&server_id).join_channels();
            }
            Command::Response(RPL_TOPIC, args) => {
                if let [_, channel, topic] = args.as_slice() {
                    app_state.server_mut(&server_id).set_topic(channel, topic);
                }
            }
            Command::TOPIC(channel, topic) => {
                let topic = topic.unwrap_or_default();
                app_state.server_mut(&server_id).set_topic(&channel, &topic);
            }
            Command::NOTICE(_, notice) => {
                let notice = notice.strip_formatting();
                if let Some(result) = parse_search_result(server_id, &notice) {
                    app_state.search.lock().unwrap().results.push(result);
                }
            }
            Command::Response(Response::ERR_NOSUCHNICK, args) => {
                if let Some(nick) = args.get(1) {
                    app_state.server_mut(&server_id).handle_sender_gone(nick);
                }
            }
            Command::Response(Response::ERR_CANNOTSENDTOCHAN, args) => {
                if let [_, channel, .., reason] = args.as_slice() {
                    app_state.search.lock().unwrap().refusals.push(Refusal {
                        server: server_id,
                        channel: channel.clone(),
                        reason: reason.as_str().strip_formatting().to_string(),
                    });
                }
            }
            // The library names 477 after an old standard; today it means "registered users only".
            Command::Response(Response::ERR_NOCHANMODES, args) => {
                if let Some(channel) = args.get(1) {
                    retry_join_later(&app_state, server_id, channel.clone());
                }
            }
            // We may not message this user, for example because we are not logged in yet.
            Command::Raw(code, args) if code == "531" => {
                let nick = args.get(1).filter(|_| args.len() > 2);
                let reason = args.last().map_or("Refused by the server", String::as_str);
                let name = nick.map_or("a user", String::as_str);
                log::warn!("{} refused our request to {}: {}", server_id, name, reason);
                retry_requests_later(&app_state, server_id, nick.map(String::as_str), reason);
            }
            _ => eprintln!("{:?}", message),
        }
    }
    Ok(())
}

async fn move_file(name: &str, from: &FilePath, to: &FilePath) -> anyhow::Result<()> {
    let (source, target) = (from.join(name), to.join(name));
    fs::create_dir_all(to).await?;
    if fs::try_exists(&target).await? {
        bail!("{} already exists", target.display());
    }
    match fs::rename(&source, &target).await {
        Err(error) if error.kind() == ErrorKind::CrossesDevices => {
            // Nobody should mistake a half-copied file for a finished one.
            let partial = to.join(format!("{name}.part"));
            fs::copy(&source, &partial).await?;
            fs::rename(&partial, &target).await?;
            fs::remove_file(&source).await?;
        }
        renamed => renamed?,
    }
    Ok(())
}

fn retry_requests_later(
    app_state: &Arc<App>,
    server_id: ServerId,
    nick: Option<&str>,
    reason: &str,
) {
    let app_state = app_state.clone();
    let retry_at = app_state.server(&server_id).delay_requests(nick, reason);
    tokio::spawn(async move {
        tokio::time::sleep_until(retry_at).await;
        app_state.server(&server_id).retry_delayed();
    });
}

fn retry_join_later(app_state: &Arc<App>, server_id: ServerId, channel: String) {
    let retry = app_state.server_mut(&server_id).next_join_retry(&channel);
    let Some(delay) = retry else {
        log::warn!("{} on {} only allows registered users", channel, server_id);
        return;
    };
    log::info!("{} refused us, joining again in {:?}", channel, delay);
    let app_state = app_state.clone();
    tokio::spawn(async move {
        tokio::time::sleep(delay).await;
        if let Err(error) = app_state.server(&server_id).client.send_join(&channel) {
            log::warn!("Could not join {}: {}", channel, error);
        }
    });
}

async fn web_server(listener: TcpListener, app_state: Arc<App>) -> anyhow::Result<()> {
    let blub = Router::new()
        .route("/downloads", get(downloads))
        .route("/download", post(request_download))
        .route("/download/{id}", delete(abort_download))
        .route("/search", get(search))
        .route("/events", get(sse_handler))
        .route("/hot", get(hot_lists))
        .route("/commands", get(channel_commands).post(send_command))
        .route("/", get(|| async { Html(include_str!("index.html")) }))
        .with_state(app_state);
    // .route("/downloads", get
    axum::serve(listener, blub).await?;
    Ok(())
}

async fn abort_download(
    State(state): State<Arc<App>>,
    Path(id): Path<DownloadId>,
) -> Result<(), StatusCode> {
    log::info!("Aborting download {}", id);
    for server in state.servers.iter_mut() {
        server.abort_download(&id);
    }
    Ok(())
}

async fn request_download(
    State(state): State<Arc<App>>,
    request: Json<DownloadRequest>,
) -> Result<(), StatusCode> {
    let DownloadRequest {
        server,
        file_name,
        nick,
        command,
    } = request.0;
    let server_connection = &mut state
        .servers
        .get_mut(&server)
        .ok_or(StatusCode::INTERNAL_SERVER_ERROR)?;
    let id = state.download_id.fetch_add(1, Ordering::SeqCst);

    server_connection.downloads.insert(
        id,
        DownloadItem {
            id,
            server,
            file_name,
            nick: nick.clone(),
            status: DownloadStatus::Requested,
            request_command: command.clone(),
            retries: 0,
        },
    );
    eprintln!("Requesting DL: {} {}", nick, command);
    server_connection
        .client
        .send_privmsg(nick, command)
        .map_err(|_err| StatusCode::INTERNAL_SERVER_ERROR)?;
    Ok(())
}

async fn channel_commands(State(state): State<Arc<App>>) -> Json<Vec<ChannelCommands>> {
    let mut all = Vec::new();
    for server in state.servers.iter() {
        for (channel, commands) in &server.commands {
            all.push(ChannelCommands {
                server: server.key().clone(),
                channel: channel.clone(),
                commands: commands.clone(),
            });
        }
    }
    all.sort_by(|a, b| (&a.server, &a.channel).cmp(&(&b.server, &b.channel)));
    Json(all)
}

/// Sends only commands from the current topic, so that the page cannot post any other text.
async fn send_command(
    State(state): State<Arc<App>>,
    Json(request): Json<CommandRequest>,
) -> Result<(), StatusCode> {
    let server = state
        .servers
        .get(&request.server)
        .ok_or(StatusCode::NOT_FOUND)?;
    server
        .commands
        .get(&request.channel)
        .filter(|commands| commands.contains(&request.command))
        .ok_or(StatusCode::NOT_FOUND)?;
    log::info!("Sending {} to {}", request.command, request.channel);
    server
        .client
        .send_privmsg(&request.channel, &request.command)
        .map_err(|_err| StatusCode::INTERNAL_SERVER_ERROR)
}

async fn hot_lists(State(state): State<Arc<App>>) -> Json<Option<HotLists>> {
    Json(state.hot.lock().unwrap().clone())
}

async fn downloads(State(state): State<Arc<App>>) -> Json<Vec<DownloadItem>> {
    let servers = &state.servers;
    let downloads: Vec<_> = servers
        .iter()
        .flat_map(|s| s.downloads.iter().map(|r| r.clone()).collect::<Vec<_>>())
        .collect();
    Json(downloads)
}

#[derive(serde::Deserialize)]
struct SearchQuery {
    query: String,
}

async fn search(
    State(state): State<Arc<App>>,
    Query(search_query): Query<SearchQuery>,
) -> Json<Search> {
    *state.search.lock().unwrap() = Search::default();
    let asked: usize = state
        .servers
        .iter()
        .map(|server| server.search(&search_query.query))
        .sum();
    let start = Instant::now();
    loop {
        // Nobody tells us when the answers are complete.
        tokio::time::sleep(SEARCH_WAIT).await;
        let search = state.search.lock().unwrap().clone();
        let answered = !search.results.is_empty() || search.refusals.len() >= asked;
        if answered || start.elapsed() >= MAX_SEARCH_WAIT {
            return Json(search);
        }
    }
}

async fn sse_handler(
    State(app_state): State<Arc<App>>,
) -> Sse<impl tokio_stream::Stream<Item = Result<Event, Infallible>>> {
    let (history, live) = app_state.log.subscribe();
    let stream = tokio_stream::iter(history)
        .chain(BroadcastStream::new(live).filter_map(Result::ok))
        .map(|entry| {
            Event::default()
                .event("irc-message")
                .json_data(entry)
                .expect("Could not serialize message")
        })
        .map(Ok);

    Sse::new(stream).keep_alive(KeepAlive::default())
}

#[cfg(test)]
mod test {
    use super::*;
    use irc::proto::FormattedStringExt;

    fn parse(notice: &str) -> (String, String, String, Option<u32>, Option<String>) {
        let r = parse_search_result("server".into(), notice).unwrap();
        (r.file_name, r.nick, r.command, r.gets, r.size)
    }

    #[test]
    fn search_result_with_missing_gets_or_size() {
        for (start, gets, size) in [
            ("", None, None),
            ("12x | ", Some(12), None),
            ("[000.5M] ", None, Some("0.5M".to_string())),
        ] {
            let (file_name, _, _, found_gets, found_size) =
                parse(&format!("{start}300M.2x.mkv | /msg bot xdcc send #1"));
            assert_eq!(file_name, "300M.2x.mkv");
            assert_eq!((found_gets, found_size), (gets, size));
        }
    }

    #[test]
    fn search_result1() {
        let input = "\u{3}00,01\u{2}058\u{3}15\u{2})\u{3}10  10x\u{3}04\u{2} |\u{3}10\u{2} 7.5G\u{3}04\u{2} |\u{3}10\u{2} Something.Something-I-dont-really-know.2022.German.DTS.DL.720p.BluRay.x264-JJ.mkv\u{3}04\u{2} |\u{3}09\u{2} /MSG [AA]-DEMO|EU|S|DOESNOTEXIST XDCC SEND 90 \u{3}04\u{2}|\u{2}\u{3}00 Used: 11.53% 29/15 avg: 1.71TiB/s (113328s ago)\u{3}04 ".strip_formatting();

        assert_eq!(
            parse(&input),
            (
                "Something.Something-I-dont-really-know.2022.German.DTS.DL.720p.BluRay.x264-JJ.mkv"
                    .into(),
                "[AA]-DEMO|EU|S|DOESNOTEXIST".into(),
                "XDCC SEND 90".into(),
                Some(10),
                Some("7.5G".into()),
            )
        );
    }

    #[test]
    fn search_result2() {
        let input = "\u{3}03(\u{3} 0x \u{3}03[\u{3}001.7G\u{3}03]\u{2} I-cant-believe-this.S01E07.1080p.HEVC.x265-noooaa.mkv \u{2}) (\u{3} /msg IDONOTCAREWHATYOURNAMEIS xdcc send #13384 \u{3}03) (\u{3} Used:\u{3}03 1/10 \u{3}Avg: \u{3}991034.62MB/s )".strip_formatting();
        eprintln!("{}", input);

        assert_eq!(
            parse(&input),
            (
                "I-cant-believe-this.S01E07.1080p.HEVC.x265-noooaa.mkv".into(),
                "IDONOTCAREWHATYOURNAMEIS".into(),
                "xdcc send #13384".into(),
                Some(0),
                Some("1.7G".into()),
            )
        );
    }
}

trait IrcCase {
    type Other: ?Sized;

    fn eq_ignore_irc_case(&self, other: &Self::Other) -> bool;
}

impl IrcCase for [u8] {
    type Other = [u8];

    fn eq_ignore_irc_case(&self, other: &Self::Other) -> bool {
        self.len() == other.len()
            && std::iter::zip(self, other).all(|(a, b)| {
                a.eq_ignore_ascii_case(b)
                    || matches!(
                        (a, b),
                        (b'{', b'[')
                            | (b'[', b'{')
                            | (b'}', b']')
                            | (b']', b'}')
                            | (b'\\', b'|')
                            | (b'|', b'\\')
                    )
            })
    }
}

impl IrcCase for String {
    type Other = str;
    fn eq_ignore_irc_case(&self, other: &Self::Other) -> bool {
        self.as_bytes().eq_ignore_irc_case(other.as_bytes())
    }
}

impl IrcCase for str {
    type Other = str;
    fn eq_ignore_irc_case(&self, other: &Self::Other) -> bool {
        self.as_bytes().eq_ignore_irc_case(other.as_bytes())
    }
}
