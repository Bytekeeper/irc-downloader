use irc::proto::{Command, FormattedStringExt, Message, Prefix};
use serde::Serialize;
use std::collections::{BTreeMap, VecDeque};
use std::sync::Mutex;
use tokio::sync::broadcast;

const HISTORY_PER_SECTION: usize = 100;

#[derive(Serialize, Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
#[serde(rename_all = "lowercase")]
pub enum Kind {
    Server,
    Channel,
    User,
}

#[derive(Serialize, Clone)]
pub struct LogEntry {
    pub kind: Kind,
    pub server: String,
    /// The server, channel or user whose section this belongs to.
    pub name: String,
    /// Who wrote it, if the name does not already say so.
    pub nick: Option<String>,
    pub text: String,
}

type SectionKey = (Kind, String, String);

pub struct Log {
    history: Mutex<BTreeMap<SectionKey, VecDeque<LogEntry>>>,
    live: broadcast::Sender<LogEntry>,
}

impl Log {
    pub fn new() -> Self {
        Self {
            history: Default::default(),
            live: broadcast::channel(1000).0,
        }
    }

    pub fn add(&self, entry: LogEntry) {
        let mut history = self.history.lock().unwrap();
        let key = (
            entry.kind,
            entry.server.clone(),
            entry.name.to_ascii_lowercase(),
        );
        let section = history.entry(key).or_default();
        if section.len() == HISTORY_PER_SECTION {
            section.pop_front();
        }
        section.push_back(entry.clone());
        // Sent under the lock, so that no entry is lost or doubled for a new subscriber.
        // Fails only while no page is open.
        self.live.send(entry).ok();
    }

    pub fn subscribe(&self) -> (Vec<LogEntry>, broadcast::Receiver<LogEntry>) {
        let history = self.history.lock().unwrap();
        let entries = history.values().flatten().cloned().collect();
        (entries, self.live.subscribe())
    }
}

impl LogEntry {
    /// Returns nothing for messages that belong to no section.
    pub fn new(server: &str, message: &Message) -> Option<Self> {
        let nick = match &message.prefix {
            Some(Prefix::Nickname(nick, _, _)) => Some(nick.clone()),
            _ => None,
        };
        let (kind, name, nick) = match (&message.command, channel(&message.command), nick) {
            // They do not say which channels they concern.
            (Command::QUIT(_) | Command::NICK(_), _, _) => return None,
            (_, Some(channel), nick) => (Kind::Channel, channel.to_string(), nick),
            (Command::PRIVMSG(..) | Command::NOTICE(..), None, Some(nick)) => {
                (Kind::User, nick, None)
            }
            _ => (Kind::Server, server.to_string(), None),
        };
        Some(Self {
            kind,
            server: server.to_string(),
            name,
            nick,
            text: text(&message.command),
        })
    }
}

fn channel(command: &Command) -> Option<&str> {
    let is_channel = |name: &&str| name.starts_with(['#', '&']);
    match command {
        Command::PRIVMSG(target, _)
        | Command::NOTICE(target, _)
        | Command::JOIN(target, _, _)
        | Command::PART(target, _)
        | Command::KICK(target, _, _)
        | Command::TOPIC(target, _)
        | Command::ChannelMODE(target, _)
        | Command::INVITE(_, target) => Some(target.as_str()).filter(is_channel),
        // The last argument is free text, which may start with "#" by chance.
        Command::Response(_, args) | Command::Raw(_, args) => {
            let (_, names) = args.split_last()?;
            names.iter().map(String::as_str).find(is_channel)
        }
        _ => None,
    }
}

fn text(command: &Command) -> String {
    let text = match command {
        Command::PRIVMSG(_, text) | Command::NOTICE(_, text) => text.clone(),
        // The first argument is always our own nickname.
        Command::Response(_, args) => args.get(1..).unwrap_or_default().join(" "),
        _ => String::from(command),
    };
    text.strip_formatting().trim_matches('\u{1}').to_string()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn entry(line: &str) -> Option<LogEntry> {
        LogEntry::new("server", &format!("{line}\r\n").parse().unwrap())
    }

    #[test]
    fn new_subscribers_get_the_latest_history_then_live_entries() {
        let log = Log::new();
        let add = |line: &str| log.add(entry(line).unwrap());
        add(":bot!b@c NOTICE me :queued");
        add(":a!b@c PRIVMSG #other :hello");
        for i in 0..=HISTORY_PER_SECTION {
            let channel = if i % 2 == 0 { "#chan" } else { "#Chan" };
            add(&format!(":a!b@c PRIVMSG {channel} :{i}"));
        }
        let (history, mut live) = log.subscribe();
        add(":a!b@c PRIVMSG #chan :live");

        let texts: Vec<_> = history.iter().map(|entry| entry.text.as_str()).collect();
        assert_eq!(texts.len(), HISTORY_PER_SECTION + 2);
        assert_eq!((texts[0], texts[99]), ("1", "100"));
        assert_eq!(texts[100..], ["hello", "queued"]);
        assert_eq!(live.try_recv().unwrap().text, "live");
        assert!(live.try_recv().is_err());
    }

    #[test]
    fn messages_are_sorted_into_sections() {
        for (line, kind, name, text) in [
            (":x.net 372 me :#1 rule", Kind::Server, "server", "#1 rule"),
            (
                ":x.net NOTICE * :No ident",
                Kind::Server,
                "server",
                "No ident",
            ),
            (
                ":x.net 332 me #chan :Hi all",
                Kind::Channel,
                "#chan",
                "#chan Hi all",
            ),
            (
                ":a!b@c PRIVMSG #chan :\u{3}04hi",
                Kind::Channel,
                "#chan",
                "hi",
            ),
            (":a!b@c JOIN #chan", Kind::Channel, "#chan", "JOIN #chan"),
            (":bot!b@c NOTICE me :queued", Kind::User, "bot", "queued"),
            (
                ":bot!b@c PRIVMSG me :\u{1}DCC SEND x\u{1}",
                Kind::User,
                "bot",
                "DCC SEND x",
            ),
        ] {
            let entry = entry(line).unwrap();
            assert_eq!((entry.kind, &*entry.name, &*entry.text), (kind, name, text));
        }
        assert!(entry(":a!b@c QUIT :bye").is_none());
        assert!(entry(":a!b@c NICK d").is_none());
    }
}
