// SPDX-License-Identifier: AGPL-3.0-only

//! The IMAP backend against a scripted local server, so writes (flags, moves, erase) can be
//! checked without touching a real mailbox. The server records every command it receives.

use std::sync::{Arc, Mutex};

use beavermail_core::{Account, Keep, MailError, MailSource, MessageId, Progress, Role, Server, Tls};
use beavermail_imap::ImapSource;
use beavermail_store::Store;
use beavermail_vault::Vault;
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::{TcpListener, TcpStream};

const HEADER: &str = "From: Ada <ada@example.com>\r\nSubject: Hello\r\nDate: Mon, 1 Jan 2024 10:00:00 +0000\r\n\r\n";

/// The one message the server holds, complete.
const DRAFT: &[u8] = b"From: me@example.com\r\nX-BeaverMail-Draft: d1\r\nSubject: wip\r\n\r\ntext\r\n";

const MESSAGE: &str = "From: Ada <ada@example.com>\r\nTo: Me <me@example.com>, grace@example.com\r\nCc: Linus <linus@example.com>\r\nReply-To: lists@example.com\r\nSubject: Hello\r\nMessage-ID: <m2@example.com>\r\nReferences: <m0@example.com> <m1@example.com>\r\nDate: Mon, 1 Jan 2024 10:00:00 +0000\r\n\r\nHi there.\r\n";

const LIST: &str = "* LIST (\\HasNoChildren) \"/\" \"INBOX\"\r\n* LIST (\\Archive) \"/\" \"Archive\"\r\n* LIST (\\Sent) \"/\" \"Sent\"\r\n* LIST (\\Drafts) \"/\" \"Drafts\"\r\n* LIST (\\Trash) \"/\" \"Trash\"\r\n";

const PLAIN_STRUCTURE: &str = "BODYSTRUCTURE (\"TEXT\" \"PLAIN\" (\"CHARSET\" \"UTF-8\") NIL NIL \"7BIT\" 9 1 NIL NIL NIL) ";
const MIXED_STRUCTURE: &str = "BODYSTRUCTURE ((\"TEXT\" \"PLAIN\" (\"CHARSET\" \"UTF-8\") NIL NIL \"7BIT\" 9 1 NIL NIL NIL)(\"APPLICATION\" \"PDF\" (\"NAME\" \"plan.pdf\") NIL NIL \"BASE64\" 100 NIL (\"ATTACHMENT\" (\"FILENAME\" \"plan.pdf\")) NIL) \"MIXED\" (\"BOUNDARY\" \"b\") NIL NIL) ";

struct Mock {
    source: ImapSource,
    account: Account,
    store: Arc<Store>,
    files: Arc<Vault>,
    log: Arc<Mutex<Vec<String>>>,
    /// The message the server sends when asked for one.
    message: Arc<Mutex<String>>,
    /// The folders the server answers LIST with.
    list: Arc<Mutex<String>>,
    /// Folders of `list` left out of LSUB, as not subscribed to.
    unsubscribed: Arc<Mutex<Vec<String>>>,
    /// A command the server answers with BYE before closing the connection, as when shutting down
    /// (with a leading "!", closing without one).
    bye: Arc<Mutex<Option<&'static str>>>,
    /// The server describes its message's structure in a way that breaks the protocol.
    broken: Arc<Mutex<bool>>,
    /// The server refuses LOGIN before TLS and says so (LOGINDISABLED).
    tls_only: Arc<Mutex<bool>>,
    /// The server keeps mod-sequences (CONDSTORE) and its folders are at this one.
    modseq: Arc<Mutex<Option<u64>>>,
    /// It offers QRESYNC too, and its folders' next UID is this one.
    qresync: Arc<Mutex<Option<u32>>>,
    /// The server offers QUOTA and UIDPLUS, and the account is over its quota: copies are refused.
    full: Arc<Mutex<bool>>,
}

impl Mock {
    /// Commands received so far, after the tag.
    fn commands(&self) -> Vec<String> {
        self.log.lock().unwrap().clone()
    }

    /// Commands that change messages, in order.
    fn writes(&self) -> Vec<String> {
        let writes = ["UID STORE", "UID MOVE", "UID COPY", "UID EXPUNGE"];
        self.commands().into_iter().filter(|c| writes.iter().any(|w| c.starts_with(w))).collect()
    }
}

/// `move_works = false` makes `UID MOVE` fail, as on a server without the MOVE extension.
async fn start(move_works: bool) -> Mock {
    start_with(move_works, false).await
}

/// A server that does not offer IDLE, so changes can only be found by asking.
async fn start_without_idle() -> Mock {
    start_opts(true, false, false).await
}

/// `attachment`: the server describes its message as having a PDF attached.
async fn start_with(move_works: bool, attachment: bool) -> Mock {
    start_opts(move_works, attachment, true).await
}

async fn start_opts(move_works: bool, attachment: bool, idle: bool) -> Mock {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let log = Arc::new(Mutex::new(Vec::new()));
    let message = Arc::new(Mutex::new(MESSAGE.to_owned()));
    let list = Arc::new(Mutex::new(LIST.to_owned()));
    let unsubscribed = Arc::new(Mutex::new(Vec::new()));
    let (bye, broken, tls_only, modseq, qresync, full) = (Arc::new(Mutex::new(None)), Arc::new(Mutex::new(false)), Arc::new(Mutex::new(false)), Arc::new(Mutex::new(None)), Arc::new(Mutex::new(None)), Arc::new(Mutex::new(false)));
    let (served, replies) = (log.clone(), Replies { message: message.clone(), list: list.clone(), unsubscribed: unsubscribed.clone(), bye: bye.clone(), broken: broken.clone(), tls_only: tls_only.clone(), modseq: modseq.clone(), qresync: qresync.clone(), full: full.clone() });
    tokio::spawn(async move {
        while let Ok((socket, _)) = listener.accept().await {
            tokio::spawn(serve(socket, served.clone(), move_works, attachment, idle, replies.clone()));
        }
    });
    let server = Server { host: "127.0.0.1".into(), port, tls: Tls::None };
    let account = Account { name: "mock".into(), user: "u".into(), email: String::new(), imap: server.clone(), smtp: server, save_sent: true, keep: beavermail_core::Keep::default(), signature: String::new(), smtp_user: None, archive: String::new(), archive_by_year: false, quota_warning: 90, aliases: Vec::new(), hidden_folders: Vec::new() };
    let store = Arc::new(Store::in_memory().unwrap());
    let files = Arc::new(Vault::in_memory());
    Mock { source: ImapSource::new(&account, "p".into(), store.clone(), files.clone()), account, store, files, log, message, list, unsubscribed, bye, broken, tls_only, modseq, qresync, full }
}

/// What a test can change in the server's answers while it runs; see [`Mock`].
#[derive(Clone)]
struct Replies {
    message: Arc<Mutex<String>>,
    list: Arc<Mutex<String>>,
    unsubscribed: Arc<Mutex<Vec<String>>>,
    bye: Arc<Mutex<Option<&'static str>>>,
    broken: Arc<Mutex<bool>>,
    tls_only: Arc<Mutex<bool>>,
    modseq: Arc<Mutex<Option<u64>>>,
    qresync: Arc<Mutex<Option<u32>>>,
    full: Arc<Mutex<bool>>,
}

