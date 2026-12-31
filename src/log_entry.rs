use irc::proto::{Command, FormattedStringExt, Message, Prefix};
use serde::Serialize;
use std::collections::VecDeque;
use std::sync::Mutex;
use tokio::sync::broadcast;

const HISTORY_PER_SECTION: usize = 100;

#[derive(Serialize, Clone, Copy, Debug, PartialEq)]
#[serde(rename_all = "lowercase")]
pub enum Section {
    Server,
    Channel,
    User,
}

#[derive(Serialize, Clone)]
pub struct LogEntry {
    pub section: Section,
    pub server: String,
    pub channel: Option<String>,
    pub nick: Option<String>,
    pub text: String,
}

pub struct Log {
    history: Mutex<[VecDeque<LogEntry>; 3]>,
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
        let section = &mut history[entry.section as usize];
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
        let entries = history.iter().flatten().cloned().collect();
        (entries, self.live.subscribe())
    }
}

impl LogEntry {
    pub fn new(server: &str, message: &Message) -> Self {
        let nick = match &message.prefix {
            Some(Prefix::Nickname(nick, _, _)) => Some(nick.clone()),
            _ => None,
        };
        let channel = channel(&message.command);
        let section = match &message.command {
            _ if channel.is_some() => Section::Channel,
            // These name no channel, but busy channels would flood the private messages with them.
            Command::QUIT(_) | Command::NICK(_) => Section::Channel,
            Command::PRIVMSG(..) | Command::NOTICE(..) if nick.is_some() => Section::User,
            _ => Section::Server,
        };
        Self {
            section,
            server: server.to_string(),
            channel: channel.map(str::to_string),
            nick,
            text: text(&message.command),
        }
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

    #[test]
    fn new_subscribers_get_the_latest_history_then_live_entries() {
        let log = Log::new();
        let add = |line: &str| {
            let message: Message = format!("{line}\r\n").parse().unwrap();
            log.add(LogEntry::new("server", &message));
        };
        add(":bot!b@c NOTICE me :queued");
        for i in 0..=HISTORY_PER_SECTION {
            add(&format!(":a!b@c PRIVMSG #chan :{i}"));
        }
        let (history, mut live) = log.subscribe();
        add(":a!b@c PRIVMSG #chan :live");

        let texts: Vec<_> = history.iter().map(|entry| entry.text.as_str()).collect();
        assert_eq!(texts.len(), HISTORY_PER_SECTION + 1);
        assert_eq!((texts[0], texts[99], texts[100]), ("1", "100", "queued"));
        assert_eq!(live.try_recv().unwrap().text, "live");
        assert!(live.try_recv().is_err());
    }

    #[test]
    fn messages_are_sorted_into_sections() {
        for (line, section, text) in [
            (
                ":irc.x.net 372 me :#1 rule: be nice",
                Section::Server,
                "#1 rule: be nice",
            ),
            (
                ":irc.x.net NOTICE * :*** No ident",
                Section::Server,
                "*** No ident",
            ),
            ("PING :abc", Section::Server, "PING abc"),
            (
                ":irc.x.net 332 me #chan :The topic",
                Section::Channel,
                "#chan The topic",
            ),
            (":a!b@c PRIVMSG #chan :\u{3}04hi", Section::Channel, "hi"),
            (":a!b@c JOIN #chan", Section::Channel, "JOIN #chan"),
            (":a!b@c QUIT :bye", Section::Channel, "QUIT bye"),
            (":bot!b@c NOTICE me :queued", Section::User, "queued"),
            (
                ":bot!b@c PRIVMSG me :\u{1}DCC SEND x 1 2 3\u{1}",
                Section::User,
                "DCC SEND x 1 2 3",
            ),
        ] {
            let message: Message = format!("{line}\r\n").parse().unwrap();
            let entry = LogEntry::new("server", &message);
            assert_eq!(
                (entry.section, entry.text.replace(':', "")),
                (section, text.replace(':', "")),
                "{line}"
            );
        }
    }
}
