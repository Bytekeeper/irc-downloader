//! Runs the real program against fake servers on this machine.
mod fakes;

use fakes::*;
use std::time::Duration;
use tokio::io::AsyncReadExt;

fn content() -> Vec<u8> {
    (0..800_000u32).map(|i| i as u8).collect()
}

#[tokio::test]
async fn search_download_and_abort() {
    let size = content().len();
    let fast = strict_dcc_sender(content(), Duration::ZERO).await;
    let slow = strict_dcc_sender(content(), Duration::from_secs(5)).await;
    let irc = irc_server(move |line| match line {
        _ if line.contains("!s some film") => {
            vec![
                ":bot!b@host NOTICE tester : 34x | 001.7G | good.mkv | /msg bot xdcc send #1"
                    .into(),
            ]
        }
        _ if line.ends_with("good.mkv") => vec![
            dcc_offer("stranger", "good.mkv", slow, size),
            dcc_offer("bot", "good.mkv", fast, size),
        ],
        _ if line.ends_with("slow.mkv") => vec![dcc_offer("bot", "slow.mkv", slow, size)],
        _ if line.ends_with("../evil.mkv") => vec![dcc_offer("bot", "../evil.mkv", fast, size)],
        _ => vec![],
    })
    .await;
    let program = Program::start(
        "download",
        free_port().await,
        &[irc.port],
        "finished_folder = \"finished\"\n",
    );
    eventually("channel joined", async || irc.count("JOIN #test") == 1).await;
    eventually("page is up", async || {
        program
            .text("/")
            .await
            .is_some_and(|p| p.contains("<title>"))
    })
    .await;

    let search = program.json("/search?query=some%20film").await;
    let results = &search["results"];
    assert_eq!(results[0]["fileName"], "good.mkv");
    assert_eq!(
        (&results[0]["gets"], &results[0]["size"]),
        (&34.into(), &"1.7G".into())
    );

    program.request("bot", "good.mkv").await;
    eventually("download finished", async || {
        program.download("good.mkv").await.is_none()
    })
    .await;
    let finished = program.folder.join("finished/good.mkv");
    assert!(std::fs::read(&finished).unwrap() == content());
    assert!(!program.folder.join("downloads/good.mkv").exists());

    std::fs::write(&finished, "older file").unwrap();
    program.request("bot", "good.mkv").await;
    eventually("existing file is reported", async || {
        program.download("good.mkv").await.is_some_and(|d| {
            d["status"]["Failed"]
                .as_str()
                .is_some_and(|reason| reason.contains("already exists"))
        })
    })
    .await;
    assert_eq!(std::fs::read(&finished).unwrap(), b"older file");
    assert!(program.folder.join("downloads/good.mkv").exists());

    program.request("bot", "slow.mkv").await;
    eventually("slow download runs", async || {
        program
            .download("slow.mkv")
            .await
            .is_some_and(|d| d["status"]["Progress"].is_object())
    })
    .await;
    program
        .abort(&program.download("slow.mkv").await.unwrap()["id"])
        .await;
    assert_eq!(program.download("slow.mkv").await, None);

    program.request("bot", "../evil.mkv").await;
    eventually("unsafe name refused", async || {
        program
            .download("../evil.mkv")
            .await
            .is_some_and(|d| d["status"]["Failed"].is_string())
    })
    .await;
    assert!(!program.folder.join("evil.mkv").exists());

    let log = program.log().await;
    assert!(log.contains("Welcome") && log.contains("34x"), "{log}");
}

#[tokio::test]
async fn refused_requests_show_the_reason_and_delay_no_others() {
    let irc = irc_server(|line| match line {
        _ if line.ends_with("blocked.mkv") => {
            vec![":irc.fake 531 tester strict :Log in first".into()]
        }
        _ => vec![],
    })
    .await;
    let program = Program::start("refused", free_port().await, &[irc.port], "");
    eventually("channel joined", async || irc.count("JOIN #test") == 1).await;

    program.request("other", "waiting.mkv").await;
    program.request("strict", "blocked.mkv").await;
    eventually("reason shown", async || {
        let download = program.download("blocked.mkv").await;
        download.is_some_and(|d| d["status"]["Delayed"]["reason"] == "Log in first")
    })
    .await;
    assert_eq!(
        program.download("waiting.mkv").await.unwrap()["status"],
        "Requested"
    );
}

