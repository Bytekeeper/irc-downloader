use crate::{DownloadId, DownloadItem, DownloadStatus, IrcCase};
use dashmap::DashMap;
use irc::client::{data::Config, Client, ClientStream};
use serde::{Deserialize, Serialize};
use tokio::time::{Duration, Instant};

pub type ServerId = String;

/// Some servers block private messages for about a minute after connecting.
const MESSAGE_WAIT: Duration = Duration::from_secs(70);

#[derive(Serialize, Deserialize)]
pub struct Channel {
    pub name: String,
    pub search: bool,
}

#[derive(Serialize, Deserialize)]
pub struct ServerConfig {
    pub config: Config,
    pub channels: Vec<Channel>,
}

pub struct ServerConnection {
    pub client: Client,
    pub channels: Vec<Channel>,
    pub downloads: DashMap<DownloadId, DownloadItem>,
    pub connected_at: Instant,
}

impl ServerConnection {
    pub async fn new(config: ServerConfig) -> anyhow::Result<(Self, ServerId, ClientStream)> {
        let server = config.config.server.clone().expect("Server URL missing");
        let mut client = Client::from_config(config.config).await?;
        client.identify()?;
        let stream = client.stream()?;
        Ok((
            Self {
                client,
                channels: config.channels,
                downloads: DashMap::new(),
                connected_at: Instant::now(),
            },
            server,
            stream,
        ))
    }

    pub fn join_channels(&self) -> anyhow::Result<()> {
        for channel in self.channels.iter() {
            self.client.send_join(&channel.name)?;
        }
        Ok(())
    }

    pub fn search(&self, query: &str) -> anyhow::Result<()> {
        for channel in self.channels.iter().filter(|c| c.search) {
            self.client
                .send_privmsg(&channel.name, format!("!s {}", query))?;
        }
        Ok(())
    }

    pub fn mark_downloads_delayed(&self) -> Instant {
        let now = Instant::now();
        let until = Some(self.connected_at + MESSAGE_WAIT)
            .filter(|until| *until > now)
            .unwrap_or(now + MESSAGE_WAIT);
        for mut item in self.downloads.iter_mut() {
            if matches!(item.status, DownloadStatus::Requested) {
                item.status = DownloadStatus::Delayed(until);
            }
        }
        until
    }

    pub fn retry_delayed(&self) {
        let now = Instant::now();
        for mut item in self.downloads.iter_mut() {
            if !matches!(item.status, DownloadStatus::Delayed(until) if until <= now) {
                continue;
            }
            log::info!("Retrying download of {}", item.file_name);
            if let Err(error) = self.client.send_privmsg(&item.nick, &item.request_command) {
                log::warn!("Could not request {}: {}", item.file_name, error);
            }
            item.status = DownloadStatus::Requested;
        }
    }

    pub fn handle_sender_gone(&mut self, nick: &str) {
        for mut item in self.downloads.iter_mut() {
            if item.nick.eq_ignore_irc_case(nick) {
                item.status = DownloadStatus::SenderAbsent;
            }
        }
    }

    pub fn abort_download(&self, id: &DownloadId) {
        let download = self.downloads.remove(id);
        if let Some((
            _,
            DownloadItem {
                file_name,
                status: DownloadStatus::Progress(progress),
                ..
            },
        )) = download
        {
            log::info!("Aborted download of {}", file_name);
            progress.abort_handle.abort();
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
            };
            server.downloads.insert(id, item);
        }
        server
    }

    #[tokio::test(start_paused = true)]
    async fn retries_wait_even_long_after_connecting() {
        let server = server_with_downloads(vec![
            ("a", DownloadStatus::Requested),
            ("b", DownloadStatus::Failed("x".into())),
        ])
        .await;
        tokio::time::advance(MESSAGE_WAIT * 2).await;

        let until = server.mark_downloads_delayed();
        assert_eq!(until, Instant::now() + MESSAGE_WAIT);
        server.retry_delayed();
        assert!(matches!(server.downloads.get(&0).unwrap().status, DownloadStatus::Delayed(_)));

        tokio::time::advance(MESSAGE_WAIT).await;
        server.retry_delayed();
        assert!(matches!(server.downloads.get(&0).unwrap().status, DownloadStatus::Requested));
        assert!(matches!(server.downloads.get(&1).unwrap().status, DownloadStatus::Failed(_)));
    }
}