async fn serve(socket: TcpStream, log: Arc<Mutex<Vec<String>>>, move_works: bool, attachment: bool, idle: bool, replies: Replies) {
    let Replies { message, list, unsubscribed, bye, broken, tls_only, modseq, qresync, full } = replies;
    let (read, mut write) = socket.into_split();
    let mut read = BufReader::new(read);
    let _ = write.write_all(b"* OK ready\r\n").await;
    let mut line = String::new();
    loop {
        line.clear();
        if !matches!(read.read_line(&mut line).await, Ok(n) if n > 0) {
            return;
        }
        let line = line.trim_end().to_owned();
        let Some((tag, command)) = line.split_once(' ') else { continue };
        log.lock().unwrap().push(command.to_owned());
        // A leading "!" closes without a BYE, as when the network drops.
        let cut = *bye.lock().unwrap();
        if let Some(b) = cut && command.contains(b.trim_start_matches('!')) {
            if !b.starts_with('!') {
                let _ = write.write_all(b"* BYE [UNAVAILABLE] Server shutting down\r\n").await;
            }
            return; // closed, the command never answered
        }
        let verb = command.to_ascii_uppercase();
        let reply = if verb.starts_with("CAPABILITY") {
            let extra = format!("{}{}{}{}", if *full.lock().unwrap() { " QUOTA UIDPLUS" } else { "" }, if idle { " IDLE" } else { "" }, if *tls_only.lock().unwrap() { " STARTTLS LOGINDISABLED" } else { "" }, if modseq.lock().unwrap().is_some() { if qresync.lock().unwrap().is_some() { " ENABLE CONDSTORE QRESYNC" } else { " ENABLE CONDSTORE" } } else { "" });
            format!("* CAPABILITY IMAP4rev1{extra}\r\n{tag} OK done\r\n")
        } else if verb.starts_with("IDLE") {
            // Say something changed after a moment, then wait for the client to end IDLE.
            if write.write_all(b"+ idling\r\n").await.is_err() {
                return;
            }
            tokio::time::sleep(std::time::Duration::from_millis(150)).await;
            if write.write_all(b"* 2 EXISTS\r\n").await.is_err() {
                return;
            }
            let mut ended = String::new();
            loop {
                ended.clear();
                if !matches!(read.read_line(&mut ended).await, Ok(n) if n > 0) {
                    return;
                }
                if ended.trim().eq_ignore_ascii_case("DONE") {
                    log.lock().unwrap().push("DONE".to_owned());
                    break;
                }
            }
            format!("{tag} OK IDLE terminated\r\n")
        } else if verb.starts_with("GETQUOTAROOT") {
            format!("* QUOTAROOT INBOX \"\"\r\n* QUOTA \"\" (STORAGE 1000 1000 MESSAGE 10 500)\r\n{tag} OK done\r\n")
        } else if *full.lock().unwrap() && (verb.starts_with("UID MOVE") || verb.starts_with("UID COPY")) {
            format!("{tag} NO [OVERQUOTA] Quota exceeded\r\n")
        } else if verb.starts_with("NOOP") {
            format!("{tag} OK done\r\n")
        } else if let Some(name) = verb.strip_prefix("UNSUBSCRIBE ") {
            unsubscribed.lock().unwrap().push(command[command.len() - name.len()..].trim_matches('"').to_owned());
            format!("{tag} OK done\r\n")
        } else if let Some(name) = verb.strip_prefix("SUBSCRIBE ") {
            let name = command[command.len() - name.len()..].trim_matches('"').to_owned();
            unsubscribed.lock().unwrap().retain(|n| *n != name);
            format!("{tag} OK done\r\n")
        } else if verb.starts_with("LSUB") {
            let off = unsubscribed.lock().unwrap();
            let lines: String = list.lock().unwrap().lines().filter(|l| !off.iter().any(|f| l.ends_with(&format!("\"{f}\"")))).map(|l| format!("{}\r\n", l.replacen("* LIST", "* LSUB", 1))).collect();
            format!("{lines}{tag} OK done\r\n")
        } else if verb.starts_with("LIST") {
            format!("{}{tag} OK done\r\n", list.lock().unwrap())
        } else if verb.starts_with("STATUS") {
            let name = command.split(' ').nth(1).unwrap_or("\"INBOX\"");
            format!("* STATUS {name} (MESSAGES 1240 UNSEEN 1)\r\n{tag} OK done\r\n")
        } else if verb.starts_with("SELECT") || verb.starts_with("EXAMINE") {
            let next = qresync.lock().unwrap().unwrap_or(6);
            let modseq = modseq.lock().unwrap().map_or_else(String::new, |m| format!("* OK [HIGHESTMODSEQ {m}] ok\r\n* OK [UIDNEXT {next}] ok\r\n"));
            format!("* 1 EXISTS\r\n* 0 RECENT\r\n* OK [UIDVALIDITY 1] ok\r\n{modseq}* OK [PERMANENTFLAGS (\\Seen \\Flagged \\Deleted \\*)] ok\r\n{tag} OK [READ-WRITE] done\r\n")
        } else if verb.contains("VANISHED") {
            // Expunged by another client since: the message the folder holds.
            format!("* VANISHED (EARLIER) 5\r\n{tag} OK done\r\n")
        } else if verb.contains("BODY.PEEK[]") {
            let message = message.lock().unwrap().clone();
            let n = message.len();
            format!("* 1 FETCH (UID 5 BODY[] {{{n}}}\r\n{message})\r\n{tag} OK done\r\n")
        } else if verb.contains("FETCH") && verb.contains("HEADER") {
            let n = HEADER.len();
            let structure = match (verb.contains("BODYSTRUCTURE"), attachment) {
                (false, _) => "",
                // A parameter without a value (NIL), which the protocol does not allow.
                (true, _) if *broken.lock().unwrap() => "BODYSTRUCTURE (\"TEXT\" \"PLAIN\" (\"NAME\" NIL) NIL NIL \"7BIT\" 9 1 NIL NIL NIL) ",
                (true, false) => PLAIN_STRUCTURE,
                (true, true) => MIXED_STRUCTURE,
            };
            format!("* 1 FETCH (UID 5 FLAGS () {structure}BODY[HEADER.FIELDS (FROM TO SUBJECT DATE MESSAGE-ID IN-REPLY-TO REFERENCES)] {{{n}}}\r\n{HEADER})\r\n{tag} OK done\r\n")
        } else if verb.contains("FETCH") && verb.contains("BODYSTRUCTURE") {
            let structure = if attachment { MIXED_STRUCTURE } else { PLAIN_STRUCTURE };
            format!("* 1 FETCH (UID 5 {structure})\r\n{tag} OK done\r\n")
        } else if verb.contains("FETCH") {
            format!("* 1 FETCH (UID 5 FLAGS ())\r\n{tag} OK done\r\n")
        } else if verb.starts_with("APPEND") {
            // "APPEND "Sent" (\Seen) {123}": ask for the literal, read it, and record what arrived.
            let size: usize = command.rsplit('{').next().and_then(|n| n.trim_end_matches('}').parse().ok()).unwrap_or(0);
            if write.write_all(b"+ go ahead\r\n").await.is_err() {
                return;
            }
            let mut data = vec![0; size];
            if read.read_exact(&mut data).await.is_err() {
                return;
            }
            let mut rest = String::new();
            let _ = read.read_line(&mut rest).await; // the CRLF that ends the command
            log.lock().unwrap().push(format!("APPEND-DATA {}", String::from_utf8_lossy(&data)));
            // A folder that is not listed does not exist: the server asks the client to make it.
            let folder = command.split('"').nth(1).unwrap_or_default().to_owned();
            if !list.lock().unwrap().contains(&format!("\"{folder}\"")) {
                format!("{tag} NO [TRYCREATE] Mailbox does not exist\r\n")
            } else {
                format!("{tag} OK [APPENDUID 1 1] done\r\n")
            }
        } else if verb.starts_with("CREATE") {
            // Made, and listed from now on.
            let folder = command.split('"').nth(1).unwrap_or_default().to_owned();
            list.lock().unwrap().push_str(&format!("* LIST (\\HasNoChildren) \"/\" \"{folder}\"\r\n"));
            format!("{tag} OK CREATE completed\r\n")
        } else if verb.starts_with("UID MOVE") && !move_works {
            format!("{tag} NO [CANNOT] MOVE is not supported\r\n")
        } else if verb.starts_with("UID SEARCH DELETED") {
            // Deleted by another client and not expunged.
            format!("* SEARCH 7\r\n{tag} OK done\r\n")
        } else if verb.starts_with("UID SEARCH") {
            // Two copies of the same draft: the older (5) and the one just appended (9).
            format!("* SEARCH 5 9\r\n{tag} OK done\r\n")
        } else if verb.starts_with("UID EXPUNGE") {
            format!("* 1 EXPUNGE\r\n{tag} OK done\r\n")
        } else {
            format!("{tag} OK done\r\n")
        };
        if write.write_all(reply.as_bytes()).await.is_err() {
            return;
        }
    }
}

