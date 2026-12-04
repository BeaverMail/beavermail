// SPDX-License-Identifier: AGPL-3.0-only

//! What can be done to a message (read, pin, star, label, archive, trash, spam), as shown at once and
//! made on the server: at once, after the wait for Undo, or once the server answers again.

use std::sync::Arc;

use beavermail_core::{MailError, MailSource, MessageId, MessageSummary, Role};
use beavermail_imap::ImapSource;

#[derive(Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) enum Action {
    Unread(bool),
    /// Kept at the top of its folder (`true`), or not any more.
    Pin(bool),
    /// The star every client shows, on or off.
    Star(bool),
    /// The standard label `$label<n>`, on or off. Kept so changes saved by an earlier version still
    /// read; new ones are [`Self::Keyword`].
    Label(u8, bool),
    /// A label, by its keyword, on or off.
    Keyword(String, bool),
    Archive,
    Trash,
    /// To the server's Spam folder.
    Spam,
    /// From the Spam folder back to the Inbox.
    NotSpam,
    /// To another folder of the same account, by name.
    Move(String),
    Erase,
    /// Deleted for good wherever it is: the mailbox is full and Trash refused it.
    Purge,
    Reply,
    ReplyAll,
    Forward,
}

impl Action {
    /// The label it puts on or takes off, as (keyword, on).
    pub(crate) fn label(&self) -> Option<(String, bool)> {
        match self {
            Self::Label(n, on) => Some((format!("$label{n}"), *on)),
            Self::Keyword(keyword, on) => Some((keyword.clone(), *on)),
            _ => None,
        }
    }

    /// Whether the message leaves the folder being shown.
    pub(crate) fn removes(&self) -> bool {
        matches!(self, Self::Archive | Self::Trash | Self::Spam | Self::NotSpam | Self::Move(_) | Self::Erase | Self::Purge)
    }
}

/// Where the changes waiting for the server are kept, in the vault.
pub(crate) const OFFLINE_CHANGES: &str = "offline/changes.json";

/// How long an Archive or Move to Trash waits before going to the server, so Undo can take it back.
pub(crate) const UNDO_SECS: u64 = 10;

/// How long after the last change the server is asked for the counts, so a run of them asks once.
pub(crate) const RECOUNT_WAIT: std::time::Duration = std::time::Duration::from_millis(1500);

/// Archive or Move to Trash, shown at once but sent to the server only after [`UNDO_SECS`].
pub(crate) struct Pending {
    /// For the bar: "Archived 3 messages".
    pub(crate) text: String,
    pub(crate) until: std::time::Instant,
    /// Each message: (account, folder index shown, the action, the message as listed, its place in the list).
    pub(crate) items: Vec<(u64, usize, Action, MessageSummary, usize)>,
}

/// The messages gone from their list that the server, and so the archive, may still hold in the folder:
/// waiting for Undo, on their way (`in_flight`), or waiting for a connection (`offline`).
pub(crate) fn leaving(pending: Option<&Pending>, in_flight: &[(u64, usize, MessageId, Action)], offline: &[(u64, usize, MessageId, Action)]) -> Vec<MessageId> {
    let changes = in_flight.iter().chain(offline).filter(|c| c.3.removes()).map(|c| c.2);
    pending.iter().flat_map(|p| p.items.iter().map(|(_, _, _, m, _)| m.id)).chain(changes).collect()
}

