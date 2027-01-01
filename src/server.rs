use crate::{retry_requests_later, App, DownloadId, DownloadItem, DownloadStatus, IrcCase};
use dashmap::DashMap;
use futures_util::stream::AbortHandle;
use irc::client::{data::Config, Client, ClientStream};
use irc::proto::{FormattedStringExt, Message};
use lazy_static::lazy_static;
use regex::Regex;
use serde::{Deserialize, Serialize};
use std::collections::BTreeMap;
use std::sync::Arc;
use tokio::sync::mpsc;
use tokio::time::{timeout, Duration, Instant};
use tokio_stream::StreamExt;

pub type ServerId = String;

lazy_static! {
    static ref REX_COMMAND: Regex = Regex::new(r"(?:^|\s)(![A-Za-z]\w*)").expect("Valid regex");
}

/// These do nothing useful without further text, so a button cannot offer them.
const COMMANDS_WITH_TEXT: [&str; 4] = ["!s", "!search", "!request", "!get"];

/// Some servers block private messages for about a minute after connecting.
const MESSAGE_WAIT: Duration = Duration::from_secs(70);
const MAX_REQUEST_RETRIES: u32 = 3;

const FIRST_RECONNECT_DELAY: Duration = Duration::from_secs(5);
const MAX_RECONNECT_DELAY: Duration = Duration::from_secs(300);
const FIRST_JOIN_RETRY_DELAY: Duration = Duration::from_secs(5);
const MAX_JOIN_RETRIES: u32 = 6;
const CONNECT_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Serialize, Deserialize)]
pub struct Channel {
    pub name: String,
    pub search: bool,
    #[serde(skip)]
    pub join_retries: u32,
}

#[derive(Serialize, Deserialize)]
pub struct ServerConfig {
    pub config: Config,
    pub channels: Vec<Channel>,
}

pub struct ServerConnection {
    config: Config,
    pub client: Client,
    pub channels: Vec<Channel>,
    pub downloads: DashMap<DownloadId, DownloadItem>,
    pub connected_at: Instant,
    /// Commands from the topic of each channel, also of channels the server put us into.
    pub commands: BTreeMap<String, Vec<String>>,
}

fn topic_commands(topic: &str) -> Vec<String> {
    let topic = topic.strip_formatting();
    let mut commands = Vec::new();
    for captures in REX_COMMAND.captures_iter(&topic) {
        let command = captures[1].to_ascii_lowercase();
        if !COMMANDS_WITH_TEXT.contains(&command.as_str()) && !commands.contains(&command) {
            commands.push(command);
        }
    }
    commands
}

async fn connect(config: &Config) -> anyhow::Result<(Client, ClientStream)> {
    let mut client = timeout(CONNECT_TIMEOUT, Client::from_config(config.clone())).await??;
    client.identify()?;
    let stream = client.stream()?;
    Ok((client, stream))
}

/// Forwards all messages of one server and reconnects whenever the connection is lost.
pub async fn run(
    app: Arc<App>,
    server_id: ServerId,
    mut stream: ClientStream,
    messages: mpsc::Sender<(ServerId, Message)>,
) {
    let config = app.server(&server_id).config.clone();
    let mut delay = FIRST_RECONNECT_DELAY;
    loop {
        let connected_at = Instant::now();
        loop {
            match stream.next().await {
                Some(Ok(message)) => {
                    if messages.send((server_id.clone(), message)).await.is_err() {
                        return;
                    }
                }
                Some(Err(error)) => {
                    log::warn!("Lost connection to {}: {}", server_id, error);
                    break;
                }
                None => {
                    log::warn!("{} closed the connection", server_id);
                    break;
                }
            }
        }
        drop(stream);
        // A server that accepts and then drops us at once must not reset the delay.
        if connected_at.elapsed() > MAX_RECONNECT_DELAY {
            delay = FIRST_RECONNECT_DELAY;
        }
        stream = loop {
            tokio::time::sleep(delay).await;
            delay = (delay * 2).min(MAX_RECONNECT_DELAY);
            match connect(&config).await {
                Ok((client, stream)) => {
                    let mut server = app
                        .servers
                        .get_mut(&server_id)
                        .expect("Servers are never removed");
                    server.client = client;
                    server.connected_at = Instant::now();
                    break stream;
                }
                Err(error) => log::warn!("Could not reconnect to {}: {}", server_id, error),
            }
        };
        log::info!("Reconnected to {}", server_id);
        // Requests sent just before the connection was lost may never have arrived.
        retry_requests_later(&app, server_id.clone(), None, "The connection was lost");
    }
}