/// The id of the one message the mock holds in `mailbox`.
async fn message_in(mock: &Mock, mailbox: &str) -> MessageId {
    mock.source.mailboxes().await.expect("list folders");
    mock.source.sync(mailbox).await.expect("sync");
    mock.source.messages(mailbox).await.expect("list messages").first().expect("one message").id
}

#[tokio::test]
async fn folders_get_their_roles() {
    let mock = start(true).await;
    let mailboxes = mock.source.mailboxes().await.unwrap();
    let role = |name: &str| mailboxes.iter().find(|m| m.name == name).unwrap().role;
    assert_eq!(mailboxes[0].name, "INBOX");
    assert_eq!(role("INBOX"), Role::Inbox);
    assert_eq!(role("Archive"), Role::Archive);
    assert_eq!(role("Trash"), Role::Trash);
}

#[tokio::test]
async fn a_list_without_the_inbox_forgets_nothing() {
    let mock = start(true).await;
    message_in(&mock, "INBOX").await;
    // As a server still starting answers: no folders at all.
    mock.list.lock().unwrap().clear();
    assert!(mock.source.mailboxes().await.is_err());
    assert_eq!(mock.source.cached_mailboxes().await.unwrap().len(), 5);
    assert_eq!(mock.source.messages("INBOX").await.unwrap().len(), 1);
}

#[tokio::test]
async fn a_list_cut_short_by_the_server_leaving_forgets_nothing() {
    let mock = start(true).await;
    message_in(&mock, "INBOX").await;
    *mock.bye.lock().unwrap() = Some("LIST");
    let error = mock.source.mailboxes().await.unwrap_err();
    assert!(matches!(error, MailError::Offline(_)), "a server leaving is offline for a while, tried again: {error:?}");
    assert_eq!(mock.source.cached_mailboxes().await.unwrap().len(), 5);
    assert_eq!(mock.source.messages("INBOX").await.unwrap().len(), 1);
    // The server is back: a new connection lists the folders again.
    *mock.bye.lock().unwrap() = None;
    assert_eq!(mock.source.mailboxes().await.unwrap().len(), 5);
}

#[tokio::test]
async fn flags_cut_short_by_the_server_leaving_forget_no_message() {
    let mock = start(true).await;
    message_in(&mock, "INBOX").await;
    *mock.bye.lock().unwrap() = Some("(UID FLAGS)");
    assert!(matches!(mock.source.sync("INBOX").await, Err(MailError::Offline(_))));
    assert_eq!(mock.source.messages("INBOX").await.unwrap().len(), 1);
}

#[tokio::test]
async fn a_flag_change_cut_short_by_the_server_leaving_is_sent_again_at_the_next_sync() {
    let mock = start(true).await;
    let id = message_in(&mock, "INBOX").await;
    *mock.bye.lock().unwrap() = Some("UID STORE");
    let cut = mock.source.set_unread(id, false).await;
    assert!(matches!(cut, Err(MailError::Offline(_))), "{cut:?}");
    assert!(!mock.source.messages("INBOX").await.unwrap()[0].unread, "read here at once");
    *mock.bye.lock().unwrap() = None;
    mock.source.sync("INBOX").await.unwrap();
    assert_eq!(mock.writes(), ["UID STORE 5 +FLAGS.SILENT (\\Seen)", "UID STORE 5 +FLAGS.SILENT (\\Seen)"], "sent again once the server is back");
    mock.source.sync("INBOX").await.unwrap();
    assert_eq!(mock.writes().len(), 2, "and only once");
}

#[tokio::test]
async fn a_folder_chosen_as_the_server_leaves_is_not_taken_for_an_empty_one() {
    let mock = start(true).await;
    message_in(&mock, "INBOX").await;
    *mock.bye.lock().unwrap() = Some("!EXAMINE");
    let cut = mock.source.sync("INBOX").await;
    assert!(matches!(cut, Err(MailError::Offline(_))), "{cut:?}");
    assert_eq!(mock.source.messages("INBOX").await.unwrap().len(), 1, "nothing forgotten");
}

#[tokio::test]
async fn new_mail_cut_short_by_the_server_leaving_is_not_taken_for_none() {
    let mock = start(true).await;
    mock.source.mailboxes().await.unwrap();
    *mock.bye.lock().unwrap() = Some("INTERNALDATE");
    assert!(matches!(mock.source.sync("INBOX").await, Err(MailError::Offline(_))));
    *mock.bye.lock().unwrap() = None;
    mock.source.sync("INBOX").await.unwrap();
    assert_eq!(mock.source.messages("INBOX").await.unwrap().len(), 1, "asked for again, not skipped");
}

#[tokio::test]
async fn reading_flags_are_stored() {
    let mock = start(true).await;
    let id = message_in(&mock, "INBOX").await;
    mock.source.set_unread(id, false).await.unwrap();
    mock.source.set_unread(id, true).await.unwrap();
    assert_eq!(mock.writes(), ["UID STORE 5 +FLAGS.SILENT (\\Seen)", "UID STORE 5 -FLAGS.SILENT (\\Seen)"]);
    mock.source.set_pinned(id, true).await.unwrap();
    assert!(mock.source.messages("INBOX").await.unwrap()[0].pinned);
    mock.source.set_pinned(id, false).await.unwrap();
    assert_eq!(mock.writes()[2..], ["UID STORE 5 +FLAGS.SILENT ($Pinned)", "UID STORE 5 -FLAGS.SILENT ($Pinned)"]);
    mock.source.set_starred(id, true).await.unwrap();
    assert!(mock.source.messages("INBOX").await.unwrap()[0].starred);
    assert_eq!(mock.writes()[4], "UID STORE 5 +FLAGS.SILENT (\\Flagged)");
    mock.source.set_label(id, "$label1", true).await.unwrap();
    assert_eq!(mock.source.messages("INBOX").await.unwrap()[0].labels, ["$label1"]);
    assert_eq!(mock.writes()[5], "UID STORE 5 +FLAGS.SILENT ($label1)");
    assert!(mock.source.set_label(id, "two words", true).await.is_err(), "never a broken command");
    // Set here at once, and kept while the server cannot be reached: the change waits to be sent.
    mock.source.set_offline(true);
    assert!(matches!(mock.source.set_starred(id, false).await, Err(MailError::Offline(_))));
    assert!(!mock.source.messages("INBOX").await.unwrap()[0].starred);
    mock.source.set_offline(false);
}

#[tokio::test]
async fn archive_and_trash_move_to_their_folders() {
    let mock = start(true).await;
    let id = message_in(&mock, "INBOX").await;
    mock.source.archive(id).await.unwrap();
    // The archive forgot the message at once; a sync brings it back (the server still lists it).
    assert!(mock.source.messages("INBOX").await.unwrap().is_empty());
    let id = message_in(&mock, "INBOX").await;
    mock.source.trash(id).await.unwrap();
    assert_eq!(mock.writes(), ["UID MOVE 5 \"Archive\"", "UID MOVE 5 \"Trash\""]);
}

#[tokio::test]
async fn a_message_moves_to_any_folder_by_name_but_not_to_one_gone() {
    let mock = start(true).await;
    mock.list.lock().unwrap().push_str("* LIST (\\HasNoChildren) \"/\" \"Work/Receipts\"\r\n");
    mock.source.mailboxes().await.unwrap();
    let id = message_in(&mock, "INBOX").await;
    mock.source.move_to_folder(id, "Work/Receipts").await.unwrap();
    assert!(mock.source.messages("INBOX").await.unwrap().is_empty(), "gone from the Inbox at once");
    let id = message_in(&mock, "INBOX").await;
    let error = mock.source.move_to_folder(id, "Old").await.unwrap_err();
    assert!(matches!(&error, MailError::Backend(why) if why.contains("Old")), "{error:?}");
    assert_eq!(mock.writes(), ["UID MOVE 5 \"Work/Receipts\""], "nothing sent for a folder that is not there");
}

