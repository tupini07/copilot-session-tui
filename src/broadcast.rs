//! One message to every session open in this CST.
//!
//! Some news is every session's business at once: the machine restarted, a branch was
//! force-pushed, a service they all call is down. Telling eight tabs one by one is the
//! kind of chore that gets skipped, and then each agent finds out the hard way.
//!
//! A broadcast is the user's own message, typed once. It reaches a session the way a
//! Telegram reply or a thread wake-up does, through the composer, and only when that
//! cannot damage what the session is doing: an idle session gets it at once, a working
//! one when its turn ends, and one holding the user's half-typed draft or waiting on
//! their answer is left alone and named, because text pressed in there would be sent
//! along with the draft, or be taken as the answer.
//!
//! Rules and wording only. The typing is `App::inject_prompt`, the same as for the
//! other two.

use std::time::{Duration, Instant};

/// How long a message waits for a session's turn to end before it is given up. A turn
/// can run for an hour; news older than a few of those is better not delivered than
/// delivered as if it were current.
pub const PATIENCE: Duration = Duration::from_secs(3 * 60 * 60);

/// The box the message is typed in.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Composer {
    pub text: String,
}

impl Composer {
    /// Typed or pasted text. The box is one line, and what it holds is typed into a
    /// terminal, so a line break becomes a space and no other control character gets in.
    pub fn insert(&mut self, text: &str) {
        for character in text.chars() {
            match character {
                '\n' | '\t' => self.text.push(' '),
                character if character.is_control() => {}
                character => self.text.push(character),
            }
        }
    }

    pub fn backspace(&mut self) {
        self.text.pop();
    }

    /// Back to the start of the word before the cursor, as Ctrl+W does in a shell.
    pub fn delete_word(&mut self) {
        let kept = self.text.trim_end();
        let cut = kept.rfind(char::is_whitespace).map_or(0, |space| {
            space + kept[space..].chars().next().map_or(0, char::len_utf8)
        });
        self.text.truncate(cut);
    }
}

/// What a session is given: the text exactly as typed, or nothing when the box holds
/// only spaces.
///
/// It was first sent with "[Broadcast to every open session]" in front. A session knows
/// nothing of CST or of the other sessions, so the label told it nothing it could use
/// and cost every recipient the tokens; the message reads as what it is, something the
/// user said.
pub fn message(text: &str) -> Option<String> {
    let text = text.trim();
    (!text.is_empty()).then(|| text.to_string())
}

/// What is known about a session's pane when a broadcast is about to reach it.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PaneFacts {
    pub running: bool,
    /// Just opened, and Copilot has drawn nothing yet.
    pub blank: bool,
    pub working: bool,
    /// A question, a plan approval or a tool permission is open.
    pub waiting_on_user: bool,
    /// The user typed something here and has not sent it.
    pub user_draft: bool,
    /// CST itself pressed text in that no turn has taken yet.
    pub cst_text: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Standing {
    Send,
    /// Later, when the session can take it.
    Queue,
    Skip(Skip),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Skip {
    Exited,
    /// Anything typed now would be read as the answer.
    AnswerWanted,
    /// Anything typed now would be sent together with what the user wrote.
    Draft,
}

impl Skip {
    /// As in "skipped 2 (draft in Lab, question open in Sim)".
    pub fn of(self, title: &str) -> String {
        match self {
            Self::Exited => format!("{title} has exited"),
            Self::AnswerWanted => format!("question open in {title}"),
            Self::Draft => format!("draft in {title}"),
        }
    }
}

/// Whether a session takes the message now, later, or not at all.
///
/// The reasons to skip come first. A session waiting on an answer counts as working
/// too, and "when its turn ends" would be a promise about a turn that cannot end until
/// somebody answers.
pub fn standing(facts: PaneFacts) -> Standing {
    if !facts.running {
        Standing::Skip(Skip::Exited)
    } else if facts.waiting_on_user {
        Standing::Skip(Skip::AnswerWanted)
    } else if facts.user_draft {
        Standing::Skip(Skip::Draft)
    } else if facts.blank || facts.working || facts.cst_text {
        // A session reopened a moment ago is the usual case after a restart, which is
        // also the usual reason to broadcast: it is not ready yet, and it will be.
        Standing::Queue
    } else {
        Standing::Send
    }
}

/// A message waiting for a session to be able to take it. Kept in memory only: after a
/// restart nobody remembers whether it went in, and news twice is worse than news once
/// more by hand.
#[derive(Debug, Clone)]
pub struct Queued {
    pub session_id: String,
    pub text: String,
    pub since: Instant,
}

/// How a broadcast went, or would go.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct Tally {
    pub sent: usize,
    pub queued: usize,
    /// Session title and why, in tab order.
    pub skipped: Vec<(String, Skip)>,
    /// Sessions the typing itself failed in.
    pub failed: usize,
}

impl Tally {
    pub fn add(&mut self, title: &str, standing: Standing) {
        match standing {
            Standing::Send => self.sent += 1,
            Standing::Queue => self.queued += 1,
            Standing::Skip(why) => self.skipped.push((title.to_string(), why)),
        }
    }

    /// Before sending: "Goes to 3 now, 1 when its turn ends. Skips 1: draft in Lab."
    pub fn forecast(&self) -> String {
        if self.sent + self.queued + self.skipped.len() == 0 {
            return "No session is open to send it to.".to_string();
        }
        let mut parts = Vec::new();
        if self.sent > 0 {
            parts.push(format!("{} now", sessions(self.sent)));
        }
        if self.queued > 0 {
            parts.push(format!(
                "{} {}",
                sessions(self.queued),
                when_free(self.queued)
            ));
        }
        let mut line = if parts.is_empty() {
            "Goes to no session.".to_string()
        } else {
            format!("Goes to {}.", parts.join(", "))
        };
        if !self.skipped.is_empty() {
            line.push_str(&format!(
                " Skips {}: {}.",
                self.skipped.len(),
                self.skipped_list()
            ));
        }
        line
    }

