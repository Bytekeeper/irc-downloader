//! Local stand-ins for everything the program talks to, so that tests never leave this machine.
use serde_json::Value;
use std::path::PathBuf;
use std::process::Stdio;
use std::sync::{Arc, Mutex};
use std::time::Duration;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};
use tokio::process::{Child, Command};

/// As a reply, this makes the fake IRC server drop the connection.
pub const HANG_UP: &str = "HANG UP";

pub struct FakeServer {
    pub port: u16,
    received: Arc<Mutex<Vec<String>>>,
}

impl FakeServer {
    pub fn count(&self, text: &str) -> usize {
        let received = self.received.lock().unwrap();
        received.iter().filter(|line| line.contains(text)).count()
    }
}

/// Welcomes every client and answers all further lines with `reply`.
pub async fn irc_server(reply: impl Fn(&str) -> Vec<String> + Send + Sync + 'static) -> FakeServer {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let received = Arc::new(Mutex::new(Vec::new()));
    let (reply, log) = (Arc::new(reply), received.clone());
    tokio::spawn(async move {
        while let Ok((stream, _)) = listener.accept().await {
            tokio::spawn(irc_connection(stream, reply.clone(), log.clone()));
        }
    });
    FakeServer { port, received }
}

async fn irc_connection(
    stream: TcpStream,
    reply: Arc<impl Fn(&str) -> Vec<String>>,
    received: Arc<Mutex<Vec<String>>>,
) {
    let (reader, mut writer) = stream.into_split();
    let mut lines = BufReader::new(reader).lines();
    while let Ok(Some(line)) = lines.next_line().await {
        received.lock().unwrap().push(line.clone());
        let replies = if line.starts_with("USER") {
            vec![
                ":irc.fake 001 tester :Welcome".into(),
                ":irc.fake 376 tester :End".into(),
            ]
        } else {
            reply(&line)
        };
        for reply in replies {
            if reply == HANG_UP
                || writer
                    .write_all(format!("{reply}\r\n").as_bytes())
                    .await
                    .is_err()
            {
                return;
            }
        }
    }
}

/// Sends `content` in chunks and waits after each until the receiver has confirmed it.
pub async fn strict_dcc_sender(content: Vec<u8>, pause: Duration) -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let content = content.clone();
            tokio::spawn(async move {
                let mut sent = 0;
                for chunk in content.chunks(content.len() / 8) {
                    stream.write_all(chunk).await?;
                    sent += chunk.len() as u32;
                    while stream.read_u32().await? != sent {}
                    tokio::time::sleep(pause).await;
                }
                std::io::Result::Ok(())
            });
        }
    });
    port
}

pub fn dcc_offer(from: &str, file_name: &str, port: u16, size: usize) -> String {
    format!(
        ":{from}!b@host PRIVMSG tester :\u{1}DCC SEND {file_name} 2130706433 {port} {size}\u{1}"
    )
}

/// Answers every request with `body` and records the requests with their headers.
pub async fn http_server(body: &'static str) -> FakeServer {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let received = Arc::new(Mutex::new(Vec::new()));
    let log = received.clone();
    tokio::spawn(async move {
        while let Ok((mut stream, _)) = listener.accept().await {
            let mut request = Vec::new();
            while !request.ends_with(b"\r\n\r\n") {
                request.push(stream.read_u8().await.unwrap());
            }
            log.lock()
                .unwrap()
                .push(String::from_utf8(request).unwrap());
            let response = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(response.as_bytes()).await.unwrap();
        }
    });
    FakeServer { port, received }
}

/// The real program in its own folder. It is stopped when this is dropped.
pub struct Program {
    pub folder: PathBuf,
    pub child: Child,
    url: String,
}

impl Program {
    /// Servers are named "localhost" and "127.0.0.1", because the program needs different names.
    pub fn start(test_name: &str, web_port: u16, irc_ports: &[u16], extra_config: &str) -> Self {
        let folder = PathBuf::from(env!("CARGO_TARGET_TMPDIR")).join(test_name);
        std::fs::remove_dir_all(&folder).ok();
        std::fs::create_dir_all(&folder).unwrap();
        let mut config = format!(
            "web_port = {web_port}\nport = 0\ndownload_folder = \"downloads\"\npublic_ip = \"127.0.0.1\"\n"
        );
        for (name, port) in ["localhost", "127.0.0.1"].iter().zip(irc_ports) {
            config += &format!(
                "[[servers]]\nchannels = [{{ name = \"#test\", search = true }}]\n\
                 [servers.config]\nserver = \"{name}\"\nport = {port}\nnickname = \"tester\"\nuse_tls = false\n"
            );
        }
        std::fs::write(folder.join("config.toml"), config + extra_config).unwrap();
        let child = Command::new(env!("CARGO_BIN_EXE_irc_downloader"))
            .current_dir(&folder)
            .stdout(Stdio::null())
            .stderr(Stdio::piped())
            .kill_on_drop(true)
            .spawn()
            .unwrap();
        let url = format!("http://127.0.0.1:{web_port}");
        Self { folder, child, url }
    }

    pub async fn text(&self, path: &str) -> Option<String> {
        let response = reqwest::get(format!("{}{path}", self.url)).await.ok()?;
        response.text().await.ok()
    }

    pub async fn json(&self, path: &str) -> Value {
        let text = self.text(path).await.unwrap_or_default();
        serde_json::from_str(&text).unwrap_or_default()
    }

    /// The log page never ends, so this reads only what arrives within a moment.
    pub async fn log(&self) -> String {
        let mut log = String::new();
        let mut response = reqwest::get(format!("{}/events", self.url)).await.unwrap();
        while let Ok(Ok(Some(part))) =
            tokio::time::timeout(Duration::from_millis(300), response.chunk()).await
        {
            log += &String::from_utf8_lossy(&part);
        }
        log
    }

    pub async fn request(&self, nick: &str, file_name: &str) {
        let request = serde_json::json!({
            "server": "localhost", "nick": nick, "fileName": file_name,
            "command": format!("xdcc send {file_name}"),
        });
        let url = format!("{}/download", self.url);
        let response = reqwest::Client::new().post(url).json(&request).send().await;
        assert!(response.unwrap().status().is_success());
    }

    pub async fn send_command(&self, channel: &str, command: &str) -> u16 {
        let request = serde_json::json!({
            "server": "localhost", "channel": channel, "command": command,
        });
        let url = format!("{}/commands", self.url);
        let response = reqwest::Client::new().post(url).json(&request).send().await;
        response.unwrap().status().as_u16()
    }

    pub async fn abort(&self, id: &Value) {
        let url = format!("{}/download/{id}", self.url);
        let response = reqwest::Client::new().delete(url).send().await;
        assert!(response.unwrap().status().is_success());
    }

    pub async fn download(&self, file_name: &str) -> Option<Value> {
        let downloads = self.json("/downloads").await;
        let mut downloads = downloads.as_array()?.iter();
        downloads.find(|d| d["fileName"] == file_name).cloned()
    }
}

pub async fn free_port() -> u16 {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    listener.local_addr().unwrap().port()
}

/// Repeats a check until it holds, and fails the test after 20 seconds.
pub async fn eventually(what: &str, mut check: impl AsyncFnMut() -> bool) {
    for _ in 0..200 {
        if check().await {
            return;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    panic!("Still not true: {what}");
}