#[tokio::test]
async fn a_folder_is_created_inside_another_with_the_servers_separator_and_its_name_encoded() {
    let mock = start(true).await;
    mock.source.mailboxes().await.unwrap();
    assert_eq!(mock.source.create_folder(Some("Archive"), " Città ").await.unwrap(), "Archive/Citt&AOA-");
    assert_eq!(mock.source.create_folder(None, "Receipts").await.unwrap(), "Receipts");
    let commands = mock.commands();
    assert!(commands.iter().any(|c| c == "CREATE \"Archive/Citt&AOA-\""), "{commands:?}");
    assert!(commands.iter().any(|c| c == "SUBSCRIBE \"Receipts\""), "{commands:?}");
    for (parent, name) in [(None, "  "), (None, "a/b"), (None, "trash")] {
        let error = mock.source.create_folder(parent, name).await.unwrap_err();
        assert!(matches!(error, MailError::Backend(_)), "{name:?}: {error:?}");
    }
    assert_eq!(mock.commands().iter().filter(|c| c.starts_with("CREATE")).count(), 2, "nothing asked for the refused names");
}

#[tokio::test]
async fn a_renamed_folder_keeps_its_messages_and_those_inside_it_and_a_deleted_one_goes_with_them() {
    let mock = start(true).await;
    let extra = ["Work", "Work/Old", "Work.2025"].map(|n| format!("* LIST (\\HasNoChildren) \"/\" \"{n}\"\r\n")).concat();
    mock.list.lock().unwrap().push_str(&extra);
    let id = message_in(&mock, "Work/Old").await;
    let key = mock.account.key();
    let file = beavermail_vault::folder_path(&key, "Work/Old").join("1-5.eml");
    mock.files.write(&file, b"kept here").unwrap();

    assert_eq!(mock.source.rename_folder("Work", " Jobs ").await.unwrap(), "Jobs");
    assert!(mock.commands().iter().any(|c| c == "RENAME \"Work\" \"Jobs\""), "{:?}", mock.commands());
    assert_eq!(mock.source.messages("Jobs/Old").await.unwrap()[0].id, id, "the same message, under the new name");
    assert_eq!(mock.files.read(&beavermail_vault::folder_path(&key, "Jobs/Old").join("1-5.eml")).unwrap().as_deref(), Some(&b"kept here"[..]));
    assert_eq!(mock.files.read(&file).unwrap(), None, "not left behind");
    let names: Vec<String> = mock.source.cached_mailboxes().await.unwrap().into_iter().map(|m| m.name).collect();
    assert!(names.contains(&"Work.2025".to_owned()), "a dot is part of a name here: {names:?}");

    for (from, name) in [("INBOX", "Mail"), ("Trash", "Bin"), ("Jobs", "a/b"), ("Jobs", "50%"), ("Jobs", "#shared"), ("Jobs", "tab\there"), ("Jobs", "  "), ("Jobs", "work.2025")] {
        let error = mock.source.rename_folder(from, name).await.unwrap_err();
        assert!(matches!(error, MailError::Backend(_)), "{from} to {name:?}: {error:?}");
    }
    assert!(mock.source.delete_folder("Trash").await.is_err());

    mock.source.delete_folder("Jobs").await.unwrap();
    let deletes: Vec<String> = mock.commands().into_iter().filter(|c| c.starts_with("DELETE")).collect();
    assert_eq!(deletes, ["DELETE \"Jobs/Old\"", "DELETE \"Jobs\""], "those inside first");
    let names: Vec<String> = mock.source.cached_mailboxes().await.unwrap().into_iter().map(|m| m.name).collect();
    assert!(!names.iter().any(|n| n.starts_with("Jobs")) && names.contains(&"Work.2025".to_owned()), "{names:?}");
    assert!(mock.source.messages("Jobs/Old").await.unwrap().is_empty());
}

#[tokio::test]
async fn a_deleted_folder_goes_into_the_trash_with_those_inside_it_numbered_when_the_name_is_taken() {
    let mock = start(true).await;
    let extra = ["Work", "Work/Old", "Trash/Work"].map(|n| format!("* LIST (\\HasNoChildren) \"/\" \"{n}\"\r\n")).concat();
    mock.list.lock().unwrap().push_str(&extra);
    let id = message_in(&mock, "Work/Old").await;
    assert_eq!(mock.source.trash_folder("Work").await.unwrap(), "Trash/Work 2");
    assert!(mock.commands().iter().any(|c| c == "RENAME \"Work\" \"Trash/Work 2\""), "{:?}", mock.commands());
    assert!(!mock.commands().iter().any(|c| c.starts_with("DELETE")), "nothing deleted for good");
    assert_eq!(mock.source.messages("Trash/Work 2/Old").await.unwrap()[0].id, id, "its messages can be brought back");
    let error = mock.source.trash_folder("Trash/Work").await.unwrap_err();
    assert!(matches!(&error, MailError::Backend(why) if why.contains("trash already")), "{error:?}");
    assert!(mock.source.trash_folder("Trash").await.is_err(), "not the trash itself");
}

#[tokio::test]
async fn move_falls_back_to_copy_and_expunge() {
    let mock = start(false).await;
    let id = message_in(&mock, "INBOX").await;
    mock.source.trash(id).await.unwrap();
    assert_eq!(
        mock.writes(),
        ["UID MOVE 5 \"Trash\"", "UID COPY 5 \"Trash\"", "UID STORE 5 +FLAGS.SILENT (\\Deleted)", "UID EXPUNGE 5"]
    );
}

#[tokio::test]
async fn erase_is_refused_outside_the_trash() {
    let mock = start(true).await;
    let id = message_in(&mock, "INBOX").await;
    let error = mock.source.erase(id).await.unwrap_err();
    assert!(matches!(error, MailError::Backend(_)), "{error:?}");
    assert!(mock.writes().is_empty(), "nothing may reach the server: {:?}", mock.writes());
}

#[tokio::test]
async fn a_full_mailbox_refuses_the_trash_says_so_and_deletes_for_good_instead() {
    let mock = start(true).await;
    *mock.full.lock().unwrap() = true;
    let id = message_in(&mock, "INBOX").await;
    let error = mock.source.trash(id).await.unwrap_err();
    assert!(matches!(&error, MailError::Full(why) if why == "Quota exceeded"), "{error:?}");
    assert!(mock.source.purges(), "the server has UIDPLUS");
    mock.source.purge(id).await.unwrap();
    assert_eq!(mock.writes(), ["UID MOVE 5 \"Trash\"", "UID COPY 5 \"Trash\"", "UID STORE 5 +FLAGS.SILENT (\\Deleted)", "UID EXPUNGE 5"]);
}

#[tokio::test]
async fn a_sync_of_the_inbox_tells_the_quota_and_others_do_not() {
    let mock = start(true).await;
    *mock.full.lock().unwrap() = true;
    mock.source.mailboxes().await.unwrap();
    let quota = mock.source.sync("INBOX").await.unwrap().quota.expect("the server has limits");
    assert_eq!((quota.storage, quota.messages, quota.percent()), (Some((1000, 1000)), Some((10, 500)), 100));
    assert_eq!(mock.source.sync("Archive").await.unwrap().quota, None);
}

#[tokio::test]
async fn an_erase_cut_short_by_the_server_leaving_keeps_the_message_here() {
    let mock = start(true).await;
    let id = message_in(&mock, "Trash").await;
    *mock.bye.lock().unwrap() = Some("UID EXPUNGE");
    assert!(matches!(mock.source.erase(id).await, Err(MailError::Offline(_))));
    assert_eq!(mock.source.messages("Trash").await.unwrap().len(), 1, "not gone until the server says so");
}