    /// After sending, for the status line.
    pub fn outcome(&self) -> String {
        let mut parts = Vec::new();
        if self.sent > 0 {
            parts.push(format!("sent to {}", self.sent));
        }
        if self.queued > 0 {
            parts.push(format!("waiting for {}", self.queued));
        }
        if !self.skipped.is_empty() {
            parts.push(format!(
                "skipped {} ({})",
                self.skipped.len(),
                self.skipped_list()
            ));
        }
        if self.failed > 0 {
            parts.push(format!("could not type into {}", self.failed));
        }
        if parts.is_empty() {
            return "Broadcast: no session is open to send it to".to_string();
        }
        format!("Broadcast: {}", parts.join(", "))
    }

    /// The first two by name and the rest counted, so the line stays a line.
    fn skipped_list(&self) -> String {
        let mut named: Vec<String> = self
            .skipped
            .iter()
            .take(2)
            .map(|(title, why)| why.of(&crate::text::truncate_to_width(title, 24)))
            .collect();
        if self.skipped.len() > 2 {
            named.push(format!("{} more", self.skipped.len() - 2));
        }
        named.join(", ")
    }
}

fn sessions(count: usize) -> String {
    if count == 1 {
        "1 session".to_string()
    } else {
        format!("{count} sessions")
    }
}

fn when_free(count: usize) -> &'static str {
    if count == 1 {
        "when its turn ends"
    } else {
        "when their turns end"
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const IDLE: PaneFacts = PaneFacts {
        running: true,
        blank: false,
        working: false,
        waiting_on_user: false,
        user_draft: false,
        cst_text: false,
    };

    #[test]
    fn an_idle_session_gets_it_now_and_a_busy_one_when_it_is_free() {
        assert_eq!(standing(IDLE), Standing::Send);
        assert_eq!(
            standing(PaneFacts {
                working: true,
                ..IDLE
            }),
            Standing::Queue
        );
        assert_eq!(
            standing(PaneFacts {
                blank: true,
                ..IDLE
            }),
            Standing::Queue,
            "a session reopened after a restart is not ready yet, and must not be missed"
        );
        assert_eq!(
            standing(PaneFacts {
                cst_text: true,
                ..IDLE
            }),
            Standing::Queue,
            "text CST pressed in itself is not the user's draft; the message waits behind it"
        );
    }

    #[test]
    fn a_session_holding_the_users_draft_or_waiting_on_their_answer_is_left_alone() {
        assert_eq!(
            standing(PaneFacts {
                user_draft: true,
                ..IDLE
            }),
            Standing::Skip(Skip::Draft),
            "typed in, it would be sent together with what they wrote"
        );
        // Working as well, as a session with a question open always is: the question
        // decides, since that turn does not end until it is answered.
        assert_eq!(
            standing(PaneFacts {
                working: true,
                waiting_on_user: true,
                ..IDLE
            }),
            Standing::Skip(Skip::AnswerWanted),
            "typed in, it would be taken as the answer"
        );
        assert_eq!(
            standing(PaneFacts {
                running: false,
                ..IDLE
            }),
            Standing::Skip(Skip::Exited)
        );
    }

    #[test]
    fn a_session_gets_the_text_as_typed_with_no_label_and_an_empty_box_sends_nothing() {
        assert_eq!(
            message("  the PC restarted  ").as_deref(),
            Some("the PC restarted"),
            "a session does not know what CST is, so a label in front is only tokens"
        );
        assert_eq!(message("   "), None);
    }

    #[test]
    fn the_box_holds_one_line_with_nothing_a_terminal_would_act_on() {
        let mut composer = Composer::default();
        composer.insert("power cut\r\nat 3\u{1b}[2J pm");
        assert_eq!(composer.text, "power cut at 3[2J pm");
        composer.delete_word();
        assert_eq!(composer.text, "power cut at 3[2J ");
        composer.delete_word();
        assert_eq!(composer.text, "power cut at ");
        composer.backspace();
        composer.backspace();
        composer.backspace();
        composer.delete_word();
        assert_eq!(composer.text, "power ");
        composer.delete_word();
        composer.delete_word();
        assert_eq!(composer.text, "");
    }

    #[test]
    fn the_lines_say_who_gets_it_when_and_who_does_not() {
        let mut tally = Tally::default();
        for _ in 0..3 {
            tally.add("idle", Standing::Send);
        }
        tally.add("busy", Standing::Queue);
        tally.add("LabGoblin", Standing::Skip(Skip::Draft));
        assert_eq!(
            tally.forecast(),
            "Goes to 3 sessions now, 1 session when its turn ends. Skips 1: draft in LabGoblin."
        );
        assert_eq!(
            tally.outcome(),
            "Broadcast: sent to 3, waiting for 1, skipped 1 (draft in LabGoblin)"
        );

        tally.add("Sim", Standing::Skip(Skip::AnswerWanted));
        tally.add("Old", Standing::Skip(Skip::Exited));
        assert!(
            tally
                .outcome()
                .ends_with("skipped 3 (draft in LabGoblin, question open in Sim, 1 more)"),
            "{}",
            tally.outcome()
        );

        assert_eq!(
            Tally::default().forecast(),
            "No session is open to send it to."
        );
        let mut only_skipped = Tally::default();
        only_skipped.add("Sim", Standing::Skip(Skip::AnswerWanted));
        assert_eq!(
            only_skipped.forecast(),
            "Goes to no session. Skips 1: question open in Sim."
        );
    }
}