/// The server's counts with what it does not know yet: each move not confirmed, as (the folder it
/// leaves, the one it goes to, whether the message is unread), takes it out of one and into the
/// other; a folder being emptied is empty.
pub(crate) fn with_unconfirmed(mailboxes: &mut [beavermail_core::Mailbox], moves: impl IntoIterator<Item = (Option<String>, Option<String>, bool)>, emptying: impl Fn(&str) -> bool) {
    let mut changes: std::collections::HashMap<String, (i32, i32)> = std::collections::HashMap::new();
    for (from, to, unread) in moves {
        let unread = i32::from(unread);
        if let Some(from) = from {
            let change = changes.entry(from).or_default();
            *change = (change.0 - unread, change.1 - 1);
        }
        if let Some(to) = to {
            let change = changes.entry(to).or_default();
            *change = (change.0 + unread, change.1 + 1);
        }
    }
    for mailbox in mailboxes {
        if emptying(&mailbox.name) {
            (mailbox.unread, mailbox.total) = (0, 0);
        } else if let Some((unread, total)) = changes.get(&mailbox.name) {
            mailbox.unread = mailbox.unread.saturating_add_signed(*unread);
            mailbox.total = mailbox.total.saturating_add_signed(*total);
        }
    }
}

/// Runs `action` on message `id` on the server.
pub(crate) async fn perform(source: Arc<ImapSource>, id: MessageId, action: Action) -> Result<(), MailError> {
    match action {
        Action::Unread(unread) => source.set_unread(id, unread).await,
        Action::Pin(on) => source.set_pinned(id, on).await,
        Action::Star(on) => source.set_starred(id, on).await,
        Action::Label(n, on) => source.set_label(id, &format!("$label{n}"), on).await,
        Action::Keyword(keyword, on) => source.set_label(id, &keyword, on).await,
        Action::Archive => source.archive(id).await,
        Action::Trash => source.trash(id).await,
        Action::Spam => source.move_to(id, Role::Junk).await,
        Action::NotSpam => source.move_to(id, Role::Inbox).await,
        Action::Move(folder) => source.move_to_folder(id, &folder).await,
        Action::Erase => source.erase(id).await,
        Action::Purge => source.purge(id).await,
        Action::Reply | Action::ReplyAll | Action::Forward => Ok(()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_servers_counts_take_in_moves_it_has_not_made_yet_and_folders_being_emptied() {
        let folder = |name: &str, unread, total| beavermail_core::Mailbox { name: name.into(), unread, role: Role::Other, total, stored: 0, delimiter: None };
        let mut counts = [folder("INBOX", 3, 10), folder("Trash", 0, 4), folder("Spam", 2, 2)];
        let moves = [(Some("INBOX".to_owned()), Some("Trash".to_owned()), true), (Some("INBOX".to_owned()), Some("Trash".to_owned()), false), (Some("INBOX".to_owned()), None, true)];
        with_unconfirmed(&mut counts, moves, |name| name == "Spam");
        let got: Vec<(u32, u32)> = counts.iter().map(|m| (m.unread, m.total)).collect();
        assert_eq!(got, [(1, 7), (1, 6), (0, 0)]);
    }

    #[test]
    fn a_message_on_its_way_out_is_not_listed_again_and_a_flag_change_is() {
        let in_flight = [(1, 0, MessageId(5), Action::Trash), (1, 0, MessageId(6), Action::Unread(false))];
        let offline = [(1, 0, MessageId(7), Action::Archive), (2, 0, MessageId(8), Action::Star(true))];
        assert_eq!(leaving(None, &in_flight, &offline), [MessageId(5), MessageId(7)]);
    }

    #[test]
    fn a_move_waits_offline_with_its_folder_and_older_queues_still_read() {
        let queued = vec![("alice@example.com".to_owned(), 5_u64, Action::Move("Work/Receipts".into()))];
        let json = serde_json::to_vec(&queued).unwrap();
        let back: Vec<(String, u64, Action)> = serde_json::from_slice(&json).unwrap();
        assert!(matches!(&back[0].2, Action::Move(folder) if folder == "Work/Receipts"));
        assert!(back[0].2.removes());
        // Written before moving to any folder was possible.
        let old: Vec<(String, u64, Action)> = serde_json::from_str(r#"[["alice@example.com",5,"Archive"],["alice@example.com",6,{"Unread":true}]]"#).unwrap();
        assert!(matches!(old[0].2, Action::Archive) && matches!(old[1].2, Action::Unread(true)));
    }
}