#[tokio::test]
async fn erase_in_the_trash_deletes_for_good() {
    let mock = start(true).await;
    let id = message_in(&mock, "Trash").await;
    mock.source.erase(id).await.unwrap();
    assert_eq!(mock.writes(), ["UID STORE 5 +FLAGS.SILENT (\\Deleted)", "UID EXPUNGE 5"]);
}

#[tokio::test]
async fn emptying_erases_the_known_messages_of_that_folder_only() {
    let mock = start(true).await;
    message_in(&mock, "Trash").await;
    assert!(mock.source.empty(Role::Inbox).await.is_err(), "only Trash and Spam");
    assert_eq!(mock.source.empty(Role::Trash).await.unwrap(), 1);
    // With what another client already deleted (7), never left behind.
    assert_eq!(mock.writes(), ["UID STORE 5,7 +FLAGS.SILENT (\\Deleted)", "UID EXPUNGE 5,7"]);
    assert!(mock.source.messages("Trash").await.unwrap().is_empty());
}

#[tokio::test]
async fn moving_within_the_target_folder_is_refused() {
    let mock = start(true).await;
    let id = message_in(&mock, "Trash").await;
    assert!(mock.source.trash(id).await.is_err());
    assert!(mock.writes().is_empty());
}

#[tokio::test]
async fn opening_a_message_reads_recipients_and_threading_headers() {
    let mock = start(true).await;
    let id = message_in(&mock, "INBOX").await;
    let summary = &mock.source.messages("INBOX").await.unwrap()[0];
    assert_eq!(summary.address, "ada@example.com");
    let body = mock.source.body(id).await.unwrap();
    assert_eq!(body.text.trim(), "Hi there.");
    assert_eq!(body.to, ["Me <me@example.com>", "grace@example.com"]);
    assert_eq!(body.cc, ["Linus <linus@example.com>"]);
    assert_eq!(body.reply_to, ["lists@example.com"]);
    assert_eq!(body.message_id, "m2@example.com");
    assert_eq!(body.references, ["m0@example.com", "m1@example.com"]);
}

#[tokio::test]
async fn a_sent_copy_is_appended_to_sent_as_read() {
    let mock = start(true).await;
    let raw = b"Subject: Sent one\r\n\r\nBody\r\n".to_vec();
    mock.source.save_sent(raw).await.unwrap();
    let commands = mock.commands();
    assert!(commands.iter().any(|c| c.starts_with("APPEND \"Sent\" (\\Seen)")), "{commands:?}");
    assert!(commands.iter().any(|c| c.starts_with("APPEND-DATA Subject: Sent one")), "{commands:?}");
}

#[tokio::test]
async fn syncing_twice_does_not_duplicate_and_reports_no_more_history() {
    let mock = start(true).await;
    mock.source.mailboxes().await.unwrap();
    let first = mock.source.sync("INBOX").await.unwrap();
    mock.source.sync("INBOX").await.unwrap();
    assert_eq!(mock.source.messages("INBOX").await.unwrap().len(), 1);
    assert_eq!(first.remaining, 0, "a one-message folder has no older history");
}

#[tokio::test]
async fn working_offline_keeps_off_the_server_until_online_again() {
    let mock = start(true).await;
    mock.source.sync("INBOX").await.unwrap(); // a session is open now
    mock.source.set_offline(true);
    assert!(matches!(mock.source.sync("INBOX").await, Err(MailError::Offline(_))), "the open session is not used");
    assert!(mock.source.messages("INBOX").await.is_ok(), "the archive still answers");
    mock.source.set_offline(false);
    mock.source.sync("INBOX").await.unwrap();
}

#[tokio::test]
async fn a_check_signs_in_and_out_and_says_why_a_server_cannot_be_reached() {
    let mock = start(true).await;
    mock.source.check().await.unwrap();
    let commands = mock.commands();
    assert!(commands.iter().any(|c| c.starts_with("LOGIN")) && commands.iter().any(|c| c.starts_with("LOGOUT")), "{commands:?}");
    assert!(!commands.iter().any(|c| c.starts_with("SELECT") || c.starts_with("LIST")), "nothing but the login: {commands:?}");
    assert!(mock.store.folders(&mock.account.key()).unwrap().is_empty(), "nothing stored");
    let mut account = mock.account.clone();
    account.imap.port = 1; // nothing listens there
    let error = ImapSource::new(&account, "p".into(), mock.store.clone(), mock.files.clone()).check().await.unwrap_err();
    assert!(matches!(&error, MailError::Offline(why) if why.contains("refused the connection on port 1")), "{error:?}");
    account.imap.host = "no-such-host.invalid".into();
    let error = ImapSource::new(&account, "p".into(), mock.store.clone(), mock.files.clone()).check().await.unwrap_err();
    assert!(matches!(&error, MailError::Offline(why) if why.contains("could not be found")), "{error:?}");
}

#[tokio::test]
async fn an_encrypted_message_opens_with_the_accounts_key_and_its_text_is_not_indexed() {
    let mock = start(true).await;
    let (mine, ada) = (beavermail_crypto::generate("", "u").unwrap(), beavermail_crypto::generate("Ada", "ada@example.com").unwrap());
    let plain = "From: Ada <ada@example.com>\r\nTo: u\r\nSubject: Hello\r\nContent-Type: text/plain\r\n\r\nThe launch code is zebra.\r\n";
    let sealed = beavermail_crypto::encrypt(plain.as_bytes(), &ada, &[beavermail_crypto::public_key(&mine).unwrap()], &[]).unwrap();
    *mock.message.lock().unwrap() = String::from_utf8(sealed).unwrap();
    let id = message_in(&mock, "INBOX").await;
    // Without the key: said so, nothing shown.
    let locked = mock.source.body(id).await.unwrap();
    assert_eq!(locked.encryption, Some(beavermail_core::Encryption::NoKey(beavermail_core::SignedWith::OpenPgp)));
    assert!(locked.text.is_empty() && locked.attachments.is_empty());
    mock.files.write(&beavermail_crypto::key_path("u"), &mine).unwrap();
    let opened = mock.source.body(id).await.unwrap();
    assert_eq!(opened.encryption, Some(beavermail_core::Encryption::Opened(beavermail_core::SignedWith::OpenPgp)));
    assert!(opened.text.contains("The launch code is zebra."), "{}", opened.text);
    assert!(mock.store.search(&mock.account.key(), "zebra", 10).unwrap().is_empty(), "what was decrypted is never indexed");
}

#[tokio::test]
async fn an_smime_encrypted_message_opens_with_the_accounts_certificate() {
    let mock = start(true).await;
    let fixtures = format!("{}/../crypto/tests/fixtures", env!("CARGO_MANIFEST_DIR"));
    let certificate = beavermail_crypto::import_certificate(&std::fs::read(format!("{fixtures}/ada.p12")).unwrap(), Some("p12pass")).unwrap();
    *mock.message.lock().unwrap() = String::from_utf8(std::fs::read(format!("{fixtures}/smime-encrypted-aes256.eml")).unwrap()).unwrap();
    let id = message_in(&mock, "INBOX").await;
    mock.files.write(&beavermail_crypto::certificate_path("u"), &certificate).unwrap();
    let opened = mock.source.body(id).await.unwrap();
    assert_eq!(opened.encryption, Some(beavermail_core::Encryption::Opened(beavermail_core::SignedWith::Smime)));
    assert!(opened.text.contains("See you at noon."), "{}", opened.text);
}

#[tokio::test]
async fn the_archive_works_without_the_server() {
    let mock = start(true).await;
    let id = message_in(&mock, "INBOX").await;
    let body = mock.source.body(id).await.unwrap();
    // A second source over the same archive whose server is unreachable (nothing listens on port 1).
    let mut account = mock.account.clone();
    account.imap.port = 1;
    let offline = ImapSource::new(&account, "p".into(), mock.store.clone(), mock.files.clone());
    assert_eq!(offline.cached_mailboxes().await.unwrap().len(), 5);
    assert_eq!(offline.messages("INBOX").await.unwrap().len(), 1);
    assert_eq!(offline.body(id).await.unwrap(), body, "an opened message is readable offline");
    assert!(matches!(offline.sync("INBOX").await, Err(MailError::Offline(_))), "an unreachable server is told apart from other failures");
    assert_eq!(offline.messages("INBOX").await.unwrap().len(), 1, "a failed sync loses nothing");
}