impl ServerConnection {
    pub async fn new(config: ServerConfig) -> anyhow::Result<(Self, ServerId, ClientStream)> {
        let server = config.config.server.clone().expect("Server URL missing");
        let (client, stream) = connect(&config.config).await?;
        Ok((
            Self {
                config: config.config,
                client,
                channels: config.channels,
                downloads: DashMap::new(),
                connected_at: Instant::now(),
                commands: BTreeMap::new(),
            },
            server,
            stream,
        ))
    }

    pub fn set_topic(&mut self, channel: &str, topic: &str) {
        self.commands
            .retain(|name, _| !name.eq_ignore_irc_case(channel));
        let commands = topic_commands(topic);
        if !commands.is_empty() {
            self.commands.insert(channel.to_string(), commands);
        }
    }

    pub fn join_channels(&mut self) {
        self.commands.clear();
        for channel in self.channels.iter_mut() {
            channel.join_retries = 0;
            if let Err(error) = self.client.send_join(&channel.name) {
                log::warn!("Could not join {}: {}", channel.name, error);
            }
        }
    }

    /// Channels for registered users refuse us until NickServ has processed our login.
    pub fn next_join_retry(&mut self, channel: &str) -> Option<Duration> {
        if self.config.nick_password().is_empty() {
            return None;
        }
        let channel = self
            .channels
            .iter_mut()
            .find(|c| c.name.eq_ignore_irc_case(channel))
            .filter(|c| c.join_retries < MAX_JOIN_RETRIES)?;
        let delay = FIRST_JOIN_RETRY_DELAY * 2u32.pow(channel.join_retries);
        channel.join_retries += 1;
        Some(delay)
    }

    /// Returns how many channels were asked.
    pub fn search(&self, query: &str) -> usize {
        let mut asked = 0;
        for channel in self.channels.iter().filter(|c| c.search) {
            let request = format!("!s {}", query);
            match self.client.send_privmsg(&channel.name, request) {
                Ok(()) => asked += 1,
                Err(error) => log::warn!("Could not search in {}: {}", channel.name, error),
            }
        }
        asked
    }

    /// Without a nick, this concerns the requests to all senders.
    pub fn delay_requests(&self, nick: Option<&str>, reason: &str) -> Instant {
        let now = Instant::now();
        let until = Some(self.connected_at + MESSAGE_WAIT)
            .filter(|until| *until > now)
            .unwrap_or(now + MESSAGE_WAIT);
        for mut item in self.downloads.iter_mut() {
            let concerned = nick.is_none_or(|nick| item.nick.eq_ignore_irc_case(nick));
            if !concerned || !matches!(item.status, DownloadStatus::Requested) {
                continue;
            }
            let reason = reason.to_string();
            item.status = if item.retries < MAX_REQUEST_RETRIES {
                DownloadStatus::Delayed { until, reason }
            } else {
                DownloadStatus::Failed(reason)
            };
        }
        until
    }

    pub fn retry_delayed(&self) {
        let now = Instant::now();
        for mut item in self.downloads.iter_mut() {
            if !matches!(item.status, DownloadStatus::Delayed { until, .. } if until <= now) {
                continue;
            }
            log::info!("Retrying download of {}", item.file_name);
            if let Err(error) = self.client.send_privmsg(&item.nick, &item.request_command) {
                log::warn!("Could not request {}: {}", item.file_name, error);
            }
            item.status = DownloadStatus::Requested;
            item.retries += 1;
        }
    }

    pub fn is_downloading(&self, file_name: &str) -> bool {
        self.downloads
            .iter()
            .any(|d| d.file_name == file_name && d.status.abort_handle().is_some())
    }

    pub fn accept_offer(
        &self,
        nick: &str,
        file_name: &str,
        file_in_use: bool,
        abort_handle: AbortHandle,
    ) -> Option<DownloadId> {
        let mut download = self.downloads.iter_mut().find(|d| {
            d.file_name == file_name && d.nick.eq_ignore_irc_case(nick) && d.status.is_waiting()
        })?;
        if file_in_use {
            download.status = DownloadStatus::Failed("This file is already downloading".into());
            return None;
        }
        download.status = DownloadStatus::Connecting(abort_handle);
        Some(download.id)
    }

    pub fn handle_sender_gone(&mut self, nick: &str) {
        for mut item in self.downloads.iter_mut() {
            if item.nick.eq_ignore_irc_case(nick) && item.status.is_waiting() {
                item.status = DownloadStatus::SenderAbsent;
            }
        }
    }

    pub fn abort_download(&self, id: &DownloadId) {
        if let Some((_, download)) = self.downloads.remove(id) {
            if let Some(abort_handle) = download.status.abort_handle() {
                abort_handle.abort();
            }
        }
    }