#[tokio::test]
async fn search_tells_which_channels_refused_it() {
    let refusing = irc_server(|line| match line {
        _ if line.contains("!s ") => {
            vec![":irc.fake 404 tester #test :You need voice (+v) (#test)".into()]
        }
        _ => vec![],
    })
    .await;
    let silent = irc_server(|_| vec![]).await;
    let ports = [refusing.port, silent.port];
    let program = Program::start("voice", free_port().await, &ports, "");
    eventually("both joined", async || {
        refusing.count("JOIN") == 1 && silent.count("JOIN") == 1
    })
    .await;

    let search = program.json("/search?query=film").await;
    assert_eq!(
        search,
        serde_json::json!({"results": [], "refusals": [
            {"server": "localhost", "channel": "#test", "reason": "You need voice (+v) (#test)"}
        ]})
    );
}

#[tokio::test]
async fn topic_commands_are_sent_only_on_request() {
    let irc = irc_server(|line| match line {
        _ if line.starts_with("JOIN") => {
            vec![":irc.fake 332 tester #test :Welcome ~ !top !search !help".into()]
        }
        _ if line.contains("!top") => vec![
            ":bot!b@host NOTICE tester :1. Some film".into(),
            ":op!b@host TOPIC #test :Now only !latest".into(),
        ],
        _ => vec![],
    })
    .await;
    let program = Program::start("commands", free_port().await, &[irc.port], "");
    let commands = async || program.json("/commands").await[0]["commands"].clone();
    eventually("commands found", async || {
        commands().await == serde_json::json!(["!top", "!help"])
    })
    .await;
    assert_eq!(irc.count("PRIVMSG"), 0);

    assert_eq!(program.send_command("#test", "!other text").await, 404);
    assert_eq!(program.send_command("#elsewhere", "!top").await, 404);
    assert_eq!(program.send_command("#test", "!top").await, 200);
    eventually("new topic used", async || {
        commands().await == serde_json::json!(["!latest"])
    })
    .await;
    assert_eq!(irc.count("PRIVMSG #test"), 1);
    assert_eq!(irc.count("PRIVMSG"), 1);
    assert!(program.log().await.contains("1. Some film"));
}

#[tokio::test]
async fn lost_server_reconnects_while_the_other_keeps_working() {
    let lost = irc_server(|line| match line {
        _ if line.ends_with("hang-up") => vec![HANG_UP.into()],
        _ => vec![],
    })
    .await;
    let other = irc_server(|_| vec![]).await;
    let program = Program::start("reconnect", free_port().await, &[lost.port, other.port], "");
    eventually("both joined", async || {
        lost.count("JOIN") == 1 && other.count("JOIN") == 1
    })
    .await;

    program.request("bot", "hang-up").await;
    eventually("request arrived", async || lost.count("hang-up") == 1).await;
    program.json("/search?query=film").await;
    assert_eq!(other.count("!s film"), 1);
    eventually("joined again", async || lost.count("JOIN") == 2).await;
    assert_eq!(other.count("JOIN"), 1);
}

#[tokio::test]
async fn hot_list_is_shown_without_the_token() {
    let irc = irc_server(|_| vec![]).await;
    let tmdb = http_server(
        r#"{"results": [{"title": "Film", "release_date": "2026-01-01", "popularity": 1, "vote_average": 7, "vote_count": 3}]}"#,
    )
    .await;
    let config = format!(
        "[tmdb]\ntoken = \"secret-token\"\nurl = \"http://127.0.0.1:{}\"\n",
        tmdb.port
    );
    let program = Program::start("hot", free_port().await, &[irc.port], &config);

    eventually("list loaded", async || {
        program.json("/hot").await["cinema"][0]["title"] == "Film"
    })
    .await;
    assert_eq!(tmdb.count("Bearer secret-token"), 6);
    assert_eq!(tmdb.count("page=2"), 3);
    for path in ["/", "/hot"] {
        assert!(!program.text(path).await.unwrap().contains("secret-token"));
    }
}

#[tokio::test]
async fn used_web_port_stops_the_program() {
    let taken = tokio::net::TcpListener::bind("0.0.0.0:0").await.unwrap();
    let port = taken.local_addr().unwrap().port();
    let mut program = Program::start("port", port, &[], "servers = []\n");

    let mut errors = String::new();
    let mut stderr = program.child.stderr.take().unwrap();
    stderr.read_to_string(&mut errors).await.unwrap();
    assert!(!program.child.wait().await.unwrap().success());
    assert!(errors.contains(&format!("web port {port}")), "{errors}");
}