#[tokio::test]
async fn a_message_keeps_its_id_across_syncs() {
    let mock = start(true).await;
    let first = message_in(&mock, "INBOX").await;
    mock.source.sync("INBOX").await.unwrap();
    assert_eq!(mock.source.messages("INBOX").await.unwrap()[0].id, first);
}

#[tokio::test]
async fn a_downloaded_message_is_kept_in_the_vault_and_not_fetched_twice() {
    let mock = start(true).await;
    let id = message_in(&mock, "INBOX").await;
    let before = mock.commands().iter().filter(|c| c.contains("BODY.PEEK[]")).count();
    mock.source.body(id).await.unwrap();
    mock.source.body(id).await.unwrap();
    let path = beavermail_vault::message_path(&mock.account.key(), "INBOX", 1, 5);
    assert!(mock.files.read(&path).unwrap().is_some(), "the message is stored under its UID");
    let fetched = mock.commands().iter().filter(|c| c.contains("BODY.PEEK[]")).count() - before;
    assert_eq!(fetched, 1, "the second read comes from the file");
    // Deleting the message on the server removes the file with it.
    mock.source.archive(id).await.unwrap();
    let path = beavermail_vault::message_path(&mock.account.key(), "INBOX", 1, 5);
    assert_eq!(mock.files.read(&path).unwrap(), None, "the file went with the message");
}

#[tokio::test]
async fn a_locked_vault_still_opens_messages_from_the_server() {
    let mock = start(true).await;
    let id = message_in(&mock, "INBOX").await;
    // A vault protected by a passphrase that was not entered: nothing can be stored or read.
    let dir = std::env::temp_dir().join(format!("beavermail-imap-locked-{}", std::process::id()));
    let _ = std::fs::remove_dir_all(&dir);
    let store = std::sync::Arc::new(beavermail_vault::MemoryStore::default());
    struct Shared(std::sync::Arc<beavermail_vault::MemoryStore>);
    impl beavermail_vault::CredentialStore for Shared {
        fn get(&self, id: &str) -> Result<Option<Vec<u8>>, MailError> { self.0.get(id) }
        fn set(&self, id: &str, secret: &[u8]) -> Result<(), MailError> { self.0.set(id, secret) }
        fn remove(&self, id: &str) -> Result<(), MailError> { self.0.remove(id) }
    }
    let vault = Vault::open(&dir, Box::new(Shared(store.clone()))).unwrap();
    vault.set_mode(beavermail_vault::Mode::Passphrase, Some("a long passphrase"), &|_, _| {}).unwrap();
    let locked = Vault::open(&dir, Box::new(Shared(store))).unwrap();
    assert!(locked.is_locked());
    let source = ImapSource::new(&mock.account, "p".into(), mock.store.clone(), Arc::new(locked));
    let body = source.body(id).await.expect("the message still opens, straight from the server");
    assert_eq!(body.text.trim(), "Hi there.");
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn the_background_download_stores_what_the_window_asks_for_and_reports_progress() {
    use std::sync::atomic::Ordering::Relaxed;
    let mock = start(true).await;
    mock.source.mailboxes().await.unwrap();
    let path = beavermail_vault::message_path(&mock.account.key(), "INBOX", 1, 5);

    // The only message is from January 2024: outside a 30-day window, so nothing is fetched.
    let progress = Progress::default();
    mock.source.download(Keep::Month, &progress).await.unwrap();
    assert_eq!(progress.total.load(Relaxed), 0);
    assert_eq!(mock.files.read(&path).unwrap(), None);
    assert!(!mock.commands().iter().any(|c| c.contains("BODY.PEEK[]")));

    // "Opened only" never downloads.
    mock.source.download(Keep::Opened, &progress).await.unwrap();
    assert!(!mock.commands().iter().any(|c| c.contains("BODY.PEEK[]")));

    // "Everything" does, and counts.
    let progress = Progress::default();
    mock.source.download(Keep::All, &progress).await.unwrap();
    // The scripted server answers every folder with the same message: INBOX, Archive, Sent and Drafts; Trash is skipped.
    assert_eq!((progress.done.load(Relaxed), progress.total.load(Relaxed)), (4, 4));
    assert!(mock.files.read(&path).unwrap().is_some());
    // Run again: nothing is left to fetch.
    let fetches = mock.commands().iter().filter(|c| c.contains("BODY.PEEK[]")).count();
    mock.source.download(Keep::All, &Progress::default()).await.unwrap();
    assert_eq!(mock.commands().iter().filter(|c| c.contains("BODY.PEEK[]")).count(), fetches);
    // The list preview came with the download.
    assert_eq!(mock.source.messages("INBOX").await.unwrap()[0].preview, "Hi there.");
}

#[tokio::test]
async fn a_cancelled_download_stops_before_fetching() {
    let mock = start(true).await;
    mock.source.mailboxes().await.unwrap();
    let progress = Progress::default();
    progress.cancel.store(true, std::sync::atomic::Ordering::Relaxed);
    mock.source.download(Keep::All, &progress).await.unwrap();
    assert!(!mock.commands().iter().any(|c| c.contains("BODY.PEEK[]")));
}

#[tokio::test]
async fn folders_report_how_many_messages_the_server_holds_and_how_many_are_stored() {
    let mock = start(true).await;
    let listed = mock.source.mailboxes().await.unwrap();
    assert_eq!(listed.iter().find(|m| m.name == "INBOX").unwrap().total, 1240);
    // Offline, the archive still knows the server's count; nothing is stored yet.
    let cached = mock.source.cached_mailboxes().await.unwrap();
    let inbox = cached.iter().find(|m| m.name == "INBOX").unwrap();
    assert_eq!((inbox.total, inbox.stored), (1240, 0));
    mock.source.download(Keep::All, &Progress::default()).await.unwrap();
    let inbox = mock.source.cached_mailboxes().await.unwrap().into_iter().find(|m| m.name == "INBOX").unwrap();
    assert_eq!((inbox.total, inbox.stored), (1240, 1));
}

#[tokio::test]
async fn the_list_knows_which_messages_carry_a_file_from_the_servers_structure() {
    let with = start_with(true, true).await;
    with.source.mailboxes().await.unwrap();
    with.source.sync("INBOX").await.unwrap();
    assert!(with.source.messages("INBOX").await.unwrap()[0].has_attachments);

    let without = start_with(true, false).await;
    without.source.mailboxes().await.unwrap();
    without.source.sync("INBOX").await.unwrap();
    assert!(!without.source.messages("INBOX").await.unwrap()[0].has_attachments);
}

#[tokio::test]
async fn opening_a_message_settles_its_attachment_flag_from_the_message_itself() {
    let mock = start(true).await;
    let id = message_in(&mock, "INBOX").await;
    assert!(!mock.source.messages("INBOX").await.unwrap()[0].has_attachments);
    mock.source.body(id).await.unwrap();
    assert!(!mock.source.messages("INBOX").await.unwrap()[0].has_attachments, "the mock's message has none");
}

#[tokio::test]
async fn saving_a_draft_stores_it_flagged_and_replaces_the_older_copy() {
    let mock = start(true).await;
    mock.source.mailboxes().await.unwrap();
    mock.source.save_draft("d1", DRAFT.to_vec()).await.unwrap();
    let commands = mock.commands();
    let position = |needle: &str| commands.iter().position(|c| c.contains(needle)).unwrap_or_else(|| panic!("no {needle:?} in {commands:?}"));
    assert!(commands[position("APPEND")].starts_with("APPEND \"Drafts\" (\\Draft \\Seen)"), "{commands:?}");
    assert!(position("APPEND") < position("UID SEARCH"), "search for the copies after storing the new one");
    assert!(commands.iter().any(|c| c == "UID SEARCH HEADER X-BeaverMail-Draft d1"), "{commands:?}");
    assert!(commands.iter().any(|c| c.starts_with("UID STORE 5 +FLAGS.SILENT (\\Deleted)")), "the older copy goes: {commands:?}");
    assert!(commands.iter().any(|c| c == "UID EXPUNGE 5"), "{commands:?}");
    assert!(!commands.iter().any(|c| c.contains("UID STORE 9") || c.contains("EXPUNGE 9")), "the new copy stays: {commands:?}");
}

#[tokio::test]
async fn deleting_a_draft_removes_every_copy() {
    let mock = start(true).await;
    mock.source.mailboxes().await.unwrap();
    mock.source.delete_draft("d1").await.unwrap();
    let commands = mock.commands();
    assert!(commands.iter().any(|c| c.starts_with("UID STORE 5,9 +FLAGS.SILENT (\\Deleted)")) || commands.iter().any(|c| c.starts_with("UID STORE 9,5")), "{commands:?}");
    assert!(commands.iter().any(|c| c == "UID EXPUNGE 5,9" || c == "UID EXPUNGE 9,5"), "{commands:?}");
}

#[tokio::test]
async fn an_account_without_a_drafts_folder_says_so_instead_of_guessing() {
    let mock = start(true).await;
    // Nothing listed yet and the scripted server's list has one, so make the archive forget it.
    mock.store.set_folders(&mock.account.key(), &[("INBOX".into(), Role::Inbox)]).unwrap();
    let error = mock.source.save_draft("d1", DRAFT.to_vec()).await.unwrap_err();
    assert!(error.to_string().contains("Drafts"), "{error}");
}

#[tokio::test]
async fn idle_reports_what_the_server_says_and_stops_when_asked() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed};
    let mock = start(true).await;
    let (stop, changes) = (AtomicBool::new(false), AtomicUsize::new(0));
    let changed = || {
        changes.fetch_add(1, Relaxed);
        stop.store(true, Relaxed); // one report is enough for the test
    };
    tokio::time::timeout(std::time::Duration::from_secs(10), mock.source.watch("INBOX", &changed, &stop)).await.expect("the watcher stops").unwrap();
    assert_eq!(changes.load(Relaxed), 1);
    let commands = mock.commands();
    assert!(commands.iter().any(|c| c == "IDLE"), "{commands:?}");
    assert!(commands.iter().any(|c| c.starts_with("EXAMINE")), "the folder is only watched, never changed: {commands:?}");
    assert!(commands.iter().any(|c| c == "DONE"), "IDLE is ended properly: {commands:?}");
}