    pub fn completed(&self, id: &DownloadId) {
        self.downloads.remove(id);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    async fn server_with_downloads(downloads: Vec<(&str, DownloadStatus)>) -> ServerConnection {
        let config = Config {
            nickname: Some("tester".into()),
            server: Some("mock".into()),
            use_mock_connection: true,
            ..Default::default()
        };
        let config = ServerConfig {
            config,
            channels: vec![],
        };
        let (server, server_id, _stream) = ServerConnection::new(config).await.unwrap();
        for (id, (nick, status)) in downloads.into_iter().enumerate() {
            let item = DownloadItem {
                id,
                server: server_id.clone(),
                file_name: "file.mkv".into(),
                nick: nick.into(),
                status,
                request_command: "xdcc send #1".into(),
                retries: 0,
            };
            server.downloads.insert(id, item);
        }
        server
    }

    #[test]
    fn commands_are_found_in_topics() {
        for (topic, commands) in [
            (
                "#XDCC  (Search:ONLINE) ~ !latest !search !request !get !top !topger !help ~ msg an ~! Soon!",
                vec!["!latest", "!top", "!topger", "!help"],
            ),
            (
                "great again!!! | Commands -> \u{3}04!help\u{3}  | not starting? -> !passive | !Help",
                vec!["!help", "!passive"],
            ),
            ("ls!o_o@host 1794243894", vec![]),
        ] {
            assert_eq!(topic_commands(topic), commands);
        }
    }

    #[tokio::test]
    async fn a_new_topic_replaces_the_commands() {
        let mut server = server_with_downloads(vec![]).await;
        server.set_topic("#Test", "!top");
        server.set_topic("#test", "!latest");
        assert_eq!(server.commands["#test"], ["!latest"]);
        server.set_topic("#TEST", "");
        assert!(server.commands.is_empty());
    }

    #[tokio::test]
    async fn join_retries_need_a_login_and_stop_eventually() {
        let mut server = server_with_downloads(vec![]).await;
        server.channels.push(Channel {
            name: "#Test".into(),
            search: false,
            join_retries: 0,
        });
        assert_eq!(server.next_join_retry("#test"), None);

        server.config.nick_password = Some("secret".into());
        assert_eq!(server.next_join_retry("#other"), None);
        let delays: Vec<_> = std::iter::from_fn(|| server.next_join_retry("#test"))
            .map(|delay| delay.as_secs())
            .collect();
        assert_eq!(delays, [5, 10, 20, 40, 80, 160]);

        server.join_channels();
        assert_eq!(
            server.next_join_retry("#test"),
            Some(FIRST_JOIN_RETRY_DELAY)
        );
    }

    #[tokio::test]
    async fn offers_need_the_requested_sender_and_a_free_file() {
        let server = server_with_downloads(vec![
            ("bot[a]", DownloadStatus::Requested),
            ("other", DownloadStatus::Requested),
        ])
        .await;
        let accept = |nick| {
            let in_use = server.is_downloading("file.mkv");
            server.accept_offer(nick, "file.mkv", in_use, AbortHandle::new_pair().0)
        };
        assert_eq!(accept("stranger"), None);
        assert_eq!(accept("BOT{a}"), Some(0));
        assert_eq!(accept("bot[a]"), None);
        assert_eq!(accept("other"), None);
        assert!(server.is_downloading("file.mkv"));
        assert!(matches!(
            server.downloads.get(&1).unwrap().status,
            DownloadStatus::Failed(_)
        ));
    }

    #[tokio::test(start_paused = true)]
    async fn refused_requests_wait_and_finally_fail() {
        let server = server_with_downloads(vec![
            ("bot", DownloadStatus::Requested),
            ("other", DownloadStatus::Requested),
        ])
        .await;
        let status = |id| server.downloads.get(&id).unwrap().status.clone();
        tokio::time::advance(MESSAGE_WAIT * 2).await;

        for _ in 0..MAX_REQUEST_RETRIES {
            let until = server.delay_requests(Some("BOT"), "log in first");
            assert_eq!(until, Instant::now() + MESSAGE_WAIT);
            server.retry_delayed();
            assert!(matches!(status(0), DownloadStatus::Delayed { .. }));

            tokio::time::advance(MESSAGE_WAIT).await;
            server.retry_delayed();
            assert!(matches!(status(0), DownloadStatus::Requested));
        }
        server.delay_requests(Some("bot"), "log in first");
        assert!(matches!(status(0), DownloadStatus::Failed(reason) if reason == "log in first"));
        assert!(matches!(status(1), DownloadStatus::Requested));
    }
}