#[tokio::test]
async fn a_watcher_told_to_stop_before_it_starts_returns_at_once() {
    let mock = start(true).await;
    let stop = std::sync::atomic::AtomicBool::new(true);
    tokio::time::timeout(std::time::Duration::from_secs(5), mock.source.watch("INBOX", &|| panic!("nothing changed"), &stop)).await.unwrap().unwrap();
}

#[tokio::test]
async fn without_idle_the_server_is_polled() {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering::Relaxed};
    let mock = start_without_idle().await;
    let source = ImapSource::new(&mock.account, "p".into(), mock.store.clone(), mock.files.clone()).with_poll_interval(std::time::Duration::from_millis(300));
    let (stop, changes) = (AtomicBool::new(false), AtomicUsize::new(0));
    let changed = || {
        changes.fetch_add(1, Relaxed);
        stop.store(true, Relaxed);
    };
    tokio::time::timeout(std::time::Duration::from_secs(10), source.watch("INBOX", &changed, &stop)).await.expect("the watcher stops").unwrap();
    assert_eq!(changes.load(Relaxed), 1);
    let commands = mock.commands();
    assert!(!commands.iter().any(|c| c == "IDLE"), "{commands:?}");
    assert!(commands.iter().any(|c| c == "NOOP"), "{commands:?}");
}

#[tokio::test]
async fn the_text_of_downloaded_messages_is_searchable_and_so_are_the_headers() {
    let mock = start(true).await;
    mock.source.mailboxes().await.unwrap();
    mock.source.sync("INBOX").await.unwrap();
    assert!(mock.source.search("hi there", 10).await.unwrap().is_empty(), "the text is not downloaded yet");
    assert_eq!(mock.source.search("hello from:ada", 10).await.unwrap().len(), 1, "sender and subject are");
    mock.source.download(Keep::All, &Progress::default()).await.unwrap();
    let hits = mock.source.search("there", 10).await.unwrap();
    assert!(hits.iter().any(|h| h.folder == "INBOX"), "{hits:?}");
}

#[tokio::test]
async fn messages_stored_before_indexing_existed_get_indexed_by_the_next_run() {
    let mock = start(true).await;
    let id = message_in(&mock, "INBOX").await;
    mock.source.body(id).await.unwrap(); // stores the file and indexes the text, the text just after
    for _ in 0..100 {
        if !mock.source.search("there", 10).await.unwrap().is_empty() {
            break;
        }
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    assert_eq!(mock.source.search("there", 10).await.unwrap().len(), 1);
    // Forget the index, as a database from an earlier version would not have it.
    mock.store.forget_index_for_tests();
    assert!(mock.source.search("there", 10).await.unwrap().is_empty());
    mock.source.download(Keep::Opened, &Progress::default()).await.unwrap();
    assert_eq!(mock.source.search("there", 10).await.unwrap().len(), 1, "the stored file was read again");
}

#[tokio::test]
async fn a_server_search_brings_what_is_not_here() {
    let mock = start(true).await;
    mock.source.mailboxes().await.expect("list folders");
    assert!(mock.source.search("hello", 10).await.unwrap().is_empty(), "nothing stored yet");
    let (progress, hits) = (beavermail_core::Progress::default(), Mutex::new(Vec::new()));
    mock.source.search_server("hello in:inbox", 10, &progress, &|found| hits.lock().unwrap().extend(found)).await.expect("server search");
    let hits = hits.into_inner().unwrap();
    assert_eq!(hits.len(), 1, "{hits:?}");
    assert_eq!((progress.done.load(std::sync::atomic::Ordering::Relaxed), progress.total.load(std::sync::atomic::Ordering::Relaxed)), (1, 1));
    assert_eq!(hits[0].folder, "INBOX");
    let commands = mock.commands();
    assert!(commands.iter().any(|c| c == "UID SEARCH TEXT \"hello\""), "{commands:?}");
    assert!(commands.iter().any(|c| c.starts_with("UID FETCH 9,5 ")), "{commands:?}");
    // Kept here now: found again without the server.
    assert_eq!(mock.store.found(&mock.account.key(), "INBOX", &[5]).unwrap().len(), 1);
}

#[tokio::test]
async fn a_stopped_server_search_asks_nothing_more() {
    let mock = start(true).await;
    mock.source.mailboxes().await.expect("list folders");
    let progress = beavermail_core::Progress::default();
    progress.cancel.store(true, std::sync::atomic::Ordering::Relaxed);
    mock.source.search_server("hello", 10, &progress, &|_| panic!("nothing found once stopped")).await.unwrap();
    assert!(!mock.commands().iter().any(|c| c.starts_with("UID SEARCH")));
}

#[tokio::test]
async fn one_unreadable_message_does_not_stop_its_folder() {
    let mock = start(true).await;
    *mock.broken.lock().unwrap() = true;
    mock.source.mailboxes().await.expect("list folders");
    mock.source.sync("INBOX").await.expect("the folder syncs without the descriptions");
    assert_eq!(mock.source.messages("INBOX").await.unwrap().len(), 1, "the message is listed");
    mock.source.sync("INBOX").await.expect("and keeps syncing");
    let fetches: Vec<String> = mock.commands().into_iter().filter(|c| c.starts_with("FETCH") || c.starts_with("UID FETCH")).collect();
    assert!(fetches.first().is_some_and(|c| c.contains("BODYSTRUCTURE")), "{fetches:?}");
    assert!(fetches[1..].iter().all(|c| !c.contains("BODYSTRUCTURE")), "asked once: {fetches:?}");
}

#[tokio::test]
async fn no_password_goes_unencrypted_to_a_server_that_refuses_it() {
    let mock = start(true).await;
    *mock.tls_only.lock().unwrap() = true;
    let error = mock.source.check().await.expect_err("not signed in").to_string();
    assert!(error.contains("encrypted connection"), "{error}");
    assert!(!mock.commands().iter().any(|c| c.starts_with("LOGIN")), "{:?}", mock.commands());
}

#[tokio::test]
async fn archive_by_year_makes_the_year_folder_once() {
    let mock = start(true).await;
    mock.source.set_archive("", true);
    let id = message_in(&mock, "INBOX").await; // dated 1 January 2024
    mock.source.archive(id).await.unwrap();
    let commands = mock.commands();
    assert!(commands.iter().any(|c| c.starts_with("CREATE") && c.contains("Archive/2024")), "{commands:?}");
    assert_eq!(mock.writes(), ["UID MOVE 5 \"Archive/2024\""]);
    // Into another folder chosen for the account, not the server's.
    mock.source.set_archive("Missing", false);
    let id = message_in(&mock, "INBOX").await;
    let error = mock.source.archive(id).await.expect_err("not there").to_string();
    assert!(error.contains("no folder Missing"), "{error}");
}

#[tokio::test]
async fn a_folder_that_did_not_change_is_not_asked_again() {
    let mock = start(true).await;
    *mock.modseq.lock().unwrap() = Some(10);
    mock.source.mailboxes().await.expect("list folders");
    mock.source.sync("INBOX").await.unwrap();
    assert!(mock.commands().iter().any(|c| c == "ENABLE CONDSTORE"), "{:?}", mock.commands());
    let after = |mock: &Mock| {
        let commands = mock.commands();
        let last = commands.iter().rposition(|c| c.starts_with("EXAMINE")).unwrap();
        commands[last + 1..].iter().filter(|c| c.contains("FETCH")).cloned().collect::<Vec<_>>()
    };
    // The same mod-sequence, UIDNEXT and count: nothing is asked.
    mock.source.sync("INBOX").await.unwrap();
    assert_eq!(after(&mock), Vec::<String>::new());
    // Only the mod-sequence moved: only what changed since is asked, across the folder.
    *mock.modseq.lock().unwrap() = Some(12);
    mock.source.sync("INBOX").await.unwrap();
    assert_eq!(after(&mock), ["UID FETCH 1:* (UID FLAGS) (CHANGEDSINCE 10)"]);
    assert_eq!(mock.source.messages("INBOX").await.unwrap().len(), 1, "not taken for gone by its absence");
}

#[tokio::test]
async fn with_qresync_the_server_names_what_was_expunged() {
    let mock = start(true).await;
    (*mock.modseq.lock().unwrap(), *mock.qresync.lock().unwrap()) = (Some(10), Some(6));
    mock.source.mailboxes().await.expect("list folders");
    mock.source.sync("INBOX").await.unwrap();
    assert!(mock.commands().iter().any(|c| c == "ENABLE QRESYNC"), "{:?}", mock.commands());
    assert_eq!(mock.source.messages("INBOX").await.unwrap().len(), 1);
    // Mail came and went meanwhile: what changed and what was expunged, in one fetch.
    (*mock.modseq.lock().unwrap(), *mock.qresync.lock().unwrap()) = (Some(14), Some(9));
    mock.source.sync("INBOX").await.unwrap();
    assert!(mock.commands().iter().any(|c| c == "UID FETCH 1:* (UID FLAGS) (CHANGEDSINCE 10 VANISHED)"), "{:?}", mock.commands());
    assert!(mock.source.messages("INBOX").await.unwrap().is_empty(), "the expunged message is gone");
}

#[tokio::test]
async fn a_folder_the_server_lacks_is_made_before_mail_goes_in() {
    let mock = start(true).await;
    // A new account: no Sent folder yet.
    *mock.list.lock().unwrap() = "* LIST (\\HasNoChildren) \"/\" \"INBOX\"\r\n".into();
    mock.source.mailboxes().await.expect("list folders");
    mock.source.save_sent(b"Subject: Hi\r\n\r\nHello".to_vec()).await.expect("the copy is kept");
    let commands = mock.commands();
    assert!(commands.iter().any(|c| c == "CREATE \"Sent\""), "{commands:?}");
    assert!(commands.iter().any(|c| c.starts_with("APPEND \"Sent\"")), "{commands:?}");
    // Listed, but gone from the server since: NO [TRYCREATE] makes it again.
    *mock.list.lock().unwrap() = "* LIST (\\HasNoChildren) \"/\" \"INBOX\"\r\n".into();
    mock.source.save_sent(b"Subject: Again\r\n\r\nHello".to_vec()).await.expect("made again and kept");
    let appends = mock.commands().iter().filter(|c| c.starts_with("APPEND \"Sent\"")).count();
    assert_eq!(appends, 3, "the second copy was refused once, then taken");
}

#[tokio::test]
async fn a_hidden_folder_and_its_subfolders_leave_this_computer() {
    let mock = start(true).await;
    mock.list.lock().unwrap().push_str("* LIST (\\HasChildren) \"/\" \"Work\"\r\n* LIST (\\HasNoChildren) \"/\" \"Work/Clients\"\r\n");
    message_in(&mock, "Work").await;
    let files = beavermail_vault::folder_path(&mock.account.key(), "Work");
    mock.files.write(&files.join("1-5.eml"), b"kept here").unwrap(); // as a message opened once
    assert!(!mock.files.list(&files).unwrap_or_default().is_empty());
    mock.source.set_subscriptions(&["Work".to_owned(), "Sent".to_owned()]).await.unwrap();
    let names: Vec<String> = mock.source.mailboxes().await.unwrap().into_iter().map(|m| m.name).collect();
    assert!(!names.iter().any(|n| n.starts_with("Work")), "{names:?}");
    assert!(names.contains(&"Sent".to_owned()), "a folder the app needs stays");
    assert!(mock.source.messages("Work").await.unwrap().is_empty());
    assert!(mock.files.list(&files).unwrap_or_default().is_empty(), "nor its files");
    assert!(mock.source.server_folders().iter().any(|(n, ..)| n == "Work/Clients"), "still offered in the account's settings");
    mock.source.set_subscriptions(&[]).await.unwrap();
    assert!(mock.source.mailboxes().await.unwrap().iter().any(|m| m.name == "Work"), "shown again");
}

#[tokio::test]
async fn the_folders_shown_follow_the_servers_subscriptions() {
    let mock = start(true).await;
    mock.list.lock().unwrap().push_str("* LIST (\\HasNoChildren) \"/\" \"Work\"\r\n* LIST (\\HasNoChildren) \"/\" \"Notes\"\r\n");
    mock.unsubscribed.lock().unwrap().push("Work".into());
    let names: Vec<String> = mock.source.mailboxes().await.unwrap().into_iter().map(|m| m.name).collect();
    assert!(!names.contains(&"Work".to_owned()) && names.contains(&"Notes".to_owned()), "{names:?}");
    assert_eq!(mock.source.hidden(), ["Work"], "kept, for the app to save");
    // Chosen here: written to the server, which then says the same at every listing.
    mock.source.set_subscriptions(&["Notes".to_owned(), "Sent".to_owned()]).await.unwrap();
    assert!(mock.commands().iter().any(|c| c == "UNSUBSCRIBE \"Notes\""));
    assert!(mock.commands().iter().any(|c| c == "SUBSCRIBE \"Work\"") && mock.commands().iter().any(|c| c == "SUBSCRIBE \"Sent\""), "a folder with a role stays");
    let names: Vec<String> = mock.source.mailboxes().await.unwrap().into_iter().map(|m| m.name).collect();
    assert!(names.contains(&"Work".to_owned()) && !names.contains(&"Notes".to_owned()), "{names:?}");
    // Changed by another client: followed.
    mock.unsubscribed.lock().unwrap().clear();
    assert!(mock.source.mailboxes().await.unwrap().iter().any(|m| m.name == "Notes"));
}
